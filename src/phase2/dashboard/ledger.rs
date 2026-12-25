//! Unified token consumption ledger, two-channel savings accounting, UTC time-series,
//! and exact-conservation snapshot assembly.

#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::phase2::benchmark::suggest::generate_tuning_recommendations_with_telemetry;
use crate::phase2::benchmark::{
    AnalyzedSession, BenchmarkMetrics, SessionBenchAccum, SessionKind, SkippedTranscriptFile,
    TurnTokenRecord, UsageSplitMetrics, build_usage_split_from_benches,
    filter_session_bench_for_model, merge_session_bench,
};
use crate::phase2::telemetry::{
    SourceEvents, TelemetryFilter, TelemetrySummary, aggregate_events, merge_source_events,
    summarize_sources,
};
use crate::utils::telemetry::{
    canonical_model_label, model_matches_filter, parse_model_id, sanitize_diagnostic_summary,
};

use super::attribution::{
    AttributionConservationInputs, append_attribution_conservation_checks,
    build_model_and_effort_breakdowns, build_orchestrator_summary,
    build_subagent_inheritance_summary, insert_unique_cow,
};
pub use super::corpus_cache::{CorpusRefreshResult, TranscriptCorpusCache};
pub use super::ledger_types::{
    ActiveFiltersView, AvailableFilters, ConservationCheck, DashboardSnapshot, EffortTokenStats,
    InheritancePatternRow, MeasuredDirectSavings, ModelTokenStats, ModelTransitionRow,
    ModeledTurnEliminationSavings, OrchestratorSummary, SavingsByTool, ScanProgress,
    SessionKindTokenStats, SessionLedgerRow, SourceSummaryView, StageTimings,
    SubagentInheritanceSummary, SurfaceTokenStats, TelemetrySection, TimeBucketStats,
    TokenSavingsLedger, TokenTotals, TranscriptSection, TranscriptStatus, WindowSummary,
};
use super::{DashboardQueryFilter, DashboardTimeWindow};

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;
const HOURLY_SPAN_THRESHOLD_MS: i64 = 48 * HOUR_MS;

const ACCOUNTING_NOTE: &str = "Measured Direct Savings (telemetry byte compression) and Modeled Turn-Elimination Savings (avoided LLM turns x measured context) use different provenance and are never merged into one total.";
const MEASURED_FORMULA: &str =
    "sum(ceil((max(raw_bytes, emitted_bytes, spilled_bytes) - emitted_bytes) / 4))";

fn duration_ms(start: Instant) -> f64 {
    let raw = start.elapsed().as_secs_f64() * 1000.0;
    (raw * 10.0).round() / 10.0
}

fn now_epoch_ms_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[must_use]
pub fn build_window_summary(window: DashboardTimeWindow) -> WindowSummary {
    let label = if let Some(days) = window.days {
        if days == 1 {
            "Last 24 hours".to_owned()
        } else {
            format!("Last {days} days")
        }
    } else if window.since_ms.is_some() || window.until_ms.is_some() {
        "Custom range".to_owned()
    } else {
        "All time".to_owned()
    };
    WindowSummary {
        since_ms: window.since_ms,
        until_ms: window.until_ms,
        days: window.days,
        label,
    }
}

fn session_kind_str(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::Main => "main",
        SessionKind::Subagent => "subagent",
        SessionKind::Swarm => "swarm",
    }
}

fn ratio_u64(num: u64, den: u64) -> f64 {
    if den == 0 {
        return 0.0;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "display ratio tolerates f64 precision for counts > 2^53"
    )]
    {
        (num as f64) / (den as f64)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum BucketKey {
    Dated(i64),
    Undated,
}

fn format_utc_bucket(floored_ms: i64, hourly: bool) -> String {
    Timestamp::from_millisecond(floored_ms).map_or_else(
        |_| "undated".to_owned(),
        |ts| {
            let dt = ts.to_zoned_datetime(TimeZone::UTC);
            if hourly {
                format!(
                    "{:04}-{:02}-{:02} {:02}:00Z",
                    dt.year(),
                    dt.month(),
                    dt.day(),
                    dt.hour()
                )
            } else {
                format!("{:04}-{:02}-{:02}", dt.year(), dt.month(), dt.day())
            }
        },
    )
}

pub(super) fn insert_unique_str<'a>(list: &mut Vec<&'a str>, val: &'a str) -> bool {
    match list.binary_search(&val) {
        Ok(_) => false,
        Err(pos) => {
            list.insert(pos, val);
            true
        }
    }
}

fn upsert_acc<'l, 'k>(
    list: &'l mut Vec<(&'k str, TokenAccum)>,
    key: &'k str,
) -> &'l mut TokenAccum {
    let pos = list.iter().position(|(k, _)| *k == key).unwrap_or_else(|| {
        list.push((key, TokenAccum::default()));
        list.len() - 1
    });
    &mut list[pos].1
}

#[inline(never)]
fn sort_token_accums(list: &mut [(&str, TokenAccum)]) {
    for i in 1..list.len() {
        let mut j = i;
        while j > 0 {
            let (a, b) = (&list[j - 1], &list[j]);
            let ord =
                b.1.total_tokens()
                    .cmp(&a.1.total_tokens())
                    .then_with(|| a.0.cmp(b.0));
            if ord.is_gt() {
                list.swap(j - 1, j);
                j -= 1;
            } else {
                break;
            }
        }
    }
}

fn upsert_bucket<'a>(
    buckets: &'a mut Vec<(BucketKey, TimeBucketStats)>,
    ts_ms: Option<i64>,
    hourly: bool,
    gran_label: &str,
) -> &'a mut TimeBucketStats {
    let key = match ts_ms {
        Some(ms) => {
            let span = if hourly { HOUR_MS } else { DAY_MS };
            let floored = ms.div_euclid(span).saturating_mul(span);
            if Timestamp::from_millisecond(floored).is_ok() {
                BucketKey::Dated(floored)
            } else {
                BucketKey::Undated
            }
        }
        None => BucketKey::Undated,
    };
    let pos = match buckets.binary_search_by_key(&key, |(k, _)| *k) {
        Ok(i) => i,
        Err(i) => {
            let (label, ts_val) = match key {
                BucketKey::Dated(ms) => (format_utc_bucket(ms, hourly), Some(ms)),
                BucketKey::Undated => ("undated".to_owned(), None),
            };
            buckets.insert(i, (key, empty_bucket(label, ts_val, gran_label)));
            i
        }
    };
    &mut buckets[pos].1
}

#[derive(Default)]
pub(super) struct TokenAccum {
    pub(super) sessions: u64,
    pub(super) llm_turns: u64,
    pub(super) input_tokens: u64,
    pub(super) cache_read_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) estimated_thinking_tokens: u64,
    pub(super) agy_fast_calls: u64,
    agy_fast_logical_ops: u64,
}

impl TokenAccum {
    pub(super) fn add_turn(&mut self, t: &TurnTokenRecord) {
        self.llm_turns = self.llm_turns.saturating_add(1);
        self.input_tokens = self.input_tokens.saturating_add(t.input_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(t.cache_read_tokens);
        self.output_tokens = self.output_tokens.saturating_add(t.output_tokens);
        self.estimated_thinking_tokens = self
            .estimated_thinking_tokens
            .saturating_add(t.estimated_thinking_tokens);
        self.agy_fast_calls = self
            .agy_fast_calls
            .saturating_add(u64::from(t.agy_fast_calls));
        self.agy_fast_logical_ops = self
            .agy_fast_logical_ops
            .saturating_add(u64::from(t.agy_fast_logical_ops));
    }

    pub(super) fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.output_tokens)
    }

    pub(super) fn cache_hit_rate(&self) -> f64 {
        let ctx = self.input_tokens.saturating_add(self.cache_read_tokens);
        ratio_u64(self.cache_read_tokens, ctx)
    }
}

fn rounded_avg_per_turn(total: u64, turns: u64) -> u64 {
    total
        .saturating_add(turns / 2)
        .checked_div(turns)
        .unwrap_or(0)
}

fn u64_to_f64_disp(v: u64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "display calculation tolerates f64 precision for counts > 2^53"
    )]
    {
        v as f64
    }
}

fn non_neg_f64_to_u64_sat(v: f64) -> u64 {
    if !v.is_finite() || v <= 0.0 {
        return 0;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "non-negative finite value clamped below u64::MAX before conversion"
    )]
    {
        v.round().min(u64_to_f64_disp(u64::MAX)) as u64
    }
}

fn build_savings_ledger(
    telem: &TelemetrySummary,
    metrics: &BenchmarkMetrics,
    split: &UsageSplitMetrics,
    total_agy_fast_calls: u64,
) -> TokenSavingsLedger {
    let mut raw_bytes = 0u64;
    let mut emitted_bytes = 0u64;
    let mut spilled_bytes = 0u64;
    let by_tool: Vec<SavingsByTool> = telem
        .by_tool
        .iter()
        .map(|t| {
            raw_bytes = raw_bytes.saturating_add(t.raw_bytes);
            emitted_bytes = emitted_bytes.saturating_add(t.emitted_bytes);
            spilled_bytes = spilled_bytes.saturating_add(t.spilled_bytes);
            SavingsByTool {
                tool: t.tool.clone(),
                calls: t.calls,
                tokens_saved: t.tokens_saved,
                raw_bytes: t.raw_bytes,
                emitted_bytes: t.emitted_bytes,
                spilled_bytes: t.spilled_bytes,
                compression_ratio: t.compression_ratio,
            }
        })
        .collect();

    let measured_direct = MeasuredDirectSavings {
        provenance: "measured_from_telemetry_bytes".to_owned(),
        formula: MEASURED_FORMULA.to_owned(),
        tokens_saved: telem.tokens_saved,
        tokens_in: telem.tokens_in,
        tokens_out: telem.tokens_out,
        raw_bytes,
        emitted_bytes,
        spilled_bytes,
        compression_ratio: telem.overall_compression_ratio,
        round_trips_saved: telem.round_trips_saved,
        concurrency_saved_ms: telem.concurrency_saved_ms,
        by_tool,
    };

    let with = &split.with_agy_fast;
    let without = &split.without_agy_fast;
    let fast_calls: u64 = metrics
        .agy_fast_tool_calls
        .values()
        .copied()
        .sum::<u64>()
        .max(total_agy_fast_calls);

    let (basis, confidence, avoided_turns_estimate, formula) = if with.sessions > 0
        && without.sessions > 0
        && without.turns_per_10_logical_ops > with.turns_per_10_logical_ops
        && with.total_logical_ops > 0
    {
        let expected_turns =
            (u64_to_f64_disp(with.total_logical_ops) / 10.0) * without.turns_per_10_logical_ops;
        let avoided =
            non_neg_f64_to_u64_sat((expected_turns - u64_to_f64_disp(with.llm_turns)).max(0.0));
        let conf = if with.sessions >= 10 && without.sessions >= 10 {
            "high"
        } else {
            "medium"
        };
        let desc = format!(
            "avoided = max(0, ({} ops / 10) * {:.2} - {} turns) = {} turns; floor = avoided * avg_uncached_input, ceiling = avoided * avg_total_context",
            with.total_logical_ops, without.turns_per_10_logical_ops, with.llm_turns, avoided
        );
        ("with_vs_without_cohort", conf, avoided, desc)
    } else if metrics.agy_fast_logical_ops > fast_calls || telem.round_trips_saved > 0 {
        let avoided = metrics
            .agy_fast_logical_ops
            .saturating_sub(fast_calls)
            .max(telem.round_trips_saved);
        let desc = format!(
            "fallback without full cohort delta: avoided = max(agy_fast_ops {} - agy_fast_calls {}, telemetry_round_trips_saved {}) = {} turns",
            metrics.agy_fast_logical_ops, fast_calls, telem.round_trips_saved, avoided
        );
        ("packing_round_trips_fallback", "low", avoided, desc)
    } else {
        (
            "insufficient_data",
            "unavailable",
            0,
            "Insufficient cohort or batch-packing data in this window to estimate avoided turns."
                .to_owned(),
        )
    };

    let anchor = if with.llm_turns > 0 { with } else { metrics };
    let avg_uncached = rounded_avg_per_turn(anchor.total_input_tokens, anchor.llm_turns);
    let total_ctx = anchor
        .total_input_tokens
        .saturating_add(anchor.total_cache_read_tokens);
    let avg_ctx = rounded_avg_per_turn(total_ctx, anchor.llm_turns);

    let modeled_turn_elimination = ModeledTurnEliminationSavings {
        provenance: "modeled_from_turn_elimination".to_owned(),
        basis: basis.to_owned(),
        confidence: confidence.to_owned(),
        formula,
        avoided_turns_estimate,
        with_turns_per_10_ops: with.turns_per_10_logical_ops,
        without_turns_per_10_ops: without.turns_per_10_logical_ops,
        with_sessions: with.sessions,
        without_sessions: without.sessions,
        measured_avg_uncached_input_per_turn: avg_uncached,
        measured_avg_total_context_per_turn: avg_ctx,
        uncached_input_tokens_floor: avoided_turns_estimate.saturating_mul(avg_uncached),
        total_context_tokens_ceiling: avoided_turns_estimate.saturating_mul(avg_ctx),
    };

    TokenSavingsLedger {
        measured_direct,
        modeled_turn_elimination,
        accounting_note: ACCOUNTING_NOTE.to_owned(),
    }
}

struct ConservationInputs<'a> {
    totals: &'a TokenTotals,
    metrics: &'a BenchmarkMetrics,
    telem: &'a TelemetrySummary,
    by_model: &'a [ModelTokenStats],
    by_effort: &'a [EffortTokenStats],
    by_surface: &'a [SurfaceTokenStats],
    by_kind: &'a [SessionKindTokenStats],
    subagent_inheritance: &'a SubagentInheritanceSummary,
    sessions: &'a [SessionLedgerRow],
    series: &'a [TimeBucketStats],
    savings: &'a TokenSavingsLedger,
}

#[inline(never)]
pub(super) fn push_check(
    checks: &mut Vec<String>,
    drift_count: &mut usize,
    name: &str,
    lhs: u64,
    rhs: u64,
) {
    if lhs == rhs {
        checks.push(format!("ok:{name}"));
    } else {
        *drift_count += 1;
        checks.push(format!("DRIFT:{name}:{lhs}!={rhs}"));
    }
}

fn empty_bucket(label: String, ts_ms: Option<i64>, granularity: &str) -> TimeBucketStats {
    TimeBucketStats {
        bucket: label,
        ts_ms,
        granularity: granularity.to_owned(),
        llm_turns: 0,
        input_tokens: 0,
        cache_read_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        estimated_thinking_tokens: 0,
        telemetry_calls: 0,
        telemetry_errors: 0,
        telemetry_tokens_saved: 0,
        telemetry_round_trips_saved: 0,
        by_surface: BTreeMap::new(),
        by_tool_saved: BTreeMap::new(),
    }
}

#[inline(never)]
fn add_bucket_kv(map: &mut BTreeMap<String, u64>, key: &str, delta: u64) {
    if delta == 0 {
        return;
    }
    if let Some(val) = map.get_mut(key) {
        *val = val.saturating_add(delta);
    } else {
        map.insert(key.to_owned(), delta);
    }
}

fn verify_conservation(inp: &ConservationInputs<'_>) -> ConservationCheck {
    let totals = inp.totals;
    let telem = inp.telem;
    let mut drift_count = 0usize;
    let mut checks = Vec::with_capacity(30);

    let (mut m_tok, mut m_turns) = (0u64, 0u64);
    for m in inp.by_model {
        m_tok = m_tok.saturating_add(m.total_tokens);
        m_turns = m_turns.saturating_add(m.llm_turns);
    }
    let (mut sf_sess, mut sf_tok) = (0u64, 0u64);
    for s in inp.by_surface {
        sf_sess = sf_sess.saturating_add(s.sessions);
        sf_tok = sf_tok.saturating_add(s.total_tokens);
    }
    let (mut k_sess, mut k_tok) = (0u64, 0u64);
    for k in inp.by_kind {
        k_sess = k_sess.saturating_add(k.sessions);
        k_tok = k_tok.saturating_add(k.total_tokens);
    }
    let (mut row_tok, mut row_turns) = (0u64, 0u64);
    for s in inp.sessions {
        row_tok = row_tok.saturating_add(s.total_tokens);
        row_turns = row_turns.saturating_add(s.llm_turns);
    }
    let (mut ts_tok, mut ts_calls, mut ts_saved, mut ts_rt, mut ts_surf, mut ts_tool) =
        (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    for b in inp.series {
        ts_tok = ts_tok.saturating_add(b.total_tokens);
        ts_calls = ts_calls.saturating_add(b.telemetry_calls);
        ts_saved = ts_saved.saturating_add(b.telemetry_tokens_saved);
        ts_rt = ts_rt.saturating_add(b.telemetry_round_trips_saved);
        for &v in b.by_surface.values() {
            ts_surf = ts_surf.saturating_add(v);
        }
        for &v in b.by_tool_saved.values() {
            ts_tool = ts_tool.saturating_add(v);
        }
    }

    let pairs = [
        (
            "totals.total_tokens",
            totals.total_tokens,
            totals
                .input_tokens
                .saturating_add(totals.cache_read_tokens)
                .saturating_add(totals.output_tokens),
        ),
        (
            "measured_direct.tokens_saved",
            inp.savings.measured_direct.tokens_saved,
            telem.tokens_saved,
        ),
        ("by_model.total_tokens", m_tok, totals.total_tokens),
        ("by_model.llm_turns", m_turns, totals.llm_turns),
        ("by_surface.sessions", sf_sess, totals.sessions),
        ("by_surface.total_tokens", sf_tok, totals.total_tokens),
        ("by_kind.sessions", k_sess, totals.sessions),
        ("by_kind.total_tokens", k_tok, totals.total_tokens),
        ("sessions.total_tokens", row_tok, totals.total_tokens),
        ("sessions.llm_turns", row_turns, totals.llm_turns),
        ("time_series.total_tokens", ts_tok, totals.total_tokens),
        ("time_series.telemetry_calls", ts_calls, telem.calls),
        (
            "time_series.telemetry_tokens_saved",
            ts_saved,
            telem.tokens_saved,
        ),
        (
            "time_series.telemetry_round_trips_saved",
            ts_rt,
            telem.round_trips_saved,
        ),
        ("time_series.by_surface", ts_surf, totals.total_tokens),
        ("time_series.by_tool_saved", ts_tool, telem.tokens_saved),
    ];
    for (name, lhs, rhs) in pairs {
        push_check(&mut checks, &mut drift_count, name, lhs, rhs);
    }
    append_attribution_conservation_checks(
        &mut checks,
        &mut drift_count,
        &AttributionConservationInputs {
            totals,
            metrics: inp.metrics,
            telem,
            by_model: inp.by_model,
            by_effort: inp.by_effort,
            subagent_inheritance: inp.subagent_inheritance,
        },
    );

    ConservationCheck {
        ok: drift_count == 0,
        drift_count,
        checks,
    }
}

/// Assemble a complete, self-checked [`DashboardSnapshot`] from telemetry stores and analyzed sessions.
#[must_use]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "single snapshot builder keeps live, CLI --json, and --export paths identical"
)]
pub fn build_dashboard_snapshot(
    telemetry_stores: &[SourceEvents],
    telemetry_enabled: bool,
    telemetry_dir_display: &str,
    sessions: &[AnalyzedSession],
    skipped_files: &[SkippedTranscriptFile],
    filter: &DashboardQueryFilter,
    mut timings: StageTimings,
    transcript_status: TranscriptStatus,
    scan_progress: ScanProgress,
) -> DashboardSnapshot {
    let agg_start = Instant::now();
    let merged_telem = merge_source_events(telemetry_stores);
    let telem_filter = TelemetryFilter {
        since_ms: filter
            .window
            .since_ms
            .and_then(|v| u64::try_from(v.max(0)).ok()),
        until_ms: filter
            .window
            .until_ms
            .and_then(|v| u64::try_from(v.max(0)).ok()),
        tool: filter.tool.clone(),
        surface: filter.telemetry_surface,
        workspace: None,
    };
    let mut telem_summary = aggregate_events(&merged_telem, &telem_filter);
    for err in &mut telem_summary.recent_errors {
        err.error_summary = sanitize_diagnostic_summary(&err.error_summary);
    }
    let sources: Vec<SourceSummaryView> = summarize_sources(telemetry_stores, &telem_filter)
        .into_iter()
        .zip(telemetry_stores.iter())
        .map(|(s, raw)| {
            let mut view = SourceSummaryView::from(s);
            view.read_errors = raw.read.read_errors;
            view
        })
        .collect();

    // Build unfiltered option values from the active time window corpus.
    let mut avail_models: Vec<Cow<'_, str>> = Vec::new();
    let mut avail_host_surfaces: Vec<&str> = Vec::new();
    let mut avail_tools: Vec<&str> = Vec::new();
    for s in sessions {
        insert_unique_str(&mut avail_host_surfaces, s.surface.as_str());
        for t in &s.turns {
            insert_unique_cow(&mut avail_models, canonical_model_label(t.model.as_str()));
        }
    }
    for ev in &merged_telem.events {
        insert_unique_str(&mut avail_tools, ev.tool.as_str());
    }
    let available_filters = AvailableFilters {
        models: avail_models.into_iter().map(Cow::into_owned).collect(),
        host_surfaces: avail_host_surfaces.into_iter().map(str::to_owned).collect(),
        tools: avail_tools.into_iter().map(str::to_owned).collect(),
        telemetry_surfaces: vec!["mcp".to_owned(), "cli".to_owned(), "hook".to_owned()],
        session_kinds: vec!["main".to_owned(), "subagent".to_owned(), "swarm".to_owned()],
    };

    // Filter sessions by host_surface / session_kind / model without cloning raw turn lists.
    let model_filter = filter.model.as_deref().filter(|s| !s.is_empty());
    let host_filter = filter.host_surface.as_deref().filter(|s| !s.is_empty());
    let kind_filter = filter.session_kind;

    let mut filtered_sessions: Vec<&AnalyzedSession> = Vec::new();
    for s in sessions {
        if host_filter.is_some_and(|h| !s.surface.eq_ignore_ascii_case(h)) {
            continue;
        }
        if kind_filter.is_some_and(|k| s.kind != k) {
            continue;
        }
        if model_filter.is_some_and(|m| !s.turns.iter().any(|t| model_matches_filter(&t.model, m)))
        {
            continue;
        }
        filtered_sessions.push(s);
    }

    let model_benches: Vec<SessionBenchAccum> = model_filter.map_or_else(Vec::new, |m| {
        filtered_sessions
            .iter()
            .map(|s| filter_session_bench_for_model(s, m))
            .collect()
    });
    let bench_accs: Vec<&SessionBenchAccum> = if model_filter.is_some() {
        model_benches.iter().collect()
    } else {
        filtered_sessions.iter().map(|s| &s.bench).collect()
    };
    let metrics = merge_session_bench(&bench_accs);
    let usage_split = build_usage_split_from_benches(&bench_accs);

    let mut by_surface_acc: Vec<(&str, TokenAccum)> = Vec::new();
    let mut by_kind_acc: Vec<(&str, TokenAccum)> = Vec::new();
    let mut session_rows: Vec<SessionLedgerRow> = Vec::with_capacity(filtered_sessions.len());
    let mut total_acc = TokenAccum::default();
    let mut min_ts: Option<i64> = None;
    let mut max_ts: Option<i64> = None;

    for (s, bench_acc) in filtered_sessions.iter().zip(&bench_accs) {
        let row_uses_fast = bench_acc.session_fast_calls > 0;
        let mut s_acc = TokenAccum::default();
        let mut s_models: Vec<Cow<'_, str>> = Vec::new();
        let mut s_efforts: Vec<&str> = Vec::new();
        let mut s_first: Option<i64> = None;
        let mut s_last: Option<i64> = None;
        let mut s_misses = 0u64;
        let mut s_total_ops = 0u64;
        let kind_label = session_kind_str(s.kind);

        for t in s
            .turns
            .iter()
            .filter(|t| model_filter.is_none_or(|m| model_matches_filter(&t.model, m)))
        {
            s_acc.add_turn(t);
            total_acc.add_turn(t);
            s_total_ops = s_total_ops.saturating_add(u64::from(t.total_logical_ops));
            if t.cache_miss {
                s_misses = s_misses.saturating_add(1);
            }
            insert_unique_cow(&mut s_models, canonical_model_label(t.model.as_str()));
            insert_unique_str(&mut s_efforts, parse_model_id(&t.model).effort.as_str());
            upsert_acc(&mut by_surface_acc, s.surface.as_str()).add_turn(t);
            upsert_acc(&mut by_kind_acc, kind_label).add_turn(t);
            if let Some(ms) = t.ts_ms {
                s_first = Some(s_first.map_or(ms, |c| c.min(ms)));
                s_last = Some(s_last.map_or(ms, |c| c.max(ms)));
                min_ts = Some(min_ts.map_or(ms, |c| c.min(ms)));
                max_ts = Some(max_ts.map_or(ms, |c| c.max(ms)));
            }
        }

        if s.bench.has_planner {
            total_acc.sessions = total_acc.sessions.saturating_add(1);
            let surf_entry = upsert_acc(&mut by_surface_acc, s.surface.as_str());
            surf_entry.sessions = surf_entry.sessions.saturating_add(1);
            let kind_entry = upsert_acc(&mut by_kind_acc, kind_label);
            kind_entry.sessions = kind_entry.sessions.saturating_add(1);
        }

        let avg_packing = if s_acc.agy_fast_calls > 0 {
            (ratio_u64(s_acc.agy_fast_logical_ops, s_acc.agy_fast_calls) * 100.0).round() / 100.0
        } else {
            0.0
        };
        session_rows.push(SessionLedgerRow {
            session_id: s.session_id.clone(),
            surface: s.surface.clone(),
            kind: kind_label.to_owned(),
            uses_agy_fast: row_uses_fast,
            first_ts_ms: s_first,
            last_ts_ms: s_last,
            models: s_models.into_iter().map(Cow::into_owned).collect(),
            efforts: s_efforts.into_iter().map(str::to_owned).collect(),
            is_orchestrator: bench_acc.mid_turn_model_switches > 0,
            mid_turn_model_switches: bench_acc.mid_turn_model_switches,
            llm_turns: s_acc.llm_turns,
            total_logical_ops: s_total_ops,
            agy_fast_calls: s_acc.agy_fast_calls,
            agy_fast_logical_ops: s_acc.agy_fast_logical_ops,
            avg_packing,
            input_tokens: s_acc.input_tokens,
            cache_read_tokens: s_acc.cache_read_tokens,
            output_tokens: s_acc.output_tokens,
            total_tokens: s_acc.total_tokens(),
            estimated_thinking_tokens: s_acc.estimated_thinking_tokens,
            cache_hit_rate: s_acc.cache_hit_rate(),
            cache_misses: s_misses,
        });
    }

    session_rows.sort_unstable_by(|a, b| {
        b.last_ts_ms
            .cmp(&a.last_ts_ms)
            .then_with(|| b.total_tokens.cmp(&a.total_tokens))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });

    for ev in merged_telem
        .events
        .iter()
        .filter(|e| telem_filter.matches(e))
    {
        if let Ok(ms) = i64::try_from(ev.ts_ms) {
            min_ts = Some(min_ts.map_or(ms, |c| c.min(ms)));
            max_ts = Some(max_ts.map_or(ms, |c| c.max(ms)));
        }
    }

    let window_span_ms = match (filter.window.since_ms, filter.window.until_ms) {
        (Some(s), Some(u)) => Some(u.saturating_sub(s)),
        _ => filter
            .window
            .days
            .and_then(|d| i64::try_from(d).ok())
            .map(|d| d.saturating_mul(DAY_MS)),
    };
    let observed_span_ms = min_ts.zip(max_ts).map(|(a, b)| b.saturating_sub(a));
    let hourly = window_span_ms
        .or(observed_span_ms)
        .is_some_and(|span| span <= HOURLY_SPAN_THRESHOLD_MS);
    let gran_label = if hourly { "hour" } else { "day" };

    let mut buckets: Vec<(BucketKey, TimeBucketStats)> = Vec::new();
    for s in &filtered_sessions {
        for t in s
            .turns
            .iter()
            .filter(|t| model_filter.is_none_or(|m| model_matches_filter(&t.model, m)))
        {
            let b = upsert_bucket(&mut buckets, t.ts_ms, hourly, gran_label);
            b.llm_turns = b.llm_turns.saturating_add(1);
            b.input_tokens = b.input_tokens.saturating_add(t.input_tokens);
            b.cache_read_tokens = b.cache_read_tokens.saturating_add(t.cache_read_tokens);
            b.output_tokens = b.output_tokens.saturating_add(t.output_tokens);
            let turn_tot = t
                .input_tokens
                .saturating_add(t.cache_read_tokens)
                .saturating_add(t.output_tokens);
            b.total_tokens = b.total_tokens.saturating_add(turn_tot);
            add_bucket_kv(&mut b.by_surface, &s.surface, turn_tot);
            b.estimated_thinking_tokens = b
                .estimated_thinking_tokens
                .saturating_add(t.estimated_thinking_tokens);
        }
    }
    for ev in merged_telem
        .events
        .iter()
        .filter(|e| telem_filter.matches(e))
    {
        let ev_ts = i64::try_from(ev.ts_ms).ok();
        let b = upsert_bucket(&mut buckets, ev_ts, hourly, gran_label);
        b.telemetry_calls = b.telemetry_calls.saturating_add(1);
        if !ev.ok {
            b.telemetry_errors = b.telemetry_errors.saturating_add(1);
        }
        b.telemetry_tokens_saved = b.telemetry_tokens_saved.saturating_add(ev.tokens_saved);
        add_bucket_kv(&mut b.by_tool_saved, &ev.tool, ev.tokens_saved);
        b.telemetry_round_trips_saved = b
            .telemetry_round_trips_saved
            .saturating_add(u64::from(ev.round_trips_saved));
    }
    let time_series: Vec<TimeBucketStats> = buckets.into_iter().map(|(_, v)| v).collect();

    sort_token_accums(&mut by_surface_acc);
    sort_token_accums(&mut by_kind_acc);

    let (by_model, by_effort) = build_model_and_effort_breakdowns(&filtered_sessions, model_filter);
    let orchestrator =
        build_orchestrator_summary(&filtered_sessions, &bench_accs, &metrics, model_filter);
    let subagent_inheritance =
        build_subagent_inheritance_summary(sessions, &filtered_sessions, model_filter);

    let by_surface: Vec<SurfaceTokenStats> = by_surface_acc
        .into_iter()
        .map(|(surface, acc)| SurfaceTokenStats {
            surface: surface.to_owned(),
            sessions: acc.sessions,
            llm_turns: acc.llm_turns,
            input_tokens: acc.input_tokens,
            cache_read_tokens: acc.cache_read_tokens,
            output_tokens: acc.output_tokens,
            total_tokens: acc.total_tokens(),
            estimated_thinking_tokens: acc.estimated_thinking_tokens,
            cache_hit_rate: acc.cache_hit_rate(),
            agy_fast_calls: acc.agy_fast_calls,
            agy_fast_logical_ops: acc.agy_fast_logical_ops,
        })
        .collect();

    let by_session_kind: Vec<SessionKindTokenStats> = by_kind_acc
        .into_iter()
        .map(|(kind, acc)| SessionKindTokenStats {
            kind: kind.to_owned(),
            sessions: acc.sessions,
            llm_turns: acc.llm_turns,
            input_tokens: acc.input_tokens,
            cache_read_tokens: acc.cache_read_tokens,
            output_tokens: acc.output_tokens,
            total_tokens: acc.total_tokens(),
            estimated_thinking_tokens: acc.estimated_thinking_tokens,
            cache_hit_rate: acc.cache_hit_rate(),
            agy_fast_calls: acc.agy_fast_calls,
        })
        .collect();

    let totals = TokenTotals {
        sessions: total_acc.sessions,
        llm_turns: total_acc.llm_turns,
        tool_turns: metrics.tool_turns,
        total_tool_calls: metrics.total_tool_calls,
        total_logical_ops: metrics.total_logical_ops,
        agy_fast_logical_ops: metrics.agy_fast_logical_ops,
        agy_fast_calls: total_acc.agy_fast_calls,
        input_tokens: total_acc.input_tokens,
        cache_read_tokens: total_acc.cache_read_tokens,
        output_tokens: total_acc.output_tokens,
        total_tokens: total_acc.total_tokens(),
        estimated_thinking_tokens: total_acc.estimated_thinking_tokens,
        context_tokens: total_acc
            .input_tokens
            .saturating_add(total_acc.cache_read_tokens),
        cache_hit_rate: total_acc.cache_hit_rate(),
        active_time_sec: metrics.active_time_sec,
        llm_time_sec: metrics.llm_time_sec,
        stream_wait_sec: metrics.stream_wait_sec,
        tool_exec_time_sec: metrics.tool_exec_time_sec,
        effective_tps: metrics.effective_tps,
        turns_per_10_logical_ops: metrics.turns_per_10_logical_ops,
        avg_agy_fast_packing: metrics.avg_agy_fast_packing,
    };

    let savings = build_savings_ledger(
        &telem_summary,
        &metrics,
        &usage_split,
        total_acc.agy_fast_calls,
    );
    let recommendations = generate_tuning_recommendations_with_telemetry(
        (transcript_status == TranscriptStatus::Ready).then_some(&metrics),
        None,
        (!telem_summary.by_tool.is_empty() || telem_summary.calls > 0).then_some(&telem_summary),
    );
    let conservation = verify_conservation(&ConservationInputs {
        totals: &totals,
        metrics: &metrics,
        telem: &telem_summary,
        by_model: &by_model,
        by_effort: &by_effort,
        by_surface: &by_surface,
        by_kind: &by_session_kind,
        subagent_inheritance: &subagent_inheritance,
        sessions: &session_rows,
        series: &time_series,
        savings: &savings,
    });

    let sanitized_skipped: Vec<SkippedTranscriptFile> = skipped_files
        .iter()
        .take(100)
        .map(|sk| SkippedTranscriptFile {
            path: sanitize_diagnostic_summary(&sk.path),
            reason: sanitize_diagnostic_summary(&sk.reason),
            code: sk.code.clone(),
        })
        .collect();

    timings.aggregate_ms = duration_ms(agg_start);
    timings.total_ms =
        ((timings.telemetry_ms + timings.walk_ms + timings.parse_ms + timings.aggregate_ms) * 10.0)
            .round()
            / 10.0;

    DashboardSnapshot {
        generated_at_ms: now_epoch_ms_i64(),
        window: build_window_summary(filter.window),
        filters: ActiveFiltersView {
            tool: filter.tool.clone(),
            telemetry_surface: filter.telemetry_surface.map(|s| s.as_str().to_owned()),
            host_surface: filter.host_surface.clone(),
            model: filter.model.clone(),
            session_kind: filter.session_kind.map(|k| session_kind_str(k).to_owned()),
        },
        available_filters,
        transcript_status,
        scan_progress,
        timings,
        telemetry: TelemetrySection {
            enabled: telemetry_enabled,
            telemetry_dir: sanitize_diagnostic_summary(telemetry_dir_display),
            telemetry_read_errors: merged_telem.read_errors,
            sources: sources
                .into_iter()
                .map(|mut s| {
                    s.dir = sanitize_diagnostic_summary(&s.dir);
                    s
                })
                .collect(),
            summary: telem_summary,
        },
        transcripts: TranscriptSection {
            totals,
            metrics,
            usage_split,
            by_model,
            by_effort,
            by_surface,
            by_session_kind,
            orchestrator,
            subagent_inheritance,
            sessions: session_rows,
            skipped_files: sanitized_skipped,
            skipped_files_count: skipped_files.len(),
        },
        savings,
        time_series,
        recommendations,
        conservation,
    }
}

/// Serialize a [`DashboardSnapshot`] through one shared non-inlined JSON formatter.
#[inline(never)]
pub fn serialize_snapshot_compact(snapshot: &DashboardSnapshot) -> Result<String, String> {
    serde_json::to_string(snapshot)
        .map_err(|err| format!("Failed to serialize dashboard snapshot: {err}"))
}

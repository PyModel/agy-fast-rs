//! Unified token consumption ledger, two-channel savings accounting, UTC time-series,
//! and exact-conservation snapshot assembly.

#![forbid(unsafe_code)]

use std::borrow::{Borrow, Cow};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Instant;

use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::phase2::benchmark::suggest::generate_tuning_recommendations_with_telemetry;
use crate::phase2::benchmark::{
    AnalyzedSession, SessionBenchAccum, SessionKind, SkippedTranscriptFile, TurnTokenRecord,
    UsageSplitMetrics, build_usage_split_from_benches, filter_session_bench_for_model,
};
use crate::phase2::telemetry::{
    SourceEvents, TelemetryFilter, TelemetrySummary, aggregate_events, merge_source_events_cow,
    summarize_sources,
};
use crate::utils::telemetry::attribution::model_matches_canonical;
use crate::utils::telemetry::{canonical_model_label, parse_model_id, sanitize_diagnostic_summary};

use super::attribution::{
    ConservationInputs, build_model_and_effort_breakdowns, build_orchestrator_summary,
    build_subagent_inheritance_summary, insert_unique_cow, verify_conservation,
};
pub use super::corpus_cache::{CorpusRefreshResult, TranscriptCorpusCache};
pub use super::ledger_types::{
    ActiveFiltersView, AvailableFilters, ConservationCheck, DashboardRuntimeInfo,
    DashboardSnapshot, EffortTokenStats, InheritancePatternRow, MeasuredDirectSavings,
    ModelTokenStats, ModelTransitionRow, ModeledTurnEliminationSavings, OrchestratorSummary,
    SavingsByTool, ScanProgress, SessionKindTokenStats, SessionLedgerRow, SourceSummaryView,
    StageTimings, SubagentInheritanceSummary, SurfaceTokenStats, TelemetrySection, TimeBucketStats,
    TokenSavingsLedger, TokenTotals, TranscriptSection, TranscriptStatus, WindowSummary,
};
use super::{DashboardQueryFilter, DashboardTimeWindow, now_epoch_ms_i64};

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;
const HOURLY_SPAN_THRESHOLD_MS: i64 = 48 * HOUR_MS;

const ACCOUNTING_NOTE: &str = "Measured Direct Savings (telemetry byte compression) and Modeled Turn-Elimination Savings (avoided LLM turns x measured context) use different provenance and are never merged into one total.";
const MEASURED_FORMULA: &str = "sum(ceil(max(0, raw_bytes - emitted_bytes) / 4)) for usable results, including failed checks. Spill bytes can raise the raw total when no separate answer size is available. They are never added to that total.";

fn duration_ms(start: Instant) -> f64 {
    let raw = start.elapsed().as_secs_f64() * 1000.0;
    (raw * 10.0).round() / 10.0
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

#[inline(never)]
fn sort_token_accums(list: &mut [(&str, TokenAccum)]) {
    list.sort_unstable_by(|a, b| {
        b.1.total_tokens()
            .cmp(&a.1.total_tokens())
            .then_with(|| a.0.cmp(b.0))
    });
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

    pub(super) fn add_accum(&mut self, other: &Self) {
        self.sessions = self.sessions.saturating_add(other.sessions);
        self.llm_turns = self.llm_turns.saturating_add(other.llm_turns);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.estimated_thinking_tokens = self
            .estimated_thinking_tokens
            .saturating_add(other.estimated_thinking_tokens);
        self.agy_fast_calls = self.agy_fast_calls.saturating_add(other.agy_fast_calls);
        self.agy_fast_logical_ops = self
            .agy_fast_logical_ops
            .saturating_add(other.agy_fast_logical_ops);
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

fn build_savings_ledger(telem: &TelemetrySummary, split: &UsageSplitMetrics) -> TokenSavingsLedger {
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
    // A packed tool call need not eliminate a model turn. Compare only selected
    // transcripts, using exact counts instead of the rounded display rates.
    let (basis, confidence, avoided_turns_estimate, formula) = if [with, without]
        .iter()
        .all(|c| c.sessions > 0 && c.llm_turns > 0 && c.total_logical_ops > 0)
    {
        let denominator = u128::from(without.total_logical_ops);
        let expected_turns = (u128::from(with.total_logical_ops) * u128::from(without.llm_turns)
            + denominator / 2)
            / denominator;
        let avoided = u64::try_from(expected_turns.saturating_sub(u128::from(with.llm_turns)))
            .unwrap_or(u64::MAX);
        let conf = if with.sessions >= 10 && without.sessions >= 10 {
            "high"
        } else {
            "medium"
        };
        let desc = format!(
            "avoided = max(0, round({} ops * {} turns / {} ops) - {} turns) = {} turns; floor = avoided * avg_uncached_input, ceiling = avoided * avg_total_context",
            with.total_logical_ops,
            without.llm_turns,
            without.total_logical_ops,
            with.llm_turns,
            avoided
        );
        ("with_vs_without_cohort", conf, avoided, desc)
    } else {
        (
            "insufficient_data",
            "unavailable",
            0,
            "Estimating avoided turns requires turns and operations in both transcript cohorts."
                .to_owned(),
        )
    };

    let avg_uncached = rounded_avg_per_turn(with.total_input_tokens, with.llm_turns);
    let total_ctx = with
        .total_input_tokens
        .saturating_add(with.total_cache_read_tokens);
    let avg_ctx = rounded_avg_per_turn(total_ctx, with.llm_turns);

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

/// Assemble a complete, self-checked [`DashboardSnapshot`] from telemetry stores and analyzed sessions.
#[must_use]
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
    timings: StageTimings,
    transcript_status: TranscriptStatus,
    scan_progress: ScanProgress,
) -> DashboardSnapshot {
    build_dashboard_snapshot_impl(
        telemetry_stores,
        telemetry_enabled,
        telemetry_dir_display,
        sessions,
        skipped_files,
        filter,
        timings,
        transcript_status,
        scan_progress,
    )
}

#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "shared Arc-backed entrypoint mirrors build_dashboard_snapshot without cloning"
)]
pub(crate) fn build_dashboard_snapshot_shared(
    telemetry_stores: &[SourceEvents],
    connections: crate::utils::telemetry::connections::ConnectionSummary,
    telemetry_enabled: bool,
    telemetry_dir_display: &str,
    sessions: &[Arc<AnalyzedSession>],
    skipped_files: &[SkippedTranscriptFile],
    filter: &DashboardQueryFilter,
    timings: StageTimings,
    transcript_status: TranscriptStatus,
    scan_progress: ScanProgress,
) -> DashboardSnapshot {
    let mut snapshot = build_dashboard_snapshot_impl(
        telemetry_stores,
        telemetry_enabled,
        telemetry_dir_display,
        sessions,
        skipped_files,
        filter,
        timings,
        transcript_status,
        scan_progress,
    );
    snapshot.telemetry.connections = connections;
    snapshot
}

#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "single snapshot builder keeps live, CLI --json, and --export paths identical"
)]
fn build_dashboard_snapshot_impl<S: Borrow<AnalyzedSession>>(
    telemetry_stores: &[SourceEvents],
    telemetry_enabled: bool,
    telemetry_dir_display: &str,
    sessions: &[S],
    skipped_files: &[SkippedTranscriptFile],
    filter: &DashboardQueryFilter,
    mut timings: StageTimings,
    transcript_status: TranscriptStatus,
    scan_progress: ScanProgress,
) -> DashboardSnapshot {
    let agg_start = Instant::now();
    let mut merged_telem = merge_source_events_cow(telemetry_stores);
    // Discovery includes a default store even before its first write.
    if telemetry_enabled && telemetry_stores.is_empty() {
        merged_telem.to_mut().read_errors += 1;
    }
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
    let telem_summary = aggregate_events(&merged_telem, &telem_filter);
    let sources = summarize_sources(telemetry_stores, &telem_filter)
        .into_iter()
        .map(SourceSummaryView::from)
        .collect();

    // Build unfiltered option values from the active time window corpus.
    let mut avail_models: Vec<Cow<'_, str>> = Vec::new();
    let mut avail_host_surfaces: Vec<&str> = Vec::new();
    let mut avail_tools: Vec<&str> = Vec::new();
    for raw in sessions {
        let s = raw.borrow();
        insert_unique_str(&mut avail_host_surfaces, s.surface.as_str());
        let mut last_raw_model: Option<&str> = None;
        for t in &s.turns {
            let raw_model = t.model.as_ref();
            if last_raw_model != Some(raw_model) {
                last_raw_model = Some(raw_model);
                insert_unique_cow(&mut avail_models, canonical_model_label(raw_model));
            }
        }
    }
    for ev in &merged_telem.events {
        insert_unique_str(&mut avail_tools, ev.tool_name());
    }
    let available_filters = AvailableFilters {
        models: avail_models.into_iter().map(Cow::into_owned).collect(),
        host_surfaces: avail_host_surfaces.into_iter().map(str::to_owned).collect(),
        tools: avail_tools.into_iter().map(str::to_owned).collect(),
        telemetry_surfaces: vec!["mcp".to_owned(), "cli".to_owned(), "hook".to_owned()],
        session_kinds: vec!["main".to_owned(), "subagent".to_owned(), "swarm".to_owned()],
    };

    // Filter sessions by host_surface / session_kind / model without cloning raw turn lists.
    let model_filter_canon = filter
        .model
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(canonical_model_label);
    let model_filter = model_filter_canon.as_deref();
    let host_filter = filter.host_surface.as_deref().filter(|s| !s.is_empty());
    let kind_filter = filter.session_kind;

    let mut filtered_sessions: Vec<&AnalyzedSession> = Vec::new();
    for raw in sessions {
        let s = raw.borrow();
        if host_filter.is_some_and(|h| !s.surface.eq_ignore_ascii_case(h)) {
            continue;
        }
        if kind_filter.is_some_and(|k| s.kind != k) {
            continue;
        }
        if model_filter
            .is_some_and(|m| !s.turns.iter().any(|t| model_matches_canonical(&t.model, m)))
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
    let usage_split = build_usage_split_from_benches(&bench_accs);
    let metrics = usage_split.overall.clone();

    let mut by_surface_map: HashMap<&str, TokenAccum> = HashMap::new();
    let mut by_kind_map: HashMap<&str, TokenAccum> = HashMap::new();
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
        let mut last_turn_model: Option<(&str, bool)> = None;

        for t in &s.turns {
            let raw_model = t.model.as_ref();
            let matched = match last_turn_model {
                Some((prev, prev_ok)) if prev == raw_model => prev_ok,
                _ => {
                    let canon = canonical_model_label(raw_model);
                    let ok = model_filter.is_none_or(|m| canon == m);
                    last_turn_model = Some((raw_model, ok));
                    if ok {
                        let effort = parse_model_id(&canon).effort.as_str();
                        insert_unique_cow(&mut s_models, canon);
                        insert_unique_str(&mut s_efforts, effort);
                    }
                    ok
                }
            };
            if !matched {
                continue;
            }
            s_acc.add_turn(t);
            s_total_ops = s_total_ops.saturating_add(u64::from(t.total_logical_ops));
            if t.cache_miss {
                s_misses = s_misses.saturating_add(1);
            }
            if let Some(ms) = t.ts_ms {
                s_first = Some(s_first.map_or(ms, |c| c.min(ms)));
                s_last = Some(s_last.map_or(ms, |c| c.max(ms)));
                min_ts = Some(min_ts.map_or(ms, |c| c.min(ms)));
                max_ts = Some(max_ts.map_or(ms, |c| c.max(ms)));
            }
        }

        if s.bench.has_planner {
            s_acc.sessions = 1;
        }
        if s_acc.llm_turns > 0 || s_acc.sessions > 0 {
            total_acc.add_accum(&s_acc);
            by_surface_map
                .entry(s.surface.as_str())
                .or_default()
                .add_accum(&s_acc);
            by_kind_map.entry(kind_label).or_default().add_accum(&s_acc);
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

    let window_span_ms = match (filter.window.since_ms, filter.window.until_ms) {
        (Some(s), Some(u)) => Some(u.saturating_sub(s)),
        _ => filter
            .window
            .days
            .and_then(|d| i64::try_from(d).ok())
            .map(|d| d.saturating_mul(DAY_MS)),
    };
    if window_span_ms.is_none() {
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
    }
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
            .filter(|t| model_filter.is_none_or(|m| model_matches_canonical(&t.model, m)))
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
        add_bucket_kv(&mut b.by_tool_saved, ev.tool_name(), ev.tokens_saved);
        b.telemetry_round_trips_saved = b
            .telemetry_round_trips_saved
            .saturating_add(u64::from(ev.round_trips_saved));
    }
    let time_series: Vec<TimeBucketStats> = buckets.into_iter().map(|(_, v)| v).collect();

    let mut by_surface_acc: Vec<(&str, TokenAccum)> = by_surface_map.into_iter().collect();
    let mut by_kind_acc: Vec<(&str, TokenAccum)> = by_kind_map.into_iter().collect();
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

    let savings = build_savings_ledger(&telem_summary, &usage_split);
    let recommendations = generate_tuning_recommendations_with_telemetry(
        (transcript_status == TranscriptStatus::Ready).then_some(&metrics),
        None,
        (telemetry_enabled && telem_summary.coverage.is_complete() && telem_summary.calls > 0)
            .then_some(&telem_summary),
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
        runtime: Some(DashboardRuntimeInfo::current()),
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
            connections: crate::utils::telemetry::connections::ConnectionSummary::default(),
            sources,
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

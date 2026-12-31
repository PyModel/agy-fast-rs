//! Local telemetry aggregation, closed-loop decision engine, and `agy-fast telemetry` CLI.

pub mod cli;
mod health;
pub use health::{Coverage, ReadHealth};
pub mod decisions;
mod sessions;
pub mod sources;
pub use sessions::SessionHealth;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use serde::{Deserialize, Serialize};

use crate::utils::telemetry::{
    ReadEventsResult, ReasoningEffort, TelemetryEvent, TelemetrySurface, canonical_model_label,
    default_batch_size, is_false, is_zero_u32, parse_model_id, sanitize_diagnostic_summary,
    sanitize_model_name, valid_session_key,
};

pub use cli::run_telemetry_cli;
pub use decisions::{
    TelemetryDecisionContext, evaluate_telemetry_decisions,
    evaluate_telemetry_decisions_with_context,
};
pub use sources::{
    SourceEvents, SourceSummary, TelemetrySource, discover_telemetry_sources, merge_source_events,
    read_all_sources, summarize_sources,
};
pub(crate) use sources::{merge_source_events_cow, read_all_sources_with_legacy_count};

/// Filter criteria for aggregating or exporting local telemetry events.
#[derive(Debug, Clone, Default)]
pub struct TelemetryFilter {
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
    pub tool: Option<String>,
    pub surface: Option<TelemetrySurface>,
    pub workspace: Option<String>,
}

impl TelemetryFilter {
    #[must_use]
    pub fn matches(&self, ev: &TelemetryEvent) -> bool {
        self.matches_tool(ev, ev.tool_name())
    }

    fn matches_tool(&self, ev: &TelemetryEvent, observed_tool: &str) -> bool {
        if let Some(since) = self.since_ms
            && ev.ts_ms < since
        {
            return false;
        }
        if let Some(until) = self.until_ms
            && ev.ts_ms > until
        {
            return false;
        }
        if let Some(tool) = self.tool.as_deref() {
            let expected: &str = match crate::runtime::resolve_cli_tool_alias(Some(tool)) {
                Some(canonical) => canonical.as_str(),
                None => tool,
            };
            if !observed_tool.eq_ignore_ascii_case(expected) {
                return false;
            }
        }
        if let Some(surface) = self.surface
            && ev.surface != surface
            && !(ev.is_hook_attribution() && ev.observed_surface == Some(surface))
        {
            return false;
        }
        if let Some(ws) = self.workspace.as_deref()
            && ev.ws != ws
        {
            return false;
        }
        true
    }
}

/// Per-tool aggregated speed, token compression, cache, and reliability metrics.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolTelemetryStats {
    pub tool: String,
    pub calls: u64,
    pub errors: u64,
    pub error_rate: f64,
    pub p50_us: u64,
    pub p95_us: u64,
    #[serde(default)]
    pub net_p95_us: u64,
    pub max_us: u64,
    #[serde(default)]
    pub verify_us_total: u64,
    pub avg_batch_size: f64,
    pub round_trips_saved: u64,
    pub input_bytes: u64,
    pub raw_bytes: u64,
    pub emitted_bytes: u64,
    pub spilled_bytes: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub tokens_saved: u64,
    pub compression_ratio: f64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cache_hit_rate: Option<f64>,
    pub wire_clamped_count: u64,
    pub drift_recovered_total: u64,
    pub rollback_count: u64,
    #[serde(default)]
    pub checks_failed_total: u64,
    pub concurrency_saved_us: u64,
    #[serde(skip)]
    pub(crate) mcp_calls: u64,
    #[serde(skip)]
    pub(crate) mcp_net_p95_us: u64,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires fn(&T) -> bool"
)]
const fn is_default_batch_size(v: &u32) -> bool {
    *v <= default_batch_size()
}

/// Compact error sample surfaced by `agy-fast telemetry errors`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorSample {
    pub ts_ms: u64,
    pub surface: TelemetrySurface,
    pub tool: String,
    pub ws: String,
    pub total_us: u64,
    pub error_code: String,
    pub error_summary: String,
    #[serde(
        default = "default_batch_size",
        skip_serializing_if = "is_default_batch_size"
    )]
    pub batch_size: u32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub wire_clamped: bool,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub drift_recovered: u32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub rollback_triggered: bool,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub checks_failed: u32,
}

/// Compact slow-call sample surfaced by `agy-fast telemetry slow`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlowSample {
    pub ts_ms: u64,
    pub surface: TelemetrySurface,
    pub tool: String,
    pub ws: String,
    pub total_us: u64,
    #[serde(default)]
    pub verify_us: u64,
    pub batch_size: u32,
    pub emitted_bytes: u64,
    pub ok: bool,
}

/// Per-model live telemetry attribution bucket (strictly directly observed events, never guessed).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryModelStats {
    pub model: String,
    pub family: String,
    pub effort: String,
    pub calls: u64,
    pub errors: u64,
}

/// Per-effort live telemetry attribution bucket.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryEffortStats {
    pub effort: String,
    pub calls: u64,
    pub errors: u64,
}

/// Live `PostToolUse` hook attribution bucket mapping an observed `agy-fast` tool to model/effort.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryHookToolStats {
    pub tool: String,
    pub model: String,
    pub family: String,
    pub effort: String,
    pub calls: u64,
}

/// Live structural attribution coverage across filtered telemetry events and `PostToolUse` markers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryAttributionSummary {
    #[serde(default)]
    pub session_health: SessionHealth,
    pub attributed_calls: u64,
    pub unattributed_calls: u64,
    pub traced_calls: u64,
    pub session_correlated_calls: u64,
    pub hook_attributed_calls: u64,
    /// Observed calls with a host session key, independent of direct request attribution.
    #[serde(default)]
    pub hook_session_correlated_calls: u64,
    pub by_model: Vec<TelemetryModelStats>,
    pub by_effort: Vec<TelemetryEffortStats>,
    pub by_hook_tool: Vec<TelemetryHookToolStats>,
}

/// Complete local telemetry summary over filtered events.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySummary {
    pub events_total: usize,
    pub corrupt_lines: usize,
    #[serde(default)]
    pub unsupported_lines: usize,
    #[serde(default)]
    pub coverage: Coverage,
    #[serde(default)]
    pub read_errors: usize,
    pub files_read: usize,
    pub storage_bytes: u64,
    pub dropped_events: u64,
    pub calls: u64,
    pub errors: u64,
    pub error_rate: f64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub tokens_saved: u64,
    pub overall_compression_ratio: f64,
    pub round_trips_saved: u64,
    pub concurrency_saved_ms: f64,
    pub wire_clamped_total: u64,
    pub cache_hits_total: u64,
    pub cache_misses_total: u64,
    pub cache_hit_rate: Option<f64>,
    pub by_tool: Vec<ToolTelemetryStats>,
    pub by_surface: BTreeMap<String, u64>,
    pub error_counts: BTreeMap<String, u64>,
    pub recent_errors: Vec<ErrorSample>,
    pub slowest: Vec<SlowSample>,
    #[serde(default)]
    pub attribution: TelemetryAttributionSummary,
    /// See [`corrupted_args_quiet_until`].
    #[serde(skip)]
    pub(crate) corrupted_args_quiet_until: Option<u64>,
    /// Distinct tool names that recorded `corrupted_host_args` within this summary's window.
    #[serde(skip)]
    pub(crate) corrupted_arg_tools: BTreeSet<String>,
    #[serde(skip)]
    pub(crate) skeleton_hits_total: u64,
    #[serde(skip)]
    pub(crate) skeleton_misses_total: u64,
    #[serde(skip)]
    pub(crate) cli_skeleton_misses: u64,
    /// Distinct tool names that recorded skeleton cache lookups within this summary's window.
    #[serde(skip)]
    pub(crate) skeleton_tools: BTreeSet<String>,
    /// Distinct tool names that recorded cold `--cli` skeleton cache misses within this window.
    #[serde(skip)]
    pub(crate) cli_skeleton_tools: BTreeSet<String>,
}

impl TelemetrySummary {
    /// Whether the good calls went on long enough after corruption at `last_ms`, which can come
    /// from a transcript of a process that wrote no telemetry.
    pub(crate) fn corruption_ended(&self, last_ms: Option<i64>) -> bool {
        self.corrupted_args_quiet_until
            .zip(last_ms.and_then(|ms| u64::try_from(ms).ok()))
            .is_some_and(|(until, last)| until.saturating_sub(last) >= CORRUPTED_ARGS_QUIET_MS)
    }
}

/// Time and successful MCP calls without corrupted arguments that show that the active setting
/// stopped them.
const CORRUPTED_ARGS_QUIET_MS: u64 = 24 * 3600 * 1000;
const CORRUPTED_ARGS_QUIET_CALLS: usize = 100;

/// The latest good MCP call, when such calls went on long enough after the last corrupted arguments.
///
/// The host corrupts nested arguments of every tool in the same way, so only the time limits of
/// `filter` apply. Otherwise a view of one tool would hide corruption in another one.
fn corrupted_args_quiet_until(events: &[TelemetryEvent], filter: &TelemetryFilter) -> Option<u64> {
    let in_window = |ev: &TelemetryEvent| {
        filter.since_ms.is_none_or(|since| ev.ts_ms >= since)
            && filter.until_ms.is_none_or(|until| ev.ts_ms <= until)
    };
    let mut last_corrupted_ms: Option<u64> = None;
    let mut all_good_count = 0usize;
    let mut all_first: Option<u64> = None;
    let mut all_last: Option<u64> = None;
    for ev in events {
        if !in_window(ev) {
            continue;
        }
        if ev.error_code.as_deref() == Some("corrupted_host_args") {
            last_corrupted_ms = Some(last_corrupted_ms.map_or(ev.ts_ms, |m| m.max(ev.ts_ms)));
        }
        if ev.ok && ev.surface == TelemetrySurface::Mcp {
            all_good_count += 1;
            all_first = Some(all_first.map_or(ev.ts_ms, |m| m.min(ev.ts_ms)));
            all_last = Some(all_last.map_or(ev.ts_ms, |m| m.max(ev.ts_ms)));
        }
    }

    let (good_count, first, last) = if let Some(bad) = last_corrupted_ms {
        let mut count = 0usize;
        let mut min_ts: Option<u64> = None;
        let mut max_ts: Option<u64> = None;
        for ev in events {
            if in_window(ev) && ev.ok && ev.surface == TelemetrySurface::Mcp && ev.ts_ms > bad {
                count += 1;
                min_ts = Some(min_ts.map_or(ev.ts_ms, |m| m.min(ev.ts_ms)));
                max_ts = Some(max_ts.map_or(ev.ts_ms, |m| m.max(ev.ts_ms)));
            }
        }
        (count, min_ts?, max_ts?)
    } else {
        (all_good_count, all_first?, all_last?)
    };

    (good_count >= CORRUPTED_ARGS_QUIET_CALLS
        && last.saturating_sub(last_corrupted_ms.unwrap_or(first)) >= CORRUPTED_ARGS_QUIET_MS)
        .then_some(last)
}

fn u64_to_f64(v: u64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "telemetry display ratios tolerate f64 precision for counts > 2^53"
    )]
    {
        v as f64
    }
}

fn percentile_sorted(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let last = sorted.len().saturating_sub(1);
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "pct in [0.0, 1.0] clamped to valid slice index"
    )]
    let idx = ((last as f64) * pct).round().clamp(0.0, last as f64) as usize;
    sorted.get(idx).copied().unwrap_or(0)
}

#[derive(Default)]
struct ToolAccum {
    errors: u64,
    latencies: Vec<u64>,
    net_latencies: Vec<u64>,
    mcp_net_latencies: Vec<u64>,
    verify_us_total: u64,
    batch_sum: u64,
    round_trips_saved: u64,
    input_bytes: u64,
    raw_bytes: u64,
    usable_raw_bytes: u64,
    emitted_bytes: u64,
    spilled_bytes: u64,
    tokens_in: u64,
    tokens_out: u64,
    tokens_saved: u64,
    cache_hits: u64,
    cache_misses: u64,
    wire_clamped_count: u64,
    drift_recovered_total: u64,
    rollback_count: u64,
    checks_failed_total: u64,
    concurrency_saved_us: u64,
}

/// Aggregate filtered telemetry events into per-tool stats, error taxonomy, and slow samples.
#[must_use]
pub fn aggregate_events(read: &ReadEventsResult, filter: &TelemetryFilter) -> TelemetrySummary {
    aggregate_with_samples(read, filter, 25, 20)
}

// Only keep indices for the requested samples. Break ties by source position so
// equal timestamps and durations retain the stable order of the original stream.
type SampleRank = (Reverse<u64>, Reverse<u64>, usize);

fn keep_sample(samples: &mut BinaryHeap<SampleRank>, limit: usize, rank: SampleRank) {
    if samples.len() < limit {
        samples.push(rank);
    } else if let Some(mut worst) = samples.peek_mut()
        && rank < *worst
    {
        *worst = rank;
    }
}

fn aggregate_with_samples(
    read: &ReadEventsResult,
    filter: &TelemetryFilter,
    error_limit: usize,
    slow_limit: usize,
) -> TelemetrySummary {
    let mut tools: BTreeMap<String, ToolAccum> = BTreeMap::new();
    let mut by_surface: BTreeMap<String, u64> = BTreeMap::new();
    let mut error_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut error_events = BinaryHeap::new();
    let mut slow_events = BinaryHeap::new();

    let mut calls = 0u64;
    let mut errors = 0u64;
    let mut tokens_in = 0u64;
    let mut tokens_out = 0u64;
    let mut tokens_saved = 0u64;
    let mut total_usable_raw = 0u64;
    let mut total_emitted = 0u64;
    let mut round_trips_saved = 0u64;
    let mut concurrency_saved_us = 0u64;
    let mut wire_clamped_total = 0u64;
    let mut cache_hits_total = 0u64;
    let mut cache_misses_total = 0u64;
    let mut skeleton_hits_total = 0u64;
    let mut skeleton_misses_total = 0u64;
    let mut cli_skeleton_misses = 0u64;
    let mut skeleton_tools: BTreeSet<String> = BTreeSet::new();
    let mut cli_skeleton_tools: BTreeSet<String> = BTreeSet::new();
    let mut corrupted_arg_tools: BTreeSet<String> = BTreeSet::new();

    let mut attributed_calls = 0u64;
    let mut unattributed_calls = 0u64;
    let mut traced_calls = 0u64;
    let mut session_correlated_calls = 0u64;
    let mut attr_by_model: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut attr_by_effort: BTreeMap<String, (u64, u64)> = BTreeMap::new();

    let mut session_counts = sessions::SessionCounts::default();
    for (index, ev) in read.events.iter().enumerate() {
        let selected = filter.matches(ev);
        session_counts.direct(ev, selected, filter.until_ms);
        if !selected {
            continue;
        }
        let tool = ev.tool_name();
        calls += 1;
        *by_surface
            .entry(ev.surface.as_str().to_owned())
            .or_insert(0) += 1;
        if ev.trace_id.as_deref().is_some_and(|s| !s.is_empty()) {
            traced_calls += 1;
        }
        if ev.session_key.as_deref().is_some_and(valid_session_key) {
            session_correlated_calls += 1;
        }
        if let Some(clean_model) = ev.model.as_deref().and_then(sanitize_model_name) {
            attributed_calls += 1;
            let canonical_model = canonical_model_label(&clean_model).into_owned();
            let parsed = parse_model_id(&canonical_model);
            let effort_key = ev
                .effort
                .as_deref()
                .and_then(ReasoningEffort::parse_token)
                .unwrap_or(parsed.effort)
                .as_str()
                .to_owned();
            let m_entry = attr_by_model.entry(canonical_model).or_insert((0, 0));
            m_entry.0 += 1;
            if !ev.ok {
                m_entry.1 += 1;
            }
            let e_entry = attr_by_effort.entry(effort_key).or_insert((0, 0));
            e_entry.0 += 1;
            if !ev.ok {
                e_entry.1 += 1;
            }
        } else {
            unattributed_calls += 1;
        }

        let hits = u64::from(ev.file_index_hits)
            .saturating_add(u64::from(ev.trigram_hits))
            .saturating_add(u64::from(ev.skeleton_hits));
        let misses = u64::from(ev.file_index_misses)
            .saturating_add(u64::from(ev.trigram_misses))
            .saturating_add(u64::from(ev.skeleton_misses));
        cache_hits_total = cache_hits_total.saturating_add(hits);
        cache_misses_total = cache_misses_total.saturating_add(misses);
        skeleton_hits_total = skeleton_hits_total.saturating_add(u64::from(ev.skeleton_hits));
        skeleton_misses_total = skeleton_misses_total.saturating_add(u64::from(ev.skeleton_misses));
        if ev.skeleton_hits > 0 || ev.skeleton_misses > 0 {
            skeleton_tools.insert(tool.to_owned());
        }
        if ev.surface == TelemetrySurface::Cli && ev.skeleton_misses > 0 {
            cli_skeleton_misses = cli_skeleton_misses.saturating_add(u64::from(ev.skeleton_misses));
            cli_skeleton_tools.insert(tool.to_owned());
        }

        let usable = !ev.rollback_triggered && (ev.ok || ev.checks_failed > 0);
        let credited_raw = if usable {
            ev.raw_bytes.max(ev.emitted_bytes)
        } else {
            ev.emitted_bytes
        };
        tokens_in = tokens_in.saturating_add(ev.tokens_in);
        tokens_out = tokens_out.saturating_add(ev.tokens_out);
        tokens_saved = tokens_saved.saturating_add(ev.tokens_saved);
        total_usable_raw = total_usable_raw.saturating_add(credited_raw);
        total_emitted = total_emitted.saturating_add(ev.emitted_bytes);
        round_trips_saved = round_trips_saved.saturating_add(u64::from(ev.round_trips_saved));
        concurrency_saved_us = concurrency_saved_us.saturating_add(ev.concurrency_saved_us);
        if ev.wire_clamped && ev.surface != TelemetrySurface::Hook {
            wire_clamped_total += 1;
        }

        if !ev.ok {
            errors += 1;
            let code = ev.error_code.as_deref().unwrap_or("tool_error");
            *error_counts.entry(code.to_owned()).or_insert(0) += 1;
            if code == "corrupted_host_args" {
                corrupted_arg_tools.insert(tool.to_owned());
            }
            keep_sample(
                &mut error_events,
                error_limit,
                (Reverse(0), Reverse(ev.ts_ms), index),
            );
        }

        keep_sample(
            &mut slow_events,
            slow_limit,
            (Reverse(ev.total_us), Reverse(ev.ts_ms), index),
        );

        let acc = tools.entry(tool.to_owned()).or_default();
        if !ev.ok {
            acc.errors += 1;
        }
        acc.latencies.push(ev.total_us);
        let net_us = ev.total_us.saturating_sub(ev.verify_us);
        acc.net_latencies.push(net_us);
        if ev.surface == TelemetrySurface::Mcp {
            acc.mcp_net_latencies.push(net_us);
        }
        acc.verify_us_total = acc.verify_us_total.saturating_add(ev.verify_us);
        acc.batch_sum = acc
            .batch_sum
            .saturating_add(u64::from(ev.batch_size.max(1)));
        acc.round_trips_saved = acc
            .round_trips_saved
            .saturating_add(u64::from(ev.round_trips_saved));
        acc.input_bytes = acc.input_bytes.saturating_add(ev.input_bytes);
        acc.raw_bytes = acc.raw_bytes.saturating_add(ev.raw_bytes);
        acc.usable_raw_bytes = acc.usable_raw_bytes.saturating_add(credited_raw);
        acc.emitted_bytes = acc.emitted_bytes.saturating_add(ev.emitted_bytes);
        acc.spilled_bytes = acc.spilled_bytes.saturating_add(ev.spilled_bytes);
        acc.tokens_in = acc.tokens_in.saturating_add(ev.tokens_in);
        acc.tokens_out = acc.tokens_out.saturating_add(ev.tokens_out);
        acc.tokens_saved = acc.tokens_saved.saturating_add(ev.tokens_saved);
        acc.cache_hits = acc.cache_hits.saturating_add(hits);
        acc.cache_misses = acc.cache_misses.saturating_add(misses);
        if ev.wire_clamped {
            acc.wire_clamped_count += 1;
        }
        acc.drift_recovered_total = acc
            .drift_recovered_total
            .saturating_add(u64::from(ev.drift_recovered));
        if ev.rollback_triggered {
            acc.rollback_count += 1;
        }
        acc.checks_failed_total = acc
            .checks_failed_total
            .saturating_add(u64::from(ev.checks_failed));
        acc.concurrency_saved_us = acc
            .concurrency_saved_us
            .saturating_add(ev.concurrency_saved_us);
    }

    let mut by_tool: Vec<ToolTelemetryStats> = tools
        .into_iter()
        .map(|(tool, mut acc)| {
            acc.latencies.sort_unstable();
            acc.net_latencies.sort_unstable();
            acc.mcp_net_latencies.sort_unstable();
            let calls = u64::try_from(acc.latencies.len()).unwrap_or(u64::MAX);
            let p50_us = percentile_sorted(&acc.latencies, 0.50);
            let p95_us = percentile_sorted(&acc.latencies, 0.95);
            let net_p95_us = percentile_sorted(&acc.net_latencies, 0.95);
            let mcp_net_p95_us = percentile_sorted(&acc.mcp_net_latencies, 0.95);
            let max_us = acc.latencies.last().copied().unwrap_or(0);
            let cache_total = acc.cache_hits.saturating_add(acc.cache_misses);
            let cache_hit_rate =
                (cache_total > 0).then(|| u64_to_f64(acc.cache_hits) / u64_to_f64(cache_total));
            let compression_ratio = if acc.emitted_bytes > 0 {
                u64_to_f64(acc.usable_raw_bytes) / u64_to_f64(acc.emitted_bytes)
            } else {
                1.0
            };
            ToolTelemetryStats {
                tool,
                calls,
                errors: acc.errors,
                error_rate: if calls > 0 {
                    u64_to_f64(acc.errors) / u64_to_f64(calls)
                } else {
                    0.0
                },
                p50_us,
                p95_us,
                net_p95_us,
                max_us,
                verify_us_total: acc.verify_us_total,
                avg_batch_size: if calls > 0 {
                    u64_to_f64(acc.batch_sum) / u64_to_f64(calls)
                } else {
                    0.0
                },
                round_trips_saved: acc.round_trips_saved,
                input_bytes: acc.input_bytes,
                raw_bytes: acc.raw_bytes,
                emitted_bytes: acc.emitted_bytes,
                spilled_bytes: acc.spilled_bytes,
                tokens_in: acc.tokens_in,
                tokens_out: acc.tokens_out,
                tokens_saved: acc.tokens_saved,
                compression_ratio,
                cache_hits: acc.cache_hits,
                cache_misses: acc.cache_misses,
                cache_hit_rate,
                wire_clamped_count: acc.wire_clamped_count,
                drift_recovered_total: acc.drift_recovered_total,
                rollback_count: acc.rollback_count,
                checks_failed_total: acc.checks_failed_total,
                concurrency_saved_us: acc.concurrency_saved_us,
                mcp_calls: u64::try_from(acc.mcp_net_latencies.len()).unwrap_or(u64::MAX),
                mcp_net_p95_us,
            }
        })
        .collect();
    by_tool.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.tool.cmp(&b.tool)));

    let recent_errors = error_events
        .into_sorted_vec()
        .into_iter()
        .map(|(_, _, index)| &read.events[index])
        .map(|ev| ErrorSample {
            ts_ms: ev.ts_ms,
            surface: ev.surface,
            tool: ev.tool_name().to_owned(),
            ws: ev.ws.clone(),
            total_us: ev.total_us,
            error_code: ev.error_code.as_deref().unwrap_or("tool_error").to_owned(),
            error_summary: ev
                .error_summary
                .as_deref()
                .map_or_default(sanitize_diagnostic_summary),
            batch_size: ev.batch_size.max(default_batch_size()),
            wire_clamped: ev.wire_clamped,
            drift_recovered: ev.drift_recovered,
            rollback_triggered: ev.rollback_triggered,
            checks_failed: ev.checks_failed,
        })
        .collect();

    let slowest = slow_events
        .into_sorted_vec()
        .into_iter()
        .map(|(_, _, index)| &read.events[index])
        .map(|ev| SlowSample {
            ts_ms: ev.ts_ms,
            surface: ev.surface,
            tool: ev.tool_name().to_owned(),
            ws: ev.ws.clone(),
            total_us: ev.total_us,
            verify_us: ev.verify_us,
            batch_size: ev.batch_size,
            emitted_bytes: ev.emitted_bytes,
            ok: ev.ok,
        })
        .collect();

    let cache_total = cache_hits_total.saturating_add(cache_misses_total);
    let cache_hit_rate =
        (cache_total > 0).then(|| u64_to_f64(cache_hits_total) / u64_to_f64(cache_total));
    let overall_compression_ratio = if total_emitted > 0 {
        u64_to_f64(total_usable_raw) / u64_to_f64(total_emitted)
    } else {
        1.0
    };

    let mut hook_attributed_calls = 0u64;
    let mut hook_session_correlated_calls = 0;
    let mut hook_tool_map: BTreeMap<(String, String), u64> = BTreeMap::new();
    for ev in &read.hook_attributions {
        let observed_tool = sessions::observed_tool(ev).unwrap_or("unknown");
        let selected = filter.matches_tool(ev, observed_tool);
        session_counts.observe(ev, selected);
        if !selected || ev.observed_outcome == Some(crate::utils::telemetry::HookOutcome::Failed) {
            continue;
        }
        if ev.session_key.as_deref().is_some_and(valid_session_key) {
            hook_session_correlated_calls += 1;
        }
        let Some(clean_model) = ev.model.as_deref().and_then(sanitize_model_name) else {
            continue;
        };
        let canonical_model = canonical_model_label(&clean_model).into_owned();
        hook_attributed_calls += 1;
        *hook_tool_map
            .entry((observed_tool.to_owned(), canonical_model))
            .or_insert(0) += 1;
    }

    let mut attr_models: Vec<TelemetryModelStats> = attr_by_model
        .into_iter()
        .map(|(model, (c, e))| {
            let parsed = parse_model_id(&model);
            TelemetryModelStats {
                model,
                family: parsed.family,
                effort: parsed.effort.as_str().to_owned(),
                calls: c,
                errors: e,
            }
        })
        .collect();
    attr_models.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.model.cmp(&b.model)));

    let mut attr_efforts: Vec<TelemetryEffortStats> = attr_by_effort
        .into_iter()
        .map(|(effort, (c, e))| TelemetryEffortStats {
            effort,
            calls: c,
            errors: e,
        })
        .collect();
    attr_efforts.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.effort.cmp(&b.effort)));

    let mut by_hook_tool: Vec<TelemetryHookToolStats> = hook_tool_map
        .into_iter()
        .map(|((tool, model), c)| {
            let parsed = parse_model_id(&model);
            TelemetryHookToolStats {
                tool,
                model,
                family: parsed.family,
                effort: parsed.effort.as_str().to_owned(),
                calls: c,
            }
        })
        .collect();
    by_hook_tool.sort_by(|a, b| {
        b.calls
            .cmp(&a.calls)
            .then_with(|| a.tool.cmp(&b.tool))
            .then_with(|| a.model.cmp(&b.model))
    });

    let attribution = TelemetryAttributionSummary {
        session_health: session_counts.finish(),
        attributed_calls,
        unattributed_calls,
        traced_calls,
        session_correlated_calls,
        hook_attributed_calls,
        hook_session_correlated_calls,
        by_model: attr_models,
        by_effort: attr_efforts,
        by_hook_tool,
    };

    let health = ReadHealth::new(read, filter);
    TelemetrySummary {
        coverage: health.coverage,
        unsupported_lines: read.unsupported_lines,
        read_errors: read.read_errors,
        events_total: read.events.len(),
        corrupt_lines: read.corrupt_lines,
        files_read: read.files_read,
        storage_bytes: read.total_bytes,
        dropped_events: health.dropped_events,
        calls,
        errors,
        error_rate: if calls > 0 {
            u64_to_f64(errors) / u64_to_f64(calls)
        } else {
            0.0
        },
        tokens_in,
        tokens_out,
        tokens_saved,
        overall_compression_ratio,
        round_trips_saved,
        concurrency_saved_ms: u64_to_f64(concurrency_saved_us) / 1000.0,
        wire_clamped_total,
        cache_hits_total,
        cache_misses_total,
        cache_hit_rate,
        by_tool,
        by_surface,
        error_counts,
        recent_errors,
        slowest,
        attribution,
        corrupted_args_quiet_until: corrupted_args_quiet_until(&read.events, filter),
        corrupted_arg_tools,
        skeleton_hits_total,
        skeleton_misses_total,
        cli_skeleton_misses,
        skeleton_tools,
        cli_skeleton_tools,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_events_persist_only_canonical_tool_names() -> Result<(), Box<dyn std::error::Error>> {
        use crate::utils::telemetry::{CallStats, build_event, serialize_event_bounded};

        let work = tempfile::tempdir()?;
        for (name, expected) in [
            ("caller-provided-value", "unknown"),
            ("telemetry_gap", "unknown"),
            ("search", "batch_search"),
            ("OUTLINE", "quick_outline"),
            (" pack ", "read_slices"),
            ("edit", "apply_edits"),
            ("checks", "run_checks"),
            ("read_slices", "read_slices"),
        ] {
            let event = build_event(
                TelemetrySurface::Cli,
                name,
                work.path(),
                20,
                1,
                16,
                0,
                "Error: unknown --cli command",
                true,
                &CallStats::default(),
            );
            let line = serialize_event_bounded(&event).ok_or("missing event")?;
            let persisted: TelemetryEvent = serde_json::from_str(&line)?;
            assert_eq!(persisted.tool, expected);
            assert_eq!(persisted.error_code.as_deref(), Some("protocol_error"));
            assert!(!line.contains("caller-provided-value"));
        }
        Ok(())
    }

    #[test]
    fn only_retained_errors_are_scrubbed_and_keep_their_own_details() {
        use crate::utils::telemetry::redact::DIAGNOSTIC_SCRUBS;

        let mut read = ReadEventsResult::default();
        for i in 1..=1000_u32 {
            let mut error = TelemetryEvent::gap_marker("ws:aabbccddeeff".to_owned(), 0);
            "run_checks".clone_into(&mut error.tool);
            error.ok = false;
            error.ts_ms = u64::from(i);
            error.checks_failed = i;
            error.error_summary = Some(format!("failure {i} in /home/example/repo"));
            read.events.push(error);
        }
        read.events.rotate_left(993);
        let before = DIAGNOSTIC_SCRUBS.get();
        let summary = aggregate_events(&read, &TelemetryFilter::default());
        assert_eq!(DIAGNOSTIC_SCRUBS.get() - before, 25);
        assert_eq!(summary.errors, 1000);
        assert_eq!(summary.error_counts["tool_error"], 1000);
        assert_eq!(summary.recent_errors.len(), 25);
        for (error, i) in summary.recent_errors.iter().zip((976..=1000_u32).rev()) {
            assert_eq!(error.ts_ms, u64::from(i));
            assert_eq!(error.checks_failed, i);
            assert_eq!(error.error_summary, format!("failure {i} in <path>"));
        }
    }

    #[test]
    fn aggregate_events_resanitizes_stored_summaries_and_emits_only_active_flags()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut stored = TelemetryEvent::gap_marker("ws:aabbccddeeff".to_owned(), 0);
        stored.tool = "apply_edits".to_owned();
        stored.ts_ms = 1_797_700_000_000;
        stored.ok = false;
        stored.batch_size = 4;
        stored.rollback_triggered = true;
        stored.wire_clamped = true;
        stored.drift_recovered = 2;
        stored.checks_failed = 1;
        stored.error_code = Some("rollback".to_owned());
        stored.error_summary = Some(format!(
            "Failed at C:/Users/alice/secret.rs with ghp_{}",
            "a1".repeat(16)
        ));

        let mut plain = TelemetryEvent::gap_marker("ws:aabbccddeeff".to_owned(), 0);
        plain.tool = "batch_search".to_owned();
        plain.ts_ms = 1_797_700_001_000;
        plain.ok = false;
        plain.batch_size = 1;
        plain.error_code = Some("timeout".to_owned());
        plain.error_summary = Some("Timed out".to_owned());

        let read = ReadEventsResult {
            events: vec![stored, plain],
            gap_markers: Vec::new(),
            hook_attributions: Vec::new(),
            corrupt_lines: 0,
            unsupported_lines: 0,
            files_read: 1,
            read_errors: 0,
            total_bytes: 256,
        };
        let summary = aggregate_events(&read, &TelemetryFilter::default());
        assert_eq!(summary.recent_errors.len(), 2);

        let plain_json = serde_json::to_value(&summary.recent_errors[0])?;
        assert_eq!(plain_json["tool"], "batch_search");
        assert!(plain_json.get("batchSize").is_none());
        assert!(plain_json.get("wireClamped").is_none());
        assert!(plain_json.get("rollbackTriggered").is_none());
        assert!(plain_json.get("driftRecovered").is_none());
        assert!(plain_json.get("checksFailed").is_none());
        assert_eq!(
            serde_json::from_value::<ErrorSample>(plain_json)?.batch_size,
            1
        );

        let stored_sample = &summary.recent_errors[1];
        assert!(!stored_sample.error_summary.contains("alice"));
        assert!(!stored_sample.error_summary.contains("ghp_"));
        assert!(stored_sample.error_summary.contains("<path>"));
        assert!(stored_sample.error_summary.contains("[REDACTED]"));
        let stored_json = serde_json::to_value(stored_sample)?;
        assert_eq!(stored_json["batchSize"], 4);
        assert_eq!(stored_json["wireClamped"], true);
        assert_eq!(stored_json["rollbackTriggered"], true);
        assert_eq!(stored_json["driftRecovered"], 2);
        assert_eq!(stored_json["checksFailed"], 1);
        assert_eq!(
            serde_json::from_value::<ErrorSample>(stored_json)?.batch_size,
            4
        );
        Ok(())
    }
}

//! Local telemetry aggregation, closed-loop decision engine, and `agy-fast telemetry` CLI.

pub mod cli;
pub mod decisions;
pub mod sources;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::utils::telemetry::{
    ReadEventsResult, ReasoningEffort, TelemetryEvent, TelemetrySurface, dropped_event_count,
    parse_model_id, sanitize_model_name,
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
        if let Some(tool) = self.tool.as_deref()
            && !ev.tool.eq_ignore_ascii_case(tool)
        {
            return false;
        }
        if let Some(surface) = self.surface
            && ev.surface != surface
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
    pub(crate) has_alert_latency_stats: bool,
    #[serde(skip)]
    pub(crate) alert_calls: u64,
    #[serde(skip)]
    pub(crate) alert_net_p95_us: u64,
    #[serde(skip)]
    pub(crate) mcp_calls: u64,
    #[serde(skip)]
    pub(crate) mcp_net_p95_us: u64,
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
    pub attributed_calls: u64,
    pub unattributed_calls: u64,
    pub traced_calls: u64,
    pub session_correlated_calls: u64,
    pub hook_attributed_calls: u64,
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
    let window = TelemetryFilter {
        since_ms: filter.since_ms,
        until_ms: filter.until_ms,
        ..TelemetryFilter::default()
    };
    let in_window = || events.iter().filter(|ev| window.matches(ev));
    let last_corrupted_ms = in_window()
        .filter(|ev| ev.error_code.as_deref() == Some("corrupted_host_args"))
        .map(|ev| ev.ts_ms)
        .max();
    let good_calls: Vec<u64> = in_window()
        .filter(|ev| ev.ok && ev.surface == TelemetrySurface::Mcp)
        .map(|ev| ev.ts_ms)
        .filter(|ts| last_corrupted_ms.is_none_or(|bad| *ts > bad))
        .collect();
    let first = good_calls.iter().copied().min()?;
    let last = good_calls.iter().copied().max()?;
    (good_calls.len() >= CORRUPTED_ARGS_QUIET_CALLS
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
    calls: u64,
    errors: u64,
    latencies: Vec<u64>,
    net_latencies: Vec<u64>,
    alert_net_latencies: Vec<u64>,
    mcp_calls: u64,
    mcp_net_latencies: Vec<u64>,
    verify_us_total: u64,
    batch_sum: u64,
    round_trips_saved: u64,
    input_bytes: u64,
    raw_bytes: u64,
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
    let mut tools: BTreeMap<String, ToolAccum> = BTreeMap::new();
    let mut by_surface: BTreeMap<String, u64> = BTreeMap::new();
    let mut error_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut recent_errors: Vec<ErrorSample> = Vec::new();
    let mut all_slow: Vec<SlowSample> = Vec::new();

    let mut calls = 0u64;
    let mut errors = 0u64;
    let mut tokens_in = 0u64;
    let mut tokens_out = 0u64;
    let mut tokens_saved = 0u64;
    let mut total_raw = 0u64;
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

    for ev in &read.events {
        if !filter.matches(ev) {
            continue;
        }
        calls += 1;
        *by_surface
            .entry(ev.surface.as_str().to_owned())
            .or_insert(0) += 1;
        if ev.trace_id.as_deref().is_some_and(|s| !s.is_empty()) {
            traced_calls += 1;
        }
        if ev.session_key.as_deref().is_some_and(|s| !s.is_empty()) {
            session_correlated_calls += 1;
        }
        if let Some(clean_model) = ev.model.as_deref().and_then(sanitize_model_name) {
            attributed_calls += 1;
            let parsed = parse_model_id(&clean_model);
            let effort_key = ev
                .effort
                .as_deref()
                .and_then(ReasoningEffort::parse_token)
                .unwrap_or(parsed.effort)
                .as_str()
                .to_owned();
            let m_entry = attr_by_model.entry(parsed.raw).or_insert((0, 0));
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
            skeleton_tools.insert(ev.tool.clone());
        }
        if ev.surface == TelemetrySurface::Cli && ev.skeleton_misses > 0 {
            cli_skeleton_misses = cli_skeleton_misses.saturating_add(u64::from(ev.skeleton_misses));
            cli_skeleton_tools.insert(ev.tool.clone());
        }

        tokens_in = tokens_in.saturating_add(ev.tokens_in);
        tokens_out = tokens_out.saturating_add(ev.tokens_out);
        tokens_saved = tokens_saved.saturating_add(ev.tokens_saved);
        total_raw = total_raw.saturating_add(ev.raw_bytes);
        total_emitted = total_emitted.saturating_add(ev.emitted_bytes);
        round_trips_saved = round_trips_saved.saturating_add(u64::from(ev.round_trips_saved));
        concurrency_saved_us = concurrency_saved_us.saturating_add(ev.concurrency_saved_us);
        if ev.wire_clamped && ev.surface != TelemetrySurface::Hook {
            wire_clamped_total += 1;
        }

        if !ev.ok {
            errors += 1;
            let code = ev
                .error_code
                .clone()
                .unwrap_or_else(|| "tool_error".to_owned());
            *error_counts.entry(code.clone()).or_insert(0) += 1;
            if code == "corrupted_host_args" {
                corrupted_arg_tools.insert(ev.tool.clone());
            }
            recent_errors.push(ErrorSample {
                ts_ms: ev.ts_ms,
                surface: ev.surface,
                tool: ev.tool.clone(),
                ws: ev.ws.clone(),
                total_us: ev.total_us,
                error_code: code,
                error_summary: ev.error_summary.clone().unwrap_or_default(),
            });
        }

        all_slow.push(SlowSample {
            ts_ms: ev.ts_ms,
            surface: ev.surface,
            tool: ev.tool.clone(),
            ws: ev.ws.clone(),
            total_us: ev.total_us,
            verify_us: ev.verify_us,
            batch_size: ev.batch_size,
            emitted_bytes: ev.emitted_bytes,
            ok: ev.ok,
        });

        let acc = tools.entry(ev.tool.clone()).or_default();
        acc.calls += 1;
        if !ev.ok {
            acc.errors += 1;
        }
        acc.latencies.push(ev.total_us);
        let net_us = ev.total_us.saturating_sub(ev.verify_us);
        acc.net_latencies.push(net_us);
        // Pre-v0.8.0 `apply_edits` events with inline `verify` did not record `verify_us` yet,
        // so their multi-kilobyte compacted verify output (`raw_bytes > emitted_bytes` without wire
        // clamping) would otherwise trigger false slow-edit alerts.
        let legacy_unmeasured_verify = ev.tool == "apply_edits"
            && ev.verify_us == 0
            && !ev.wire_clamped
            && ev.raw_bytes > ev.emitted_bytes
            && ev.total_us >= 500_000;
        if !legacy_unmeasured_verify {
            acc.alert_net_latencies.push(net_us);
            if ev.surface == TelemetrySurface::Mcp {
                acc.mcp_calls += 1;
                acc.mcp_net_latencies.push(net_us);
            }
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
            acc.alert_net_latencies.sort_unstable();
            acc.mcp_net_latencies.sort_unstable();
            let p50_us = percentile_sorted(&acc.latencies, 0.50);
            let p95_us = percentile_sorted(&acc.latencies, 0.95);
            let net_p95_us = percentile_sorted(&acc.net_latencies, 0.95);
            let alert_net_p95_us = percentile_sorted(&acc.alert_net_latencies, 0.95);
            let mcp_net_p95_us = percentile_sorted(&acc.mcp_net_latencies, 0.95);
            let max_us = acc.latencies.last().copied().unwrap_or(0);
            let cache_total = acc.cache_hits.saturating_add(acc.cache_misses);
            let cache_hit_rate =
                (cache_total > 0).then(|| u64_to_f64(acc.cache_hits) / u64_to_f64(cache_total));
            let compression_ratio = if acc.emitted_bytes > 0 {
                u64_to_f64(acc.raw_bytes.max(acc.emitted_bytes)) / u64_to_f64(acc.emitted_bytes)
            } else {
                1.0
            };
            ToolTelemetryStats {
                tool,
                calls: acc.calls,
                errors: acc.errors,
                error_rate: if acc.calls > 0 {
                    u64_to_f64(acc.errors) / u64_to_f64(acc.calls)
                } else {
                    0.0
                },
                p50_us,
                p95_us,
                net_p95_us,
                max_us,
                verify_us_total: acc.verify_us_total,
                avg_batch_size: if acc.calls > 0 {
                    u64_to_f64(acc.batch_sum) / u64_to_f64(acc.calls)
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
                has_alert_latency_stats: true,
                alert_calls: u64::try_from(acc.alert_net_latencies.len()).unwrap_or(u64::MAX),
                alert_net_p95_us,
                mcp_calls: acc.mcp_calls,
                mcp_net_p95_us,
            }
        })
        .collect();
    by_tool.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.tool.cmp(&b.tool)));

    recent_errors.sort_by_key(|a| std::cmp::Reverse(a.ts_ms));
    recent_errors.truncate(25);

    all_slow.sort_by(|a, b| {
        b.total_us
            .cmp(&a.total_us)
            .then_with(|| b.ts_ms.cmp(&a.ts_ms))
    });
    all_slow.truncate(20);

    let cache_total = cache_hits_total.saturating_add(cache_misses_total);
    let cache_hit_rate =
        (cache_total > 0).then(|| u64_to_f64(cache_hits_total) / u64_to_f64(cache_total));
    let overall_compression_ratio = if total_emitted > 0 {
        u64_to_f64(total_raw.max(total_emitted)) / u64_to_f64(total_emitted)
    } else {
        1.0
    };

    let mut hook_attributed_calls = 0u64;
    let mut hook_tool_map: BTreeMap<(String, String), u64> = BTreeMap::new();
    for ev in &read.hook_attributions {
        if let Some(since) = filter.since_ms
            && ev.ts_ms < since
        {
            continue;
        }
        if let Some(until) = filter.until_ms
            && ev.ts_ms > until
        {
            continue;
        }
        if let Some(ws) = filter.workspace.as_deref()
            && ev.ws != ws
        {
            continue;
        }
        if let Some(surface) = filter.surface
            && ev.surface != surface
        {
            continue;
        }
        let observed_tool = ev
            .observed_tool
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("unknown");
        if let Some(tool) = filter.tool.as_deref()
            && !observed_tool.eq_ignore_ascii_case(tool)
        {
            continue;
        }
        let Some(raw_model) = ev.model.as_deref().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let parsed = parse_model_id(raw_model);
        hook_attributed_calls += 1;
        *hook_tool_map
            .entry((observed_tool.to_owned(), parsed.raw))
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
        attributed_calls,
        unattributed_calls,
        traced_calls,
        session_correlated_calls,
        hook_attributed_calls,
        by_model: attr_models,
        by_effort: attr_efforts,
        by_hook_tool,
    };

    TelemetrySummary {
        events_total: read.events.len(),
        corrupt_lines: read.corrupt_lines,
        files_read: read.files_read,
        storage_bytes: read.total_bytes,
        dropped_events: dropped_event_count(
            read.events
                .iter()
                .chain(&read.gap_markers)
                .filter(|ev| filter.matches(ev)),
        ),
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
        slowest: all_slow,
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

//! Versioned NDJSON telemetry event schema, validation, and construction helpers.

use std::path::Path;
use std::sync::atomic::Ordering;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::attribution::{EventAttribution, parse_model_id, sanitize_model_name};
use super::redact::{self, classify_error, hash_workspace};
use super::stats::CallStats;
use super::storage;

/// Current NDJSON telemetry event schema version.
/// Monotonically higher than legacy v1/v2 records so pre-upgrade lines in
/// `events.jsonl` and `hook-attributions.jsonl` are rejected rather than misread.
pub const TELEMETRY_SCHEMA_VERSION: u8 = 3;

/// Tool name of a gap marker: written once at shutdown by a server that lost events after its
/// last recorded one, so the loss still reaches the store. Readers keep markers out of call stats.
pub const GAP_MARKER_TOOL: &str = "telemetry_gap";

/// Tool name of a `PostToolUse` live model/effort attribution record for an `agy-fast` tool call.
/// Readers keep these out of `calls` and latency stats so MCP/CLI calls are never double-counted.
pub const HOOK_ATTRIBUTION_TOOL: &str = "hook_attribution";

/// Runtime entry point that handled an invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TelemetrySurface {
    Mcp,
    Cli,
    Hook,
}

impl TelemetrySurface {
    // A rejected --cli command can be arbitrary caller data. Only retain known names.
    fn tool_replacement(self, raw: &str) -> Option<&'static str> {
        if self != Self::Cli {
            return None;
        }
        let canonical = crate::runtime::resolve_cli_tool_alias(Some(raw))
            .map_or("unknown", crate::runtime::CliCanonicalTool::as_str);
        (canonical != raw).then_some(canonical)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mcp => "mcp",
            Self::Cli => "cli",
            Self::Hook => "hook",
        }
    }
}

/// Cache subsystem kind for hit/miss accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryCacheKind {
    FileIndex,
    Trigram,
    Skeleton,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires fn(&T) -> bool"
)]
pub(crate) fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires fn(&T) -> bool"
)]
fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires fn(&T) -> bool"
)]
pub(crate) fn is_false(v: &bool) -> bool {
    !*v
}

/// Explicit outcome from a host hook, independent of a direct tool's result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookOutcome {
    Success,
    Failed,
    Unknown,
}

/// One versioned NDJSON flight-recorder event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryEvent {
    pub v: u8,
    pub ts_ms: u64,
    pub surface: TelemetrySurface,
    pub tool: String,
    pub ws: String,
    pub total_us: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub verify_us: u64,
    #[serde(default = "default_batch_size")]
    pub batch_size: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub round_trips_saved: u32,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub input_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub raw_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub emitted_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub spilled_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub tokens_in: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub tokens_out: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub tokens_saved: u64,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub file_index_hits: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub file_index_misses: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub trigram_hits: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub trigram_misses: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub skeleton_hits: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub skeleton_misses: u32,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub concurrency_saved_us: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub wire_clamped: bool,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub drift_recovered: u32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub rollback_triggered: bool,
    /// Number of underlying check/verify commands that failed while the MCP tool itself succeeded.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub checks_failed: u32,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_summary: Option<String>,
    /// Events this process failed to record since its previous recorded event (full queue, unusable
    /// directory, failed append). Carried by the next event that lands, so readers can sum it.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub dropped: u64,
    /// Model identifier reported directly by a hook payload or explicit SEP-414 / `BAGGAGE` header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Canonical reasoning effort parsed from `model` (`low`, `medium`, `high`, `xhigh`, `max`, `implicit`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Non-reversible 16-hex-char SHA-256 session correlation key (never a raw conversation UUID).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    /// Non-reversible 16-hex-char SHA-256 root conversation key linking subagents to their parent tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_session_key: Option<String>,
    /// Validated 32-hex-char W3C trace ID from MCP SEP-414 `params._meta.traceparent` or `TRACEPARENT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// Observed canonical `agy-fast` tool name on `PostToolUse` hook attribution markers (`tool == "hook_attribution"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_tool: Option<String>,
    /// MCP or CLI transport for a hook observation. Absent on direct calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_surface: Option<TelemetrySurface>,
    /// Random identity of this MCP server instance. It is not a conversation identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Per-instance reply sequence, starting at one. Concurrent writes may land out of order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    /// A host-supplied request identifier hashed within its conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_key: Option<String>,
    /// Hook-only. A missing outcome on an older observation means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_outcome: Option<HookOutcome>,
    /// Assigned by the reader when merging stores. Never trust a producer to set it.
    #[serde(skip)]
    pub source_index: usize,
}

fn usable_result(ok: bool, rollback_triggered: bool, checks_failed: u32) -> bool {
    !rollback_triggered && (ok || checks_failed > 0)
}

pub(crate) fn valid_session_key(key: &str) -> bool {
    key.len() == 16 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

impl TelemetryEvent {
    pub(super) fn has_current_schema(&self) -> bool {
        let hex = |s: &str, len| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit());
        if self.v != TELEMETRY_SCHEMA_VERSION
            || !self.session_key.as_deref().is_none_or(valid_session_key)
            || !self
                .root_session_key
                .as_deref()
                .is_none_or(valid_session_key)
            || self
                .request_key
                .as_deref()
                .is_some_and(|key| !hex(key, 32) || self.session_key.is_none())
        {
            return false;
        }
        match (self.instance_id.as_deref(), self.sequence) {
            (None, None) => {}
            (Some(id), Some(1..)) if self.surface == TelemetrySurface::Mcp && hex(id, 32) => {}
            _ => return false,
        }
        if self.is_hook_attribution() {
            return self.surface == TelemetrySurface::Hook
                && self.observed_outcome.is_none_or(|outcome| match outcome {
                    HookOutcome::Success => self.ok,
                    HookOutcome::Failed => !self.ok,
                    // Preserve backward compatibility with v3 records (`unknown` + `ok: false`)
                    // while allowing current `unknown` observations to carry `ok: true`.
                    HookOutcome::Unknown => true,
                })
                && matches!(
                    self.observed_surface,
                    Some(TelemetrySurface::Mcp | TelemetrySurface::Cli)
                )
                && self
                    .observed_tool
                    .as_deref()
                    .is_some_and(|tool| !tool.trim().is_empty());
        }
        self.observed_tool.is_none()
            && self.observed_surface.is_none()
            && self.observed_outcome.is_none()
    }

    pub(super) fn sanitize_stored_record(&mut self, hook_only: bool) -> bool {
        if let Some(tool) = self.surface.tool_replacement(&self.tool) {
            tool.clone_into(&mut self.tool);
        }
        if !self.has_current_schema() || self.is_hook_attribution() != hook_only {
            return false;
        }
        if !usable_result(self.ok, self.rollback_triggered, self.checks_failed) {
            self.tokens_saved = 0;
            self.round_trips_saved = 0;
        }
        true
    }

    pub(crate) fn tool_name(&self) -> &str {
        self.surface
            .tool_replacement(&self.tool)
            .unwrap_or(&self.tool)
    }

    #[must_use]
    pub fn gap_marker(ws: String, dropped: u64) -> Self {
        Self {
            v: TELEMETRY_SCHEMA_VERSION,
            ts_ms: storage::now_epoch_ms(),
            surface: TelemetrySurface::Mcp,
            tool: GAP_MARKER_TOOL.to_owned(),
            ws,
            total_us: 0,
            verify_us: 0,
            batch_size: 1,
            round_trips_saved: 0,
            input_bytes: 0,
            raw_bytes: 0,
            emitted_bytes: 0,
            spilled_bytes: 0,
            tokens_in: 0,
            tokens_out: 0,
            tokens_saved: 0,
            file_index_hits: 0,
            file_index_misses: 0,
            trigram_hits: 0,
            trigram_misses: 0,
            skeleton_hits: 0,
            skeleton_misses: 0,
            concurrency_saved_us: 0,
            wire_clamped: false,
            drift_recovered: 0,
            rollback_triggered: false,
            checks_failed: 0,
            ok: true,
            error_code: None,
            error_summary: None,
            dropped,
            model: None,
            effort: None,
            session_key: None,
            root_session_key: None,
            trace_id: None,
            observed_tool: None,
            observed_surface: None,
            observed_outcome: None,
            source_index: 0,
            instance_id: None,
            sequence: None,
            request_key: None,
        }
    }

    /// Build a live `PostToolUse` model/effort attribution record for an observed `agy-fast` call.
    #[must_use]
    pub fn hook_attribution(
        cwd: &Path,
        observed_tool: &str,
        observed_surface: TelemetrySurface,
        attr: &EventAttribution,
    ) -> Self {
        let mut ev = Self {
            v: TELEMETRY_SCHEMA_VERSION,
            ts_ms: storage::now_epoch_ms(),
            surface: TelemetrySurface::Hook,
            tool: HOOK_ATTRIBUTION_TOOL.to_owned(),
            ws: hash_workspace(cwd),
            total_us: 0,
            verify_us: 0,
            batch_size: 1,
            round_trips_saved: 0,
            input_bytes: 0,
            raw_bytes: 0,
            emitted_bytes: 0,
            spilled_bytes: 0,
            tokens_in: 0,
            tokens_out: 0,
            tokens_saved: 0,
            file_index_hits: 0,
            file_index_misses: 0,
            trigram_hits: 0,
            trigram_misses: 0,
            skeleton_hits: 0,
            skeleton_misses: 0,
            concurrency_saved_us: 0,
            wire_clamped: false,
            drift_recovered: 0,
            rollback_triggered: false,
            checks_failed: 0,
            ok: true,
            error_code: None,
            error_summary: None,
            dropped: 0,
            model: None,
            effort: None,
            session_key: None,
            root_session_key: None,
            trace_id: None,
            observed_tool: Some(observed_tool.to_owned()),
            observed_surface: Some(observed_surface),
            observed_outcome: Some(HookOutcome::Unknown),
            source_index: 0,
            instance_id: None,
            sequence: None,
            request_key: None,
        };
        ev.apply_attribution(attr);
        ev
    }

    /// Attach directly observed structural attribution without fabricating missing values.
    pub fn apply_attribution(&mut self, attr: &EventAttribution) {
        if let Some(raw_model) = attr.model.as_deref()
            && let Some(clean) = sanitize_model_name(raw_model)
        {
            let parsed = parse_model_id(&clean);
            self.effort = Some(parsed.effort.as_str().to_owned());
            self.model = Some(clean);
        }
        if let Some(ref key) = attr.session_key {
            self.session_key = Some(key.clone());
        }
        if let Some(ref root) = attr.root_session_key {
            self.root_session_key = Some(root.clone());
        }
        self.request_key.clone_from(&attr.request_key);
        if let Some(ref trace) = attr.trace_id {
            self.trace_id = Some(trace.clone());
        }
    }

    #[must_use]
    pub fn is_gap_marker(&self) -> bool {
        self.tool == GAP_MARKER_TOOL
    }

    #[must_use]
    pub fn is_hook_attribution(&self) -> bool {
        self.tool == HOOK_ATTRIBUTION_TOOL
    }
}

pub(crate) const fn default_batch_size() -> u32 {
    1
}

/// Estimate token count from UTF-8 byte length (4 bytes/token heuristic matching evals).
#[must_use]
pub const fn estimate_tokens_from_bytes(bytes: u64) -> u64 {
    if bytes == 0 { 0 } else { bytes.div_ceil(4) }
}

/// Estimate serialized JSON byte length without heap allocation on the MCP hot path.
#[must_use]
pub fn estimate_json_map_bytes(map: &Map<String, Value>) -> u64 {
    fn value_bytes(val: &Value, depth: u8) -> u64 {
        if depth > 16 {
            return 8;
        }
        match val {
            Value::Null => 4,
            Value::Bool(b) => {
                if *b {
                    4
                } else {
                    5
                }
            }
            Value::Number(_) => 8,
            Value::String(s) => u64::try_from(s.len()).unwrap_or(u64::MAX).saturating_add(2),
            Value::Array(arr) => arr
                .iter()
                .map(|v| value_bytes(v, depth + 1).saturating_add(1))
                .sum::<u64>()
                .saturating_add(2),
            Value::Object(obj) => obj
                .iter()
                .map(|(k, v)| {
                    u64::try_from(k.len())
                        .unwrap_or(0)
                        .saturating_add(value_bytes(v, depth + 1))
                        .saturating_add(4)
                })
                .sum::<u64>()
                .saturating_add(2),
        }
    }
    map.iter()
        .map(|(k, v)| {
            u64::try_from(k.len())
                .unwrap_or(0)
                .saturating_add(value_bytes(v, 1))
                .saturating_add(4)
        })
        .sum::<u64>()
        .saturating_add(2)
}

/// Native array fallback for requests rejected before the tool decodes its arguments.
#[must_use]
pub fn extract_batch_size(tool: &str, args: &Map<String, Value>) -> u32 {
    let fields: &[&str] = match tool {
        "batch_search" => &["queries"],
        "quick_outline" => &["paths"],
        "apply_edits" => &["edits"],
        "run_checks" => &["commands"],
        "read_slices" => &["slices", "lineRanges", "symbols", "outlines"],
        _ => &[],
    };
    let count: usize = fields
        .iter()
        .filter_map(|&key| args.get(key)?.as_array())
        .map(Vec::len)
        .sum();
    u32::try_from(count.max(1)).unwrap_or(u32::MAX)
}

/// Build a finalized [`TelemetryEvent`] from call execution metadata and [`CallStats`].
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "single flat event constructor avoids an intermediate builder allocation on hot path"
)]
pub fn build_event(
    surface: TelemetrySurface,
    tool: &str,
    cwd: &Path,
    total_us: u64,
    batch_size: u32,
    input_bytes: u64,
    emitted_bytes: u64,
    output_text: &str,
    is_error: bool,
    stats: &CallStats,
) -> TelemetryEvent {
    let tool = surface.tool_replacement(tool).unwrap_or(tool);
    let batch_size = match stats.decoded_batch_size.load(Ordering::Relaxed) {
        0 => batch_size.max(1),
        size => size,
    };
    let answered = batch_size.saturating_sub(stats.unanswered.load(Ordering::Relaxed));
    let unanswered_batch = answered == 0
        && matches!(
            tool,
            "read_slices" | "quick_outline" | "batch_search" | "run_checks"
        );
    let is_error = is_error || unanswered_batch;
    let input_bytes =
        input_bytes.saturating_add(stats.external_input_bytes.load(Ordering::Relaxed));
    let raw_recorded = stats.raw_bytes.load(Ordering::Relaxed);
    let emitted_bytes = emitted_bytes.max(stats.emitted_bytes.load(Ordering::Relaxed));
    let spilled_bytes = stats.spilled_bytes.load(Ordering::Relaxed);
    // A spill can include diagnostic messages. Credit only the measured answer content.
    let answer_bytes = stats.answer_bytes.get().copied().unwrap_or(spilled_bytes);
    let raw_bytes = raw_recorded.max(emitted_bytes).max(answer_bytes);
    let verify_us = stats.verify_us.load(Ordering::Relaxed).min(total_us);
    let tokens_in = estimate_tokens_from_bytes(input_bytes);
    let tokens_out = estimate_tokens_from_bytes(emitted_bytes);
    let drift_recovered = stats.drift_recovered.load(Ordering::Relaxed);
    let rollback_triggered = stats.rollback_triggered.load(Ordering::Relaxed);
    let corrupted_args = stats.corrupted_args.load(Ordering::Relaxed);
    let wire_clamped = stats.wire_clamped.load(Ordering::Relaxed);
    // A failed command can answer a check. A batch with no process outcomes cannot.
    let checks_failed = stats.checks_failed.load(Ordering::Relaxed);
    let usable = answered > 0 && usable_result(!is_error, rollback_triggered, checks_failed);
    let round_trips_saved = if usable {
        answered.saturating_sub(1)
    } else {
        0
    };
    let tokens_saved = if usable {
        estimate_tokens_from_bytes(raw_bytes.saturating_sub(emitted_bytes))
    } else {
        0
    };
    let (error_code, error_summary) =
        if is_error && let Some((code, reason)) = stats.search_failure.get() {
            redact::diagnostic(code, &format!("ERROR: {reason}"))
        } else if is_error
            && tool == "apply_edits"
            && let Some(code) = stats.edit_failure.get()
        {
            redact::diagnostic(code, output_text)
        } else if is_error && checks_failed > 0 && !rollback_triggered {
            if let Some((code, summary)) = stats.check_failure.get() {
                redact::diagnostic(code, summary.as_deref().unwrap_or(output_text))
            } else {
                redact::diagnostic("non_zero_exit", output_text)
            }
        } else if unanswered_batch {
            redact::diagnostic("tool_error", output_text)
        } else {
            classify_error(
                tool,
                output_text,
                is_error,
                corrupted_args,
                rollback_triggered,
            )
        };

    TelemetryEvent {
        v: TELEMETRY_SCHEMA_VERSION,
        ts_ms: storage::now_epoch_ms(),
        surface,
        tool: tool.to_owned(),
        ws: hash_workspace(cwd),
        total_us,
        verify_us,
        batch_size,
        round_trips_saved,
        input_bytes,
        raw_bytes,
        emitted_bytes,
        spilled_bytes,
        tokens_in,
        tokens_out,
        tokens_saved,
        file_index_hits: stats.file_index_hits.load(Ordering::Relaxed),
        file_index_misses: stats.file_index_misses.load(Ordering::Relaxed),
        trigram_hits: stats.trigram_hits.load(Ordering::Relaxed),
        trigram_misses: stats.trigram_misses.load(Ordering::Relaxed),
        skeleton_hits: stats.skeleton_hits.load(Ordering::Relaxed),
        skeleton_misses: stats.skeleton_misses.load(Ordering::Relaxed),
        concurrency_saved_us: stats.concurrency_saved_us.load(Ordering::Relaxed),
        wire_clamped,
        drift_recovered,
        rollback_triggered,
        checks_failed,
        ok: !is_error,
        error_code,
        error_summary,
        dropped: 0,
        model: None,
        effort: None,
        session_key: None,
        root_session_key: None,
        trace_id: None,
        observed_tool: None,
        observed_surface: None,
        observed_outcome: None,
        source_index: 0,
        instance_id: None,
        sequence: None,
        request_key: None,
    }
}

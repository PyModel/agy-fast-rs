//! Serializable schema types for the unified dashboard snapshot and conservation ledger.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::phase2::benchmark::suggest::TuningRecommendation;
use crate::phase2::benchmark::{BenchmarkMetrics, SkippedTranscriptFile, UsageSplitMetrics};
use crate::phase2::telemetry::{SourceSummary, TelemetrySummary};
use crate::utils::telemetry::sanitize_diagnostic_summary;

/// Progress state emitted during progressive initial or incremental transcript scans.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanProgress {
    pub phase: String,
    pub scanned_files: usize,
    pub total_files: usize,
    pub files_cached: usize,
    pub files_parsed: usize,
    pub bytes_parsed: u64,
    pub done: bool,
}

/// Phase timings in milliseconds for transparency and cold/warm performance proofs.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StageTimings {
    pub telemetry_ms: f64,
    pub walk_ms: f64,
    pub parse_ms: f64,
    pub aggregate_ms: f64,
    pub total_ms: f64,
}

/// Readiness state of the transcript corpus relative to instant telemetry data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TranscriptStatus {
    Scanning,
    Ready,
}

/// Serialized window summary shown in dashboard chrome.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowSummary {
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub days: Option<u64>,
    pub label: String,
}

/// Active filter echo inside a snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveFiltersView {
    pub tool: Option<String>,
    pub telemetry_surface: Option<String>,
    pub host_surface: Option<String>,
    pub model: Option<String>,
    pub session_kind: Option<String>,
}

/// Unfiltered option values available within the active time window.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableFilters {
    pub models: Vec<String>,
    pub host_surfaces: Vec<String>,
    pub tools: Vec<String>,
    pub telemetry_surfaces: Vec<String>,
    pub session_kinds: Vec<String>,
}

/// Exact telemetry section matching `agy-fast telemetry summary --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySection {
    pub enabled: bool,
    pub telemetry_dir: String,
    #[serde(default)]
    pub telemetry_read_errors: usize,
    #[serde(default)]
    pub connections: crate::utils::telemetry::connections::ConnectionSummary,
    pub sources: Vec<SourceSummaryView>,
    pub summary: TelemetrySummary,
}

/// Serializable mirror of [`SourceSummary`] (derives `Deserialize` for reconciliation tests).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSummaryView {
    pub label: String,
    pub dir: String,
    pub calls: usize,
    pub errors: usize,
    #[serde(default)]
    pub read_errors: usize,
    #[serde(default)]
    pub unsupported_lines: usize,
    #[serde(default)]
    pub corrupt_lines: usize,
    pub storage_bytes: u64,
}

impl From<SourceSummary> for SourceSummaryView {
    fn from(s: SourceSummary) -> Self {
        Self {
            label: s.label,
            dir: sanitize_diagnostic_summary(&s.dir),
            calls: s.calls,
            errors: s.errors,
            read_errors: s.read_errors,
            unsupported_lines: s.unsupported_lines,
            corrupt_lines: s.corrupt_lines,
            storage_bytes: s.storage_bytes,
        }
    }
}

/// Exact additive token and execution totals for the filtered transcript corpus.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenTotals {
    pub sessions: u64,
    pub llm_turns: u64,
    pub tool_turns: u64,
    pub total_tool_calls: u64,
    pub total_logical_ops: u64,
    pub agy_fast_logical_ops: u64,
    pub agy_fast_calls: u64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_thinking_tokens: u64,
    pub context_tokens: u64,
    pub cache_hit_rate: f64,
    pub active_time_sec: f64,
    pub llm_time_sec: f64,
    pub stream_wait_sec: f64,
    pub tool_exec_time_sec: f64,
    pub effective_tps: f64,
    pub turns_per_10_logical_ops: f64,
    pub avg_agy_fast_packing: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelTokenStats {
    pub model: String,
    #[serde(default)]
    pub family: String,
    #[serde(default)]
    pub effort: String,
    pub sessions: u64,
    pub llm_turns: u64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_thinking_tokens: u64,
    pub cache_hit_rate: f64,
    pub agy_fast_calls: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agy_fast_by_tool: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffortTokenStats {
    pub effort: String,
    pub sessions: u64,
    pub llm_turns: u64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_thinking_tokens: u64,
    pub cache_hit_rate: f64,
    pub agy_fast_calls: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agy_fast_by_tool: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelTransitionRow {
    pub from_model: String,
    pub to_model: String,
    pub mid_turn_count: u64,
    pub manual_count: u64,
    pub cross_family: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorSummary {
    pub sessions: u64,
    pub cross_family_sessions: u64,
    pub mid_turn_switches: u64,
    pub cross_family_switches: u64,
    pub handoff_cache_misses: u64,
    pub manual_switch_cache_misses: u64,
    pub agy_fast_turns: u64,
    pub agy_fast_calls: u64,
    pub total_tokens: u64,
    pub top_transitions: Vec<ModelTransitionRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InheritancePatternRow {
    pub tool: String,
    pub requested_mode: String,
    pub parent_active_model: String,
    pub child_primary_model: String,
    pub child_start_model: Option<String>,
    pub count: u64,
    /// Unknown when the parent or child has no observed model.
    pub exact_match: Option<bool>,
    /// Only defined for inherited spawns with comparable startup effort.
    pub effort_downgraded: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentInheritanceSummary {
    pub total_spawns: u64,
    pub linked_spawns: u64,
    pub unlinked_spawns: u64,
    pub inherit_spawns: u64,
    pub tier_alias_spawns: u64,
    pub explicit_override_spawns: u64,
    pub orchestrator_parent_spawns: u64,
    pub executor_step_inherited_spawns: u64,
    pub effort_downgraded_spawns: u64,
    pub child_orchestrator_spawns: u64,
    pub patterns: Vec<InheritancePatternRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SurfaceTokenStats {
    pub surface: String,
    pub sessions: u64,
    pub llm_turns: u64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_thinking_tokens: u64,
    pub cache_hit_rate: f64,
    pub agy_fast_calls: u64,
    pub agy_fast_logical_ops: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionKindTokenStats {
    pub kind: String,
    pub sessions: u64,
    pub llm_turns: u64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_thinking_tokens: u64,
    pub cache_hit_rate: f64,
    pub agy_fast_calls: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLedgerRow {
    pub session_id: String,
    pub surface: String,
    pub kind: String,
    pub uses_agy_fast: bool,
    pub first_ts_ms: Option<i64>,
    pub last_ts_ms: Option<i64>,
    pub models: Vec<String>,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default)]
    pub is_orchestrator: bool,
    #[serde(default)]
    pub mid_turn_model_switches: u64,
    pub llm_turns: u64,
    pub total_logical_ops: u64,
    pub agy_fast_calls: u64,
    pub agy_fast_logical_ops: u64,
    pub avg_packing: f64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_thinking_tokens: u64,
    pub cache_hit_rate: f64,
    pub cache_misses: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptSection {
    pub totals: TokenTotals,
    pub metrics: BenchmarkMetrics,
    pub usage_split: UsageSplitMetrics,
    pub by_model: Vec<ModelTokenStats>,
    #[serde(default)]
    pub by_effort: Vec<EffortTokenStats>,
    pub by_surface: Vec<SurfaceTokenStats>,
    pub by_session_kind: Vec<SessionKindTokenStats>,
    #[serde(default)]
    pub orchestrator: OrchestratorSummary,
    #[serde(default)]
    pub subagent_inheritance: SubagentInheritanceSummary,
    pub sessions: Vec<SessionLedgerRow>,
    pub skipped_files: Vec<SkippedTranscriptFile>,
    pub skipped_files_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavingsByTool {
    pub tool: String,
    pub calls: u64,
    pub tokens_saved: u64,
    pub raw_bytes: u64,
    pub emitted_bytes: u64,
    pub spilled_bytes: u64,
    pub compression_ratio: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeasuredDirectSavings {
    pub provenance: String,
    pub formula: String,
    pub tokens_saved: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub raw_bytes: u64,
    pub emitted_bytes: u64,
    pub spilled_bytes: u64,
    pub compression_ratio: f64,
    pub round_trips_saved: u64,
    pub concurrency_saved_ms: f64,
    pub by_tool: Vec<SavingsByTool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeledTurnEliminationSavings {
    pub provenance: String,
    pub basis: String,
    pub confidence: String,
    pub formula: String,
    pub avoided_turns_estimate: u64,
    pub with_turns_per_10_ops: f64,
    pub without_turns_per_10_ops: f64,
    pub with_sessions: u64,
    pub without_sessions: u64,
    pub measured_avg_uncached_input_per_turn: u64,
    pub measured_avg_total_context_per_turn: u64,
    pub uncached_input_tokens_floor: u64,
    pub total_context_tokens_ceiling: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenSavingsLedger {
    pub measured_direct: MeasuredDirectSavings,
    pub modeled_turn_elimination: ModeledTurnEliminationSavings,
    pub accounting_note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeBucketStats {
    pub bucket: String,
    pub ts_ms: Option<i64>,
    pub granularity: String,
    pub llm_turns: u64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_thinking_tokens: u64,
    pub telemetry_calls: u64,
    pub telemetry_errors: u64,
    pub telemetry_tokens_saved: u64,
    pub telemetry_round_trips_saved: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_surface: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_tool_saved: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConservationCheck {
    pub ok: bool,
    pub drift_count: usize,
    pub checks: Vec<String>,
}

/// Build and platform metadata embedded in snapshots for diagnostics and issue reporting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DashboardRuntimeInfo {
    pub version: String,
    pub os: String,
    pub arch: String,
    pub repo: String,
}

impl DashboardRuntimeInfo {
    /// Canonical GitHub repository slug (`owner/repo`) without a scheme or URL.
    pub const REPO_SLUG: &'static str = "PyModel/agy-fast-rs";

    #[must_use]
    pub fn current() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            repo: Self::REPO_SLUG.to_owned(),
        }
    }
}

/// Complete serialized snapshot powering live SSE frames, HTTP JSON API, `--json`, and `--export`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DashboardSnapshot {
    pub generated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<DashboardRuntimeInfo>,
    pub window: WindowSummary,
    pub filters: ActiveFiltersView,
    pub available_filters: AvailableFilters,
    pub transcript_status: TranscriptStatus,
    pub scan_progress: ScanProgress,
    pub timings: StageTimings,
    pub telemetry: TelemetrySection,
    pub transcripts: TranscriptSection,
    pub savings: TokenSavingsLedger,
    pub time_series: Vec<TimeBucketStats>,
    pub recommendations: Vec<TuningRecommendation>,
    pub conservation: ConservationCheck,
}

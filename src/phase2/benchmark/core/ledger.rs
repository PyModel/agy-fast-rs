//! Single-pass per-session analysis monoid, token ledger records, and safe path/surface helpers.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, OnceLock, RwLock};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::analyze_helpers::{median_of, round2};
use super::types::{
    BenchmarkMetrics, CacheMissAttribution, SessionKind, UsageSplitBucket, UsageSplitByKind,
    UsageSplitMetrics, non_neg_f64_to_u64, u64_to_f64,
};
use crate::utils::telemetry::{model_matches_filter, parse_model_id, scrub_secrets};

pub const AGY_FAST_TOOL_ORDER: [&str; 5] = [
    "batch_search",
    "apply_edits",
    "read_slices",
    "quick_outline",
    "run_checks",
];

pub(super) fn agy_fast_tool_index(name: &str) -> Option<usize> {
    match name {
        "batch_search" => Some(0),
        "apply_edits" => Some(1),
        "read_slices" => Some(2),
        "quick_outline" => Some(3),
        "run_checks" => Some(4),
        _ => None,
    }
}

const MAX_INTERNED_MODELS: usize = 512;
const MAX_INTERNED_MODEL_BYTES: usize = 256;

/// Return a shared interned `Arc<str>` for a model label so hundreds of thousands of turns
/// share one allocation per distinct model ID. Falls back to an uninterned `Arc<str>` once
/// the bounded table is full or the string exceeds `MAX_INTERNED_MODEL_BYTES` so untrusted
/// inputs cannot grow static memory without bound.
#[must_use]
pub fn intern_model_str(raw: &str) -> Arc<str> {
    static MODELS: OnceLock<RwLock<HashSet<Arc<str>>>> = OnceLock::new();
    if raw.len() > MAX_INTERNED_MODEL_BYTES {
        return Arc::from(raw);
    }
    let table = MODELS.get_or_init(|| RwLock::new(HashSet::with_capacity(64)));
    {
        let guard = table
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.get(raw) {
            return Arc::clone(existing);
        }
    }
    let mut guard = table
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = guard.get(raw) {
        return Arc::clone(existing);
    }
    let arc: Arc<str> = Arc::from(raw);
    if guard.len() < MAX_INTERNED_MODELS {
        guard.insert(Arc::clone(&arc));
    }
    arc
}

mod interned_model_serde {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serializer};

    use super::intern_model_str;

    pub fn serialize<S: Serializer>(val: &Arc<str>, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(val)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Arc<str>, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(intern_model_str(&raw))
    }
}

/// Canonical per-turn token and efficiency record retained after dropping raw transcript steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnTokenRecord {
    pub ts_ms: Option<i64>,
    #[serde(with = "interned_model_serde")]
    pub model: Arc<str>,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub estimated_thinking_tokens: u64,
    pub context_tokens: u64,
    pub agy_fast_calls: u32,
    pub agy_fast_logical_ops: u32,
    pub total_logical_ops: u32,
    pub cache_miss: bool,
    /// Per-tool `agy-fast` call counts indexed by [`AGY_FAST_TOOL_ORDER`].
    #[serde(default)]
    pub agy_fast_tool_calls: [u32; 5],
    /// `true` when this turn switched model from the previous planner turn with no `USER_INPUT`.
    #[serde(default)]
    pub mid_turn_model_switch: bool,
}

/// One parent→child `invoke_subagent` or `swarm(add)` spawn edge extracted from a transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentSpawnRecord {
    pub tool: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_model: Option<String>,
    pub parent_active_model: String,
    pub child_session_id: String,
    /// Includes only handoffs observed by the time this call started.
    #[serde(default)]
    pub parent_had_handoff_at_spawn: bool,
    /// `true` when the parent entered `parent_active_model` via a mid-turn Orchestrator handoff
    /// away from its active baseline model and has not manually switched models since.
    #[serde(default)]
    pub from_mid_turn_handoff: bool,
    /// Maximum parent reasoning-effort rank observed up to and including the spawn turn
    /// within the current phase (strictly causal — excludes later turns in the session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_max_effort_rank_at_spawn: Option<u8>,
}

/// Directed model-to-model transition observed within a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelTransitionRecord {
    pub from_model: String,
    pub to_model: String,
    pub mid_turn_count: u64,
    pub manual_count: u64,
    pub cross_family: bool,
}

/// Additive per-session benchmark accumulator folded deterministically into [`BenchmarkMetrics`].
#[derive(Debug, Clone, PartialEq)]
pub struct SessionBenchAccum {
    pub has_planner: bool,
    pub kind: SessionKind,
    pub has_startup_snapshot: bool,
    pub session_fast_calls: u64,
    pub llm_turns: u64,
    pub tool_turns: u64,
    pub single_tool_turns: u64,
    pub total_tool_calls: u64,
    pub total_logical_ops: u64,
    pub agy_fast_logical_ops: u64,
    pub consecutive_single_chains_extra_turns: u64,
    pub active_time_sec: f64,
    pub llm_time_sec: f64,
    pub stream_wait_sec: f64,
    pub tool_exec_time_sec: f64,
    pub total_input_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub total_output_tokens: u64,
    pub total_estimated_thinking_tokens: u64,
    pub timed_output_tokens: f64,
    pub edit_file_calls: u64,
    pub redundant_same_turn_edit_file_calls: u64,
    pub run_command_calls: u64,
    pub readonly_search_run_command_calls: u64,
    pub agy_fast_tool_calls: [u64; 5],
    pub agy_eager_calls: u64,
    pub agy_lazy_calls: u64,
    pub agy_cli_calls: u64,
    pub run_checks_full_mode_calls: u64,
    pub run_checks_full_mode_build_test_calls: u64,
    pub run_checks_full_mode_readonly_calls: u64,
    pub run_checks_single_command_calls: u64,
    pub agy_spill_calls: u64,
    pub mcp_spill_calls: u64,
    pub agy_truncated_calls: u64,
    pub agy_max_results_capped_calls: u64,
    pub agy_error_calls: u64,
    pub agy_verify_failed_calls: u64,
    pub agy_unpaired_result_calls: u64,
    pub agy_corrupted_arg_calls: u64,
    pub agy_corrupted_arg_wasted_sec: f64,
    pub agy_corrupted_arg_wasted_out_tokens: u64,
    pub agy_corrupted_arg_last_ms: Option<i64>,
    pub multi_mcp_turns: u64,
    pub multi_same_mcp_turns: u64,
    pub multi_diff_mcp_turns: u64,
    pub multi_run_command_turns: u64,
    pub multi_file_read_turns: u64,
    pub media_loaded_count: u64,
    pub user_media_count: u64,
    pub tool_media_count: u64,
    pub multimodal_high_ctx_turns: u64,
    pub multimodal_high_ctx_user_only_turns: u64,
    pub multimodal_high_ctx_tool_turns: u64,
    pub context_sum: f64,
    pub context_count: u64,
    pub first_turn_context: Option<f64>,
    pub over150k_count: u64,
    pub over300k_count: u64,
    pub thinking_measured_turns: u64,
    pub empty_thinking_summary_turns: u64,
    pub empty_summary_with_hidden200_turns: u64,
    pub estimated_thinking_samples: Vec<f64>,
    pub solo_ui_progress_turns: u64,
    pub cache_hit_sum: f64,
    pub cache_hit_count: u64,
    pub turn_gaps_total: u64,
    pub turn_gaps_over60s: u64,
    pub long_sse60s_turns: u64,
    pub long_sse120s_turns: u64,
    pub network_error_count: u64,
    pub mid_turn_model_switches: u64,
    pub cross_family_mid_turn_switches: u64,
    pub cache_miss: CacheMissAttribution,
}

impl Default for SessionBenchAccum {
    fn default() -> Self {
        Self {
            has_planner: false,
            kind: SessionKind::Main,
            has_startup_snapshot: false,
            session_fast_calls: 0,
            llm_turns: 0,
            tool_turns: 0,
            single_tool_turns: 0,
            total_tool_calls: 0,
            total_logical_ops: 0,
            agy_fast_logical_ops: 0,
            consecutive_single_chains_extra_turns: 0,
            active_time_sec: 0.0,
            llm_time_sec: 0.0,
            stream_wait_sec: 0.0,
            tool_exec_time_sec: 0.0,
            total_input_tokens: 0,
            total_cache_read_tokens: 0,
            total_output_tokens: 0,
            total_estimated_thinking_tokens: 0,
            timed_output_tokens: 0.0,
            edit_file_calls: 0,
            redundant_same_turn_edit_file_calls: 0,
            run_command_calls: 0,
            readonly_search_run_command_calls: 0,
            agy_fast_tool_calls: [0; 5],
            agy_eager_calls: 0,
            agy_lazy_calls: 0,
            agy_cli_calls: 0,
            run_checks_full_mode_calls: 0,
            run_checks_full_mode_build_test_calls: 0,
            run_checks_full_mode_readonly_calls: 0,
            run_checks_single_command_calls: 0,
            agy_spill_calls: 0,
            mcp_spill_calls: 0,
            agy_truncated_calls: 0,
            agy_max_results_capped_calls: 0,
            agy_error_calls: 0,
            agy_verify_failed_calls: 0,
            agy_unpaired_result_calls: 0,
            agy_corrupted_arg_calls: 0,
            agy_corrupted_arg_wasted_sec: 0.0,
            agy_corrupted_arg_wasted_out_tokens: 0,
            agy_corrupted_arg_last_ms: None,
            multi_mcp_turns: 0,
            multi_same_mcp_turns: 0,
            multi_diff_mcp_turns: 0,
            multi_run_command_turns: 0,
            multi_file_read_turns: 0,
            media_loaded_count: 0,
            user_media_count: 0,
            tool_media_count: 0,
            multimodal_high_ctx_turns: 0,
            multimodal_high_ctx_user_only_turns: 0,
            multimodal_high_ctx_tool_turns: 0,
            context_sum: 0.0,
            context_count: 0,
            first_turn_context: None,
            over150k_count: 0,
            over300k_count: 0,
            thinking_measured_turns: 0,
            empty_thinking_summary_turns: 0,
            empty_summary_with_hidden200_turns: 0,
            estimated_thinking_samples: Vec::new(),
            solo_ui_progress_turns: 0,
            cache_hit_sum: 0.0,
            cache_hit_count: 0,
            turn_gaps_total: 0,
            turn_gaps_over60s: 0,
            long_sse60s_turns: 0,
            long_sse120s_turns: 0,
            network_error_count: 0,
            mid_turn_model_switches: 0,
            cross_family_mid_turn_switches: 0,
            cache_miss: CacheMissAttribution::default(),
        }
    }
}

/// Compact per-session analysis product keeping exact metrics and per-turn tokens without raw steps.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalyzedSession {
    pub session_id: String,
    pub surface: String,
    pub kind: SessionKind,
    pub uses_agy_fast: bool,
    /// Canonical model from the session's very first `PLANNER_RESPONSE` across the whole
    /// transcript (before time-window filtering), or `None` if unknown or unestablished.
    pub startup_model: Option<String>,
    pub first_ts_ms: Option<i64>,
    pub last_ts_ms: Option<i64>,
    pub bench: SessionBenchAccum,
    pub model_benches: Vec<(String, SessionBenchAccum)>,
    pub turns: Vec<TurnTokenRecord>,
    pub spawns: Vec<SubagentSpawnRecord>,
    pub model_transitions: Vec<ModelTransitionRecord>,
}

/// Classify an Antigravity host surface from a transcript path in a cross-platform way.
#[must_use]
pub fn classify_transcript_surface(path: &Path) -> String {
    let parts: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let lower: Vec<String> = parts.iter().map(|s| s.to_ascii_lowercase()).collect();

    for i in 0..lower.len() {
        if lower[i] == ".t3"
            && lower.get(i + 1).map(String::as_str) == Some("userdata")
            && lower.get(i + 2).map(String::as_str) == Some("providers")
            && lower.get(i + 3).map(String::as_str) == Some("antigravity")
            && let Some(profile) = parts.get(i + 4)
            && lower.get(i + 5).map(String::as_str) == Some("antigravity-acp")
        {
            let short_id: String = profile.chars().take(8).collect();
            return format!("T3 Code ACP ({short_id})");
        }
    }

    if lower.iter().any(|s| s == "antigravity-acp") {
        "ACP".to_owned()
    } else if lower.iter().any(|s| s == "antigravity-cli") {
        "CLI".to_owned()
    } else if lower.iter().any(|s| s == "antigravity-ide") {
        "IDE".to_owned()
    } else if lower.iter().any(|s| s == "antigravity") {
        "Desktop 2.0".to_owned()
    } else {
        "Custom".to_owned()
    }
}

/// Derive a safe, redacted session identifier without exposing user home paths or secrets.
#[must_use]
pub fn redact_session_id(path: &Path) -> String {
    let parts: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let raw_candidate = parts
        .iter()
        .position(|p| p.eq_ignore_ascii_case("brain"))
        .and_then(|idx| parts.get(idx + 1))
        .map(String::as_str)
        .or_else(|| {
            path.parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                .filter(|s| *s != ".system_generated" && *s != "logs")
        })
        .or_else(|| path.file_stem().and_then(|s| s.to_str()))
        .unwrap_or("session");

    let scrubbed = scrub_secrets(raw_candidate);
    let cleaned: String = scrubbed
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();

    if cleaned.is_empty() || scrubbed.contains("[REDACTED") {
        return short_path_id(path, "sess");
    }
    if cleaned.len() <= 36 {
        cleaned
    } else {
        let prefix: String = cleaned.chars().take(27).collect();
        let digest = short_hex_digest(path.to_string_lossy().as_bytes(), 8);
        format!("{prefix}-{digest}")
    }
}

fn short_hex_digest(bytes: &[u8], chars: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let full = hex::encode(hasher.finalize());
    full.get(..chars).unwrap_or(&full).to_owned()
}

fn short_path_id(path: &Path, prefix: &str) -> String {
    let digest = short_hex_digest(path.to_string_lossy().as_bytes(), 12);
    format!("{prefix}-{digest}")
}

/// Fold per-session accumulators in slice order into exact [`BenchmarkMetrics`].
#[must_use]
pub fn merge_session_bench(items: &[&SessionBenchAccum]) -> BenchmarkMetrics {
    let mut valid_sessions = 0u64;
    let mut main_sessions = 0u64;
    let mut subagent_sessions = 0u64;
    let mut sessions_with_agy_fast = 0u64;
    let mut sessions_with_snapshot = 0u64;
    let mut llm_turns = 0u64;
    let mut tool_turns = 0u64;
    let mut single_tool_turns = 0u64;
    let mut total_tool_calls = 0u64;
    let mut total_logical_ops = 0u64;
    let mut agy_fast_logical_ops = 0u64;
    let mut consecutive_single_chains_extra_turns = 0u64;
    let mut active_time_sec = 0.0f64;
    let mut llm_time_sec = 0.0f64;
    let mut stream_wait_sec = 0.0f64;
    let mut tool_exec_time_sec = 0.0f64;
    let mut total_input_tokens = 0u64;
    let mut total_cache_read_tokens = 0u64;
    let mut total_output_tokens = 0u64;
    let mut total_estimated_thinking_tokens = 0u64;
    let mut timed_output_tokens = 0.0f64;
    let mut edit_file_calls = 0u64;
    let mut redundant_same_turn_edit_file_calls = 0u64;
    let mut run_command_calls = 0u64;
    let mut readonly_search_run_command_calls = 0u64;
    let mut agy_fast_counts = [0u64; 5];
    let mut session_fast_calls_sum = 0u64;
    let mut agy_eager_calls = 0u64;
    let mut agy_lazy_calls = 0u64;
    let mut agy_cli_calls = 0u64;
    let mut run_checks_full_mode_calls = 0u64;
    let mut run_checks_full_mode_build_test_calls = 0u64;
    let mut run_checks_full_mode_readonly_calls = 0u64;
    let mut run_checks_single_command_calls = 0u64;
    let mut agy_spill_calls = 0u64;
    let mut mcp_spill_calls = 0u64;
    let mut agy_truncated_calls = 0u64;
    let mut agy_max_results_capped_calls = 0u64;
    let mut agy_error_calls = 0u64;
    let mut agy_verify_failed_calls = 0u64;
    let mut agy_unpaired_result_calls = 0u64;
    let mut agy_corrupted_arg_calls = 0u64;
    let mut agy_corrupted_arg_wasted_sec = 0.0f64;
    let mut agy_corrupted_arg_wasted_out_tokens = 0u64;
    let mut agy_corrupted_arg_last_ms: Option<i64> = None;
    let mut swarm_worker_sessions = 0u64;
    let mut swarm_worker_sessions_with_agy_fast = 0u64;
    let mut multi_mcp_turns = 0u64;
    let mut multi_same_mcp_turns = 0u64;
    let mut multi_diff_mcp_turns = 0u64;
    let mut multi_run_command_turns = 0u64;
    let mut multi_file_read_turns = 0u64;
    let mut media_loaded_count = 0u64;
    let mut user_media_count = 0u64;
    let mut tool_media_count = 0u64;
    let mut multimodal_high_ctx_turns = 0u64;
    let mut multimodal_high_ctx_user_only_turns = 0u64;
    let mut multimodal_high_ctx_tool_turns = 0u64;
    let mut context_sum = 0.0f64;
    let mut context_count = 0u64;
    let mut first_turn_context_samples: Vec<f64> = Vec::new();
    let mut over150k_count = 0u64;
    let mut over300k_count = 0u64;
    let mut thinking_measured_turns = 0u64;
    let mut empty_thinking_summary_turns = 0u64;
    let mut empty_summary_with_hidden200_turns = 0u64;
    let mut estimated_thinking_samples: Vec<f64> = Vec::new();
    let mut solo_ui_progress_turns = 0u64;
    let mut cache_hit_sum = 0.0f64;
    let mut cache_hit_count = 0u64;
    let mut turn_gaps_total = 0u64;
    let mut turn_gaps_over60s = 0u64;
    let mut long_sse60s_turns = 0u64;
    let mut long_sse120s_turns = 0u64;
    let mut network_error_count = 0u64;
    let mut cache_miss = CacheMissAttribution::default();

    for acc in items {
        llm_turns = llm_turns.saturating_add(acc.llm_turns);
        tool_turns = tool_turns.saturating_add(acc.tool_turns);
        single_tool_turns = single_tool_turns.saturating_add(acc.single_tool_turns);
        total_tool_calls = total_tool_calls.saturating_add(acc.total_tool_calls);
        total_logical_ops = total_logical_ops.saturating_add(acc.total_logical_ops);
        agy_fast_logical_ops = agy_fast_logical_ops.saturating_add(acc.agy_fast_logical_ops);
        consecutive_single_chains_extra_turns = consecutive_single_chains_extra_turns
            .saturating_add(acc.consecutive_single_chains_extra_turns);
        active_time_sec += acc.active_time_sec;
        llm_time_sec += acc.llm_time_sec;
        stream_wait_sec += acc.stream_wait_sec;
        tool_exec_time_sec += acc.tool_exec_time_sec;
        total_input_tokens = total_input_tokens.saturating_add(acc.total_input_tokens);
        total_cache_read_tokens =
            total_cache_read_tokens.saturating_add(acc.total_cache_read_tokens);
        total_output_tokens = total_output_tokens.saturating_add(acc.total_output_tokens);
        total_estimated_thinking_tokens =
            total_estimated_thinking_tokens.saturating_add(acc.total_estimated_thinking_tokens);
        timed_output_tokens += acc.timed_output_tokens;
        edit_file_calls = edit_file_calls.saturating_add(acc.edit_file_calls);
        redundant_same_turn_edit_file_calls = redundant_same_turn_edit_file_calls
            .saturating_add(acc.redundant_same_turn_edit_file_calls);
        run_command_calls = run_command_calls.saturating_add(acc.run_command_calls);
        readonly_search_run_command_calls =
            readonly_search_run_command_calls.saturating_add(acc.readonly_search_run_command_calls);
        for (dst, src) in agy_fast_counts.iter_mut().zip(acc.agy_fast_tool_calls) {
            *dst = dst.saturating_add(src);
        }
        session_fast_calls_sum = session_fast_calls_sum.saturating_add(acc.session_fast_calls);
        agy_eager_calls = agy_eager_calls.saturating_add(acc.agy_eager_calls);
        agy_lazy_calls = agy_lazy_calls.saturating_add(acc.agy_lazy_calls);
        agy_cli_calls = agy_cli_calls.saturating_add(acc.agy_cli_calls);
        run_checks_full_mode_calls =
            run_checks_full_mode_calls.saturating_add(acc.run_checks_full_mode_calls);
        run_checks_full_mode_build_test_calls = run_checks_full_mode_build_test_calls
            .saturating_add(acc.run_checks_full_mode_build_test_calls);
        run_checks_full_mode_readonly_calls = run_checks_full_mode_readonly_calls
            .saturating_add(acc.run_checks_full_mode_readonly_calls);
        run_checks_single_command_calls =
            run_checks_single_command_calls.saturating_add(acc.run_checks_single_command_calls);
        agy_spill_calls = agy_spill_calls.saturating_add(acc.agy_spill_calls);
        mcp_spill_calls = mcp_spill_calls.saturating_add(acc.mcp_spill_calls);
        agy_truncated_calls = agy_truncated_calls.saturating_add(acc.agy_truncated_calls);
        agy_max_results_capped_calls =
            agy_max_results_capped_calls.saturating_add(acc.agy_max_results_capped_calls);
        agy_error_calls = agy_error_calls.saturating_add(acc.agy_error_calls);
        agy_verify_failed_calls =
            agy_verify_failed_calls.saturating_add(acc.agy_verify_failed_calls);
        agy_unpaired_result_calls =
            agy_unpaired_result_calls.saturating_add(acc.agy_unpaired_result_calls);
        agy_corrupted_arg_calls =
            agy_corrupted_arg_calls.saturating_add(acc.agy_corrupted_arg_calls);
        agy_corrupted_arg_wasted_sec += acc.agy_corrupted_arg_wasted_sec;
        agy_corrupted_arg_wasted_out_tokens = agy_corrupted_arg_wasted_out_tokens
            .saturating_add(acc.agy_corrupted_arg_wasted_out_tokens);
        agy_corrupted_arg_last_ms = agy_corrupted_arg_last_ms.max(acc.agy_corrupted_arg_last_ms);
        multi_mcp_turns = multi_mcp_turns.saturating_add(acc.multi_mcp_turns);
        multi_same_mcp_turns = multi_same_mcp_turns.saturating_add(acc.multi_same_mcp_turns);
        multi_diff_mcp_turns = multi_diff_mcp_turns.saturating_add(acc.multi_diff_mcp_turns);
        multi_run_command_turns =
            multi_run_command_turns.saturating_add(acc.multi_run_command_turns);
        multi_file_read_turns = multi_file_read_turns.saturating_add(acc.multi_file_read_turns);
        multimodal_high_ctx_turns =
            multimodal_high_ctx_turns.saturating_add(acc.multimodal_high_ctx_turns);
        multimodal_high_ctx_user_only_turns = multimodal_high_ctx_user_only_turns
            .saturating_add(acc.multimodal_high_ctx_user_only_turns);
        multimodal_high_ctx_tool_turns =
            multimodal_high_ctx_tool_turns.saturating_add(acc.multimodal_high_ctx_tool_turns);
        context_sum += acc.context_sum;
        context_count = context_count.saturating_add(acc.context_count);
        if let Some(first_ctx) = acc.first_turn_context {
            first_turn_context_samples.push(first_ctx);
        }
        over150k_count = over150k_count.saturating_add(acc.over150k_count);
        over300k_count = over300k_count.saturating_add(acc.over300k_count);
        thinking_measured_turns =
            thinking_measured_turns.saturating_add(acc.thinking_measured_turns);
        empty_thinking_summary_turns =
            empty_thinking_summary_turns.saturating_add(acc.empty_thinking_summary_turns);
        empty_summary_with_hidden200_turns = empty_summary_with_hidden200_turns
            .saturating_add(acc.empty_summary_with_hidden200_turns);
        estimated_thinking_samples.extend_from_slice(&acc.estimated_thinking_samples);
        solo_ui_progress_turns = solo_ui_progress_turns.saturating_add(acc.solo_ui_progress_turns);
        cache_hit_sum += acc.cache_hit_sum;
        cache_hit_count = cache_hit_count.saturating_add(acc.cache_hit_count);
        turn_gaps_total = turn_gaps_total.saturating_add(acc.turn_gaps_total);
        turn_gaps_over60s = turn_gaps_over60s.saturating_add(acc.turn_gaps_over60s);
        long_sse60s_turns = long_sse60s_turns.saturating_add(acc.long_sse60s_turns);
        long_sse120s_turns = long_sse120s_turns.saturating_add(acc.long_sse120s_turns);
        network_error_count = network_error_count.saturating_add(acc.network_error_count);

        cache_miss.total = cache_miss.total.saturating_add(acc.cache_miss.total);
        cache_miss.plan_mode_switch = cache_miss
            .plan_mode_switch
            .saturating_add(acc.cache_miss.plan_mode_switch);
        cache_miss.model_switch = cache_miss
            .model_switch
            .saturating_add(acc.cache_miss.model_switch);
        cache_miss.orchestrator_handoff = cache_miss
            .orchestrator_handoff
            .saturating_add(acc.cache_miss.orchestrator_handoff);
        cache_miss.manual_model_switch = cache_miss
            .manual_model_switch
            .saturating_add(acc.cache_miss.manual_model_switch);
        cache_miss.error_retry = cache_miss
            .error_retry
            .saturating_add(acc.cache_miss.error_retry);
        cache_miss.active_slow_gap = cache_miss
            .active_slow_gap
            .saturating_add(acc.cache_miss.active_slow_gap);
        cache_miss.idle_or_wait_gap = cache_miss
            .idle_or_wait_gap
            .saturating_add(acc.cache_miss.idle_or_wait_gap);
        cache_miss.async_wakeup_fast = cache_miss
            .async_wakeup_fast
            .saturating_add(acc.cache_miss.async_wakeup_fast);
        cache_miss.fast_replica_or_prefix_miss = cache_miss
            .fast_replica_or_prefix_miss
            .saturating_add(acc.cache_miss.fast_replica_or_prefix_miss);
        cache_miss.compaction_resets = cache_miss
            .compaction_resets
            .saturating_add(acc.cache_miss.compaction_resets);
        cache_miss.context_dilution_turns = cache_miss
            .context_dilution_turns
            .saturating_add(acc.cache_miss.context_dilution_turns);
        cache_miss.sustained_collapse_runs = cache_miss
            .sustained_collapse_runs
            .saturating_add(acc.cache_miss.sustained_collapse_runs);
        cache_miss.sustained_collapse_turns = cache_miss
            .sustained_collapse_turns
            .saturating_add(acc.cache_miss.sustained_collapse_turns);
        cache_miss.max_consecutive_misses = cache_miss
            .max_consecutive_misses
            .max(acc.cache_miss.max_consecutive_misses);

        if acc.has_planner {
            valid_sessions += 1;
            media_loaded_count = media_loaded_count.saturating_add(acc.media_loaded_count);
            user_media_count = user_media_count.saturating_add(acc.user_media_count);
            tool_media_count = tool_media_count.saturating_add(acc.tool_media_count);
            if acc.session_fast_calls > 0 {
                sessions_with_agy_fast += 1;
            }
            if acc.has_startup_snapshot {
                sessions_with_snapshot += 1;
            }
            match acc.kind {
                SessionKind::Swarm => {
                    swarm_worker_sessions += 1;
                    if acc.session_fast_calls > 0 {
                        swarm_worker_sessions_with_agy_fast += 1;
                    }
                }
                SessionKind::Subagent => subagent_sessions += 1,
                SessionKind::Main => main_sessions += 1,
            }
        }
    }

    let mut agy_fast_tool_calls: IndexMap<String, u64> = IndexMap::new();
    let mut fast_total = 0u64;
    for (key, cnt) in AGY_FAST_TOOL_ORDER.iter().zip(agy_fast_counts) {
        agy_fast_tool_calls.insert((*key).to_owned(), cnt);
        fast_total = fast_total.saturating_add(cnt);
    }

    let first_turn_context_avg_tokens = if first_turn_context_samples.is_empty() {
        0
    } else {
        let sum: f64 = first_turn_context_samples.iter().sum();
        let len = u64_to_f64(u64::try_from(first_turn_context_samples.len()).unwrap_or(1));
        non_neg_f64_to_u64(sum / len)
    };
    let first_turn_context_median_tokens =
        non_neg_f64_to_u64(median_of(&first_turn_context_samples));
    let estimated_thinking_median_tokens =
        non_neg_f64_to_u64(median_of(&estimated_thinking_samples));
    let estimated_thinking_mean_tokens = if estimated_thinking_samples.is_empty() {
        0
    } else {
        let sum: f64 = estimated_thinking_samples.iter().sum();
        let len = u64_to_f64(u64::try_from(estimated_thinking_samples.len()).unwrap_or(1));
        non_neg_f64_to_u64(sum / len)
    };

    BenchmarkMetrics {
        sessions: valid_sessions,
        main_sessions,
        subagent_sessions,
        sessions_with_agy_fast,
        sessions_with_snapshot,
        llm_turns,
        tool_turns,
        total_tool_calls,
        total_logical_ops,
        agy_fast_logical_ops,
        avg_agy_fast_packing: {
            let fast_denom = fast_total.max(session_fast_calls_sum);
            if fast_denom > 0 {
                round2(u64_to_f64(agy_fast_logical_ops) / u64_to_f64(fast_denom))
            } else {
                0.0
            }
        },
        turns_per_10_logical_ops: if total_logical_ops > 0 {
            round2((u64_to_f64(llm_turns) / u64_to_f64(total_logical_ops)) * 10.0)
        } else {
            0.0
        },
        single_tool_turn_ratio: if tool_turns > 0 {
            u64_to_f64(single_tool_turns) / u64_to_f64(tool_turns)
        } else {
            0.0
        },
        consecutive_single_chains_extra_turns,
        active_time_sec: round2(active_time_sec),
        llm_time_sec: round2(llm_time_sec),
        stream_wait_sec: round2(stream_wait_sec),
        tool_exec_time_sec: round2(tool_exec_time_sec),
        total_input_tokens,
        total_cache_read_tokens,
        total_output_tokens,
        total_estimated_thinking_tokens,
        effective_tps: if active_time_sec > 0.0 {
            round2(timed_output_tokens / active_time_sec)
        } else {
            0.0
        },
        edit_file_calls,
        redundant_same_turn_edit_file_calls,
        run_command_calls,
        readonly_search_run_command_calls,
        agy_fast_tool_calls,
        agy_eager_calls,
        agy_lazy_calls,
        agy_cli_calls,
        run_checks_full_mode_calls,
        run_checks_full_mode_build_test_calls,
        run_checks_full_mode_readonly_calls,
        run_checks_single_command_calls,
        mcp_spill_calls,
        agy_spill_calls,
        agy_truncated_calls,
        agy_max_results_capped_calls,
        agy_error_calls,
        agy_verify_failed_calls,
        agy_unpaired_result_calls,
        agy_corrupted_arg_calls,
        agy_corrupted_arg_wasted_sec: round2(agy_corrupted_arg_wasted_sec),
        agy_corrupted_arg_wasted_out_tokens,
        agy_corrupted_arg_last_ms,
        swarm_worker_sessions,
        swarm_worker_sessions_with_agy_fast,
        multi_mcp_turns,
        multi_same_mcp_turns,
        multi_diff_mcp_turns,
        multi_run_command_turns,
        multi_file_read_turns,
        media_loaded_count,
        user_media_count,
        tool_media_count,
        multimodal_high_ctx_turns,
        multimodal_high_ctx_user_only_turns,
        multimodal_high_ctx_tool_turns,
        avg_context_tokens: if context_count > 0 {
            non_neg_f64_to_u64(context_sum / u64_to_f64(context_count))
        } else {
            0
        },
        first_turn_context_avg_tokens,
        first_turn_context_median_tokens,
        over150k_context_ratio: if context_count > 0 {
            u64_to_f64(over150k_count) / u64_to_f64(context_count)
        } else {
            0.0
        },
        over300k_context_ratio: if context_count > 0 {
            u64_to_f64(over300k_count) / u64_to_f64(context_count)
        } else {
            0.0
        },
        empty_thinking_summary_ratio: if thinking_measured_turns > 0 {
            u64_to_f64(empty_thinking_summary_turns) / u64_to_f64(thinking_measured_turns)
        } else {
            0.0
        },
        estimated_thinking_median_tokens,
        estimated_thinking_mean_tokens,
        empty_summary_with_hidden_thinking_ratio: if empty_thinking_summary_turns > 0 {
            u64_to_f64(empty_summary_with_hidden200_turns)
                / u64_to_f64(empty_thinking_summary_turns)
        } else {
            0.0
        },
        solo_ui_progress_turns,
        avg_cache_hit_rate: if cache_hit_count > 0 {
            cache_hit_sum / u64_to_f64(cache_hit_count)
        } else {
            0.0
        },
        over60s_gap_ratio: if turn_gaps_total > 0 {
            u64_to_f64(turn_gaps_over60s) / u64_to_f64(turn_gaps_total)
        } else {
            0.0
        },
        long_sse60s_turns,
        long_sse120s_turns,
        network_error_count,
        cache_miss_attribution: cache_miss,
    }
}

/// Build a per-session accumulator restricted strictly to turns matching `model`.
#[must_use]
#[inline(never)]
pub fn filter_session_bench_for_model(session: &AnalyzedSession, model: &str) -> SessionBenchAccum {
    let mut matching_turns = 0u64;
    let mut matching_tokens = 0u64;
    for t in &session.turns {
        if model_matches_filter(&t.model, model) {
            matching_turns = matching_turns.saturating_add(1);
            matching_tokens = matching_tokens
                .saturating_add(t.input_tokens)
                .saturating_add(t.cache_read_tokens)
                .saturating_add(t.output_tokens);
        }
    }
    if usize::try_from(matching_turns).ok() == Some(session.turns.len()) {
        return session.bench.clone();
    }
    let mut matching_benches = session
        .model_benches
        .iter()
        .filter(|(m, _)| model_matches_filter(m, model));
    if let (Some((_, bench)), None) = (matching_benches.next(), matching_benches.next())
        && bench.llm_turns == matching_turns
        && bench
            .total_input_tokens
            .saturating_add(bench.total_cache_read_tokens)
            .saturating_add(bench.total_output_tokens)
            == matching_tokens
    {
        return bench.clone();
    }
    let mut acc = SessionBenchAccum {
        kind: session.kind,
        ..SessionBenchAccum::default()
    };
    let mut prev_turn_model: Option<&str> = None;
    for t in &session.turns {
        let prev = prev_turn_model;
        prev_turn_model = Some(t.model.as_ref());
        if !model_matches_filter(&t.model, model) {
            continue;
        }
        acc.has_planner = true;
        acc.llm_turns = acc.llm_turns.saturating_add(1);
        acc.session_fast_calls = acc
            .session_fast_calls
            .saturating_add(u64::from(t.agy_fast_calls));
        for (dst, &src) in acc
            .agy_fast_tool_calls
            .iter_mut()
            .zip(&t.agy_fast_tool_calls)
        {
            *dst = dst.saturating_add(u64::from(src));
        }
        if t.mid_turn_model_switch {
            acc.mid_turn_model_switches = acc.mid_turn_model_switches.saturating_add(1);
            if prev.is_some_and(|pm| parse_model_id(pm).family != parse_model_id(&t.model).family) {
                acc.cross_family_mid_turn_switches =
                    acc.cross_family_mid_turn_switches.saturating_add(1);
            }
        }
        acc.total_logical_ops = acc
            .total_logical_ops
            .saturating_add(u64::from(t.total_logical_ops));
        acc.agy_fast_logical_ops = acc
            .agy_fast_logical_ops
            .saturating_add(u64::from(t.agy_fast_logical_ops));
        acc.total_input_tokens = acc.total_input_tokens.saturating_add(t.input_tokens);
        acc.total_cache_read_tokens = acc
            .total_cache_read_tokens
            .saturating_add(t.cache_read_tokens);
        acc.total_output_tokens = acc.total_output_tokens.saturating_add(t.output_tokens);
        acc.total_estimated_thinking_tokens = acc
            .total_estimated_thinking_tokens
            .saturating_add(t.estimated_thinking_tokens);
        let ctx_tok = u64_to_f64(t.context_tokens);
        if ctx_tok > 0.0 {
            if acc.first_turn_context.is_none() {
                acc.first_turn_context = Some(ctx_tok);
            }
            acc.context_sum += ctx_tok;
            acc.context_count = acc.context_count.saturating_add(1);
            if ctx_tok >= 150_000.0 {
                acc.over150k_count = acc.over150k_count.saturating_add(1);
            }
            if ctx_tok >= 300_000.0 {
                acc.over300k_count = acc.over300k_count.saturating_add(1);
            }
            if ctx_tok >= 10_000.0 {
                acc.cache_hit_sum += u64_to_f64(t.cache_read_tokens) / ctx_tok;
                acc.cache_hit_count = acc.cache_hit_count.saturating_add(1);
            }
        }
        if t.cache_miss {
            acc.cache_miss.total = acc.cache_miss.total.saturating_add(1);
        }
    }
    acc
}

/// Build overall and per-session-kind with/without `agy-fast` cohorts from pre-filtered benches.
#[must_use]
pub fn build_usage_split_from_benches(items: &[&SessionBenchAccum]) -> UsageSplitMetrics {
    let bucket_for = |kind: Option<SessionKind>| -> UsageSplitBucket {
        let select = |fast: Option<bool>| -> Vec<&SessionBenchAccum> {
            items
                .iter()
                .copied()
                .filter(|acc| {
                    kind.is_none_or(|want| acc.kind == want)
                        && fast.is_none_or(|want| (acc.session_fast_calls > 0) == want)
                })
                .collect()
        };
        let overall = merge_session_bench(&select(None));
        let with_agy_fast = merge_session_bench(&select(Some(true)));
        let without_agy_fast = merge_session_bench(&select(Some(false)));
        UsageSplitBucket {
            overall,
            with_agy_fast,
            without_agy_fast,
        }
    };

    let all = bucket_for(None);
    let main = bucket_for(Some(SessionKind::Main));
    let subagent = bucket_for(Some(SessionKind::Subagent));
    let swarm = bucket_for(Some(SessionKind::Swarm));

    UsageSplitMetrics {
        overall: all.overall,
        with_agy_fast: all.with_agy_fast,
        without_agy_fast: all.without_agy_fast,
        by_session_kind: Some(UsageSplitByKind {
            main,
            subagent,
            swarm,
        }),
    }
}

/// Build overall and per-session-kind with/without `agy-fast` cohorts directly from analyzed sessions.
#[must_use]
pub fn build_usage_split_from_analyzed(sessions: &[AnalyzedSession]) -> UsageSplitMetrics {
    let refs: Vec<&AnalyzedSession> = sessions.iter().collect();
    build_usage_split_from_refs(&refs)
}

/// Zero-clone variant of [`build_usage_split_from_analyzed`] operating on borrowed session slices.
#[must_use]
pub fn build_usage_split_from_refs(sessions: &[&AnalyzedSession]) -> UsageSplitMetrics {
    let items: Vec<&SessionBenchAccum> = sessions.iter().map(|s| &s.bench).collect();
    build_usage_split_from_benches(&items)
}

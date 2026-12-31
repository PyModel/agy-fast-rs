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
use crate::utils::telemetry::attribution::model_matches_canonical;
use crate::utils::telemetry::{canonical_model_label, parse_model_id, scrub_secrets};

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

#[derive(Default)]
struct BenchFold {
    acc: SessionBenchAccum,
    valid_sessions: u64,
    main_sessions: u64,
    subagent_sessions: u64,
    sessions_with_agy_fast: u64,
    sessions_with_snapshot: u64,
    swarm_worker_sessions: u64,
    swarm_worker_sessions_with_agy_fast: u64,
    first_turn_context_samples: Vec<f64>,
    first_turn_context_sum: f64,
    estimated_thinking_sum: f64,
}

macro_rules! sat_add_fields {
    ($dst:expr, $src:expr; $($field:ident),+ $(,)?) => {
        $( $dst.$field = $dst.$field.saturating_add($src.$field); )+
    };
}

impl BenchFold {
    fn add_common(&mut self, other: &SessionBenchAccum) {
        let a = &mut self.acc;
        sat_add_fields! {
            a, other;
            llm_turns, tool_turns, single_tool_turns, total_tool_calls, total_logical_ops,
            agy_fast_logical_ops, consecutive_single_chains_extra_turns, total_input_tokens,
            total_cache_read_tokens, total_output_tokens, total_estimated_thinking_tokens,
            edit_file_calls, redundant_same_turn_edit_file_calls, run_command_calls,
            readonly_search_run_command_calls, session_fast_calls, agy_eager_calls,
            agy_lazy_calls, agy_cli_calls, run_checks_full_mode_calls,
            run_checks_full_mode_build_test_calls, run_checks_full_mode_readonly_calls,
            run_checks_single_command_calls, agy_spill_calls, mcp_spill_calls,
            agy_truncated_calls, agy_max_results_capped_calls, agy_error_calls,
            agy_verify_failed_calls, agy_unpaired_result_calls, agy_corrupted_arg_calls,
            agy_corrupted_arg_wasted_out_tokens, multi_mcp_turns, multi_same_mcp_turns,
            multi_diff_mcp_turns, multi_run_command_turns, multi_file_read_turns,
            multimodal_high_ctx_turns, multimodal_high_ctx_user_only_turns,
            multimodal_high_ctx_tool_turns, context_count, over150k_count, over300k_count,
            thinking_measured_turns, empty_thinking_summary_turns,
            empty_summary_with_hidden200_turns, solo_ui_progress_turns, cache_hit_count,
            turn_gaps_total, turn_gaps_over60s, long_sse60s_turns, long_sse120s_turns,
            network_error_count,
        }
        a.active_time_sec += other.active_time_sec;
        a.llm_time_sec += other.llm_time_sec;
        a.stream_wait_sec += other.stream_wait_sec;
        a.tool_exec_time_sec += other.tool_exec_time_sec;
        a.timed_output_tokens += other.timed_output_tokens;
        a.agy_corrupted_arg_wasted_sec += other.agy_corrupted_arg_wasted_sec;
        a.context_sum += other.context_sum;
        a.cache_hit_sum += other.cache_hit_sum;
        a.agy_corrupted_arg_last_ms = a
            .agy_corrupted_arg_last_ms
            .max(other.agy_corrupted_arg_last_ms);
        for (dst, src) in a
            .agy_fast_tool_calls
            .iter_mut()
            .zip(other.agy_fast_tool_calls)
        {
            *dst = dst.saturating_add(src);
        }
        sat_add_fields! {
            a.cache_miss, other.cache_miss;
            total, plan_mode_switch, model_switch, orchestrator_handoff, manual_model_switch,
            error_retry, active_slow_gap, idle_or_wait_gap, async_wakeup_fast,
            fast_replica_or_prefix_miss, compaction_resets, context_dilution_turns,
            sustained_collapse_runs, sustained_collapse_turns,
        }
        a.cache_miss.max_consecutive_misses = a
            .cache_miss
            .max_consecutive_misses
            .max(other.cache_miss.max_consecutive_misses);
    }

    fn add_session(&mut self, acc: &SessionBenchAccum) {
        self.add_session_totals(acc);
        if let Some(first_ctx) = acc.first_turn_context {
            self.first_turn_context_samples.push(first_ctx);
        }
        self.acc
            .estimated_thinking_samples
            .extend_from_slice(&acc.estimated_thinking_samples);
    }

    /// Adds every total of `acc` and none of its samples.
    fn add_session_totals(&mut self, acc: &SessionBenchAccum) {
        self.add_common(acc);
        if let Some(first_ctx) = acc.first_turn_context {
            self.first_turn_context_sum += first_ctx;
        }
        for &v in &acc.estimated_thinking_samples {
            self.estimated_thinking_sum += v;
        }
        if acc.has_planner {
            self.valid_sessions += 1;
            sat_add_fields! {
                self.acc, acc;
                media_loaded_count, user_media_count, tool_media_count
            }
            if acc.session_fast_calls > 0 {
                self.sessions_with_agy_fast += 1;
            }
            if acc.has_startup_snapshot {
                self.sessions_with_snapshot += 1;
            }
            match acc.kind {
                SessionKind::Swarm => {
                    self.swarm_worker_sessions += 1;
                    if acc.session_fast_calls > 0 {
                        self.swarm_worker_sessions_with_agy_fast += 1;
                    }
                }
                SessionKind::Subagent => self.subagent_sessions += 1,
                SessionKind::Main => self.main_sessions += 1,
            }
        }
    }

    fn sort_samples(&mut self) {
        self.first_turn_context_samples
            .sort_unstable_by(f64::total_cmp);
        self.acc
            .estimated_thinking_samples
            .sort_unstable_by(f64::total_cmp);
    }

    fn to_metrics(
        &self,
        first_ctx_len: usize,
        first_ctx_median: f64,
        thinking_len: usize,
        thinking_median: f64,
    ) -> BenchmarkMetrics {
        let a = &self.acc;
        let mut agy_fast_tool_calls: IndexMap<String, u64> = IndexMap::new();
        let mut fast_total = 0u64;
        for (key, cnt) in AGY_FAST_TOOL_ORDER.iter().zip(a.agy_fast_tool_calls) {
            agy_fast_tool_calls.insert((*key).to_owned(), cnt);
            fast_total = fast_total.saturating_add(cnt);
        }
        let avg_u64 = |sum: f64, count: usize| {
            if count == 0 {
                0
            } else {
                non_neg_f64_to_u64(sum / u64_to_f64(u64::try_from(count).unwrap_or(1)))
            }
        };
        let ratio = |num: u64, den: u64| {
            if den > 0 {
                u64_to_f64(num) / u64_to_f64(den)
            } else {
                0.0
            }
        };
        let first_turn_context_avg_tokens = avg_u64(self.first_turn_context_sum, first_ctx_len);
        let estimated_thinking_mean_tokens = avg_u64(self.estimated_thinking_sum, thinking_len);
        let fast_denom = fast_total.max(a.session_fast_calls);
        BenchmarkMetrics {
            sessions: self.valid_sessions,
            main_sessions: self.main_sessions,
            subagent_sessions: self.subagent_sessions,
            sessions_with_agy_fast: self.sessions_with_agy_fast,
            sessions_with_snapshot: self.sessions_with_snapshot,
            llm_turns: a.llm_turns,
            tool_turns: a.tool_turns,
            total_tool_calls: a.total_tool_calls,
            total_logical_ops: a.total_logical_ops,
            agy_fast_logical_ops: a.agy_fast_logical_ops,
            avg_agy_fast_packing: round2(ratio(a.agy_fast_logical_ops, fast_denom)),
            turns_per_10_logical_ops: round2(ratio(a.llm_turns, a.total_logical_ops) * 10.0),
            single_tool_turn_ratio: ratio(a.single_tool_turns, a.tool_turns),
            consecutive_single_chains_extra_turns: a.consecutive_single_chains_extra_turns,
            active_time_sec: round2(a.active_time_sec),
            llm_time_sec: round2(a.llm_time_sec),
            stream_wait_sec: round2(a.stream_wait_sec),
            tool_exec_time_sec: round2(a.tool_exec_time_sec),
            total_input_tokens: a.total_input_tokens,
            total_cache_read_tokens: a.total_cache_read_tokens,
            total_output_tokens: a.total_output_tokens,
            total_estimated_thinking_tokens: a.total_estimated_thinking_tokens,
            effective_tps: if a.active_time_sec > 0.0 {
                round2(a.timed_output_tokens / a.active_time_sec)
            } else {
                0.0
            },
            edit_file_calls: a.edit_file_calls,
            redundant_same_turn_edit_file_calls: a.redundant_same_turn_edit_file_calls,
            run_command_calls: a.run_command_calls,
            readonly_search_run_command_calls: a.readonly_search_run_command_calls,
            agy_fast_tool_calls,
            agy_eager_calls: a.agy_eager_calls,
            agy_lazy_calls: a.agy_lazy_calls,
            agy_cli_calls: a.agy_cli_calls,
            run_checks_full_mode_calls: a.run_checks_full_mode_calls,
            run_checks_full_mode_build_test_calls: a.run_checks_full_mode_build_test_calls,
            run_checks_full_mode_readonly_calls: a.run_checks_full_mode_readonly_calls,
            run_checks_single_command_calls: a.run_checks_single_command_calls,
            mcp_spill_calls: a.mcp_spill_calls,
            agy_spill_calls: a.agy_spill_calls,
            agy_truncated_calls: a.agy_truncated_calls,
            agy_max_results_capped_calls: a.agy_max_results_capped_calls,
            agy_error_calls: a.agy_error_calls,
            agy_verify_failed_calls: a.agy_verify_failed_calls,
            agy_unpaired_result_calls: a.agy_unpaired_result_calls,
            agy_corrupted_arg_calls: a.agy_corrupted_arg_calls,
            agy_corrupted_arg_wasted_sec: round2(a.agy_corrupted_arg_wasted_sec),
            agy_corrupted_arg_wasted_out_tokens: a.agy_corrupted_arg_wasted_out_tokens,
            agy_corrupted_arg_last_ms: a.agy_corrupted_arg_last_ms,
            swarm_worker_sessions: self.swarm_worker_sessions,
            swarm_worker_sessions_with_agy_fast: self.swarm_worker_sessions_with_agy_fast,
            multi_mcp_turns: a.multi_mcp_turns,
            multi_same_mcp_turns: a.multi_same_mcp_turns,
            multi_diff_mcp_turns: a.multi_diff_mcp_turns,
            multi_run_command_turns: a.multi_run_command_turns,
            multi_file_read_turns: a.multi_file_read_turns,
            media_loaded_count: a.media_loaded_count,
            user_media_count: a.user_media_count,
            tool_media_count: a.tool_media_count,
            multimodal_high_ctx_turns: a.multimodal_high_ctx_turns,
            multimodal_high_ctx_user_only_turns: a.multimodal_high_ctx_user_only_turns,
            multimodal_high_ctx_tool_turns: a.multimodal_high_ctx_tool_turns,
            avg_context_tokens: if a.context_count > 0 {
                non_neg_f64_to_u64(a.context_sum / u64_to_f64(a.context_count))
            } else {
                0
            },
            first_turn_context_avg_tokens,
            first_turn_context_median_tokens: non_neg_f64_to_u64(first_ctx_median),
            over150k_context_ratio: ratio(a.over150k_count, a.context_count),
            over300k_context_ratio: ratio(a.over300k_count, a.context_count),
            empty_thinking_summary_ratio: ratio(
                a.empty_thinking_summary_turns,
                a.thinking_measured_turns,
            ),
            estimated_thinking_median_tokens: non_neg_f64_to_u64(thinking_median),
            estimated_thinking_mean_tokens,
            empty_summary_with_hidden_thinking_ratio: ratio(
                a.empty_summary_with_hidden200_turns,
                a.empty_thinking_summary_turns,
            ),
            solo_ui_progress_turns: a.solo_ui_progress_turns,
            avg_cache_hit_rate: if a.cache_hit_count > 0 {
                a.cache_hit_sum / u64_to_f64(a.cache_hit_count)
            } else {
                0.0
            },
            over60s_gap_ratio: ratio(a.turn_gaps_over60s, a.turn_gaps_total),
            long_sse60s_turns: a.long_sse60s_turns,
            long_sse120s_turns: a.long_sse120s_turns,
            network_error_count: a.network_error_count,
            cache_miss_attribution: a.cache_miss.clone(),
        }
    }
}

fn nth_in_sorted_slices(slices: &[&[f64]], mut target: usize) -> f64 {
    let mut ranges: Vec<(usize, usize)> = slices.iter().map(|slice| (0, slice.len())).collect();
    let mut less_offsets = vec![0usize; slices.len()];
    let mut upper_offsets = vec![0usize; slices.len()];
    loop {
        let mut best_idx = 0usize;
        let mut best_len = 0usize;
        for (i, &(start, end)) in ranges.iter().enumerate() {
            let len = end.saturating_sub(start);
            if len > best_len {
                best_len = len;
                best_idx = i;
            }
        }
        if best_len == 0 {
            return 0.0;
        }
        let (b_start, b_end) = ranges[best_idx];
        let pivot = slices[best_idx][b_start + (b_end - b_start) / 2];
        let mut less_count = 0usize;
        let mut upper_count = 0usize;
        for (i, &(start, end)) in ranges.iter().enumerate() {
            // An empty range has no offsets of its own, so it must not keep those of an earlier pass.
            let sub = &slices[i][start..end.max(start)];
            let a = sub.partition_point(|x| x.total_cmp(&pivot).is_lt());
            let b = a + sub[a..].partition_point(|x| x.total_cmp(&pivot).is_le());
            less_offsets[i] = a;
            upper_offsets[i] = b;
            less_count += a;
            upper_count += b;
        }
        if target < less_count {
            for (range, &off) in ranges.iter_mut().zip(&less_offsets) {
                range.1 = range.0 + off;
            }
        } else if target < upper_count {
            return pivot;
        } else {
            for (range, &off) in ranges.iter_mut().zip(&upper_offsets) {
                range.0 += off;
            }
            target -= upper_count;
        }
    }
}

fn median_of_sorted_slices(slices: &[&[f64]]) -> f64 {
    let total: usize = slices.iter().map(|s| s.len()).sum();
    if total == 0 {
        return 0.0;
    }
    let mid = total / 2;
    if let [only] = slices {
        return if total % 2 == 1 {
            only[mid]
        } else {
            f64::midpoint(only[mid - 1], only[mid])
        };
    }
    if total % 2 == 1 {
        nth_in_sorted_slices(slices, mid)
    } else {
        f64::midpoint(
            nth_in_sorted_slices(slices, mid - 1),
            nth_in_sorted_slices(slices, mid),
        )
    }
}

/// Medians come from the sorted samples of `parts`, and every total from `totals`.
fn finish_sorted_folds(parts: &[&BenchFold], totals: &BenchFold) -> BenchmarkMetrics {
    let first_slices: Vec<&[f64]> = parts
        .iter()
        .map(|p| p.first_turn_context_samples.as_slice())
        .collect();
    let think_slices: Vec<&[f64]> = parts
        .iter()
        .map(|p| p.acc.estimated_thinking_samples.as_slice())
        .collect();
    let first_len: usize = first_slices.iter().map(|s| s.len()).sum();
    let think_len: usize = think_slices.iter().map(|s| s.len()).sum();
    let first_med = median_of_sorted_slices(&first_slices);
    let think_med = median_of_sorted_slices(&think_slices);
    totals.to_metrics(first_len, first_med, think_len, think_med)
}

/// Fold per-session accumulators in slice order into exact [`BenchmarkMetrics`].
#[must_use]
pub fn merge_session_bench(items: &[&SessionBenchAccum]) -> BenchmarkMetrics {
    let mut fold = BenchFold::default();
    for acc in items {
        fold.add_session(acc);
    }
    let first_med = median_of(&fold.first_turn_context_samples);
    let think_med = median_of(&fold.acc.estimated_thinking_samples);
    fold.to_metrics(
        fold.first_turn_context_samples.len(),
        first_med,
        fold.acc.estimated_thinking_samples.len(),
        think_med,
    )
}

/// Build a per-session accumulator restricted strictly to turns matching `model`.
#[must_use]
#[inline(never)]
pub fn filter_session_bench_for_model(session: &AnalyzedSession, model: &str) -> SessionBenchAccum {
    let canonical_model = canonical_model_label(model);
    let mut matching_turns = 0u64;
    let mut matching_tokens = 0u64;
    for t in &session.turns {
        if model_matches_canonical(&t.model, &canonical_model) {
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
        .filter(|(m, _)| model_matches_canonical(m, &canonical_model));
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
        if !model_matches_canonical(&t.model, &canonical_model) {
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
///
/// Folds `items` once into 6 disjoint `(SessionKind, uses_agy_fast)` buckets, sorts each bucket's
/// sample vectors once, and derives every combined cohort without extra allocations or re-sorts.
#[must_use]
pub fn build_usage_split_from_benches(items: &[&SessionBenchAccum]) -> UsageSplitMetrics {
    let mut buckets: [BenchFold; 6] = std::array::from_fn(|_| BenchFold::default());
    // Float addition is not associative, so a cohort that spans several buckets adds its totals
    // per session in input order, as `merge_session_bench` does, and not per bucket subtotal.
    let mut all = BenchFold::default();
    let mut by_fast: [BenchFold; 2] = std::array::from_fn(|_| BenchFold::default());
    let mut by_kind: [BenchFold; 3] = std::array::from_fn(|_| BenchFold::default());
    for &acc in items {
        let kind_idx = match acc.kind {
            SessionKind::Main => 0,
            SessionKind::Subagent => 1,
            SessionKind::Swarm => 2,
        };
        let fast_idx = usize::from(acc.session_fast_calls > 0);
        buckets[kind_idx * 2 + fast_idx].add_session(acc);
        all.add_session_totals(acc);
        by_fast[fast_idx].add_session_totals(acc);
        by_kind[kind_idx].add_session_totals(acc);
    }
    for bucket in &mut buckets {
        bucket.sort_samples();
    }
    let [m_no, m_yes, s_no, s_yes, w_no, w_yes] = &buckets;
    let [without_fast, with_fast] = &by_fast;
    let [main, subagent, swarm] = &by_kind;

    let make_kind = |no: &BenchFold, yes: &BenchFold, kind: &BenchFold| UsageSplitBucket {
        overall: finish_sorted_folds(&[no, yes], kind),
        with_agy_fast: finish_sorted_folds(&[yes], yes),
        without_agy_fast: finish_sorted_folds(&[no], no),
    };

    UsageSplitMetrics {
        overall: finish_sorted_folds(&[m_no, m_yes, s_no, s_yes, w_no, w_yes], &all),
        with_agy_fast: finish_sorted_folds(&[m_yes, s_yes, w_yes], with_fast),
        without_agy_fast: finish_sorted_folds(&[m_no, s_no, w_no], without_fast),
        by_session_kind: Some(UsageSplitByKind {
            main: make_kind(m_no, m_yes, main),
            subagent: make_kind(s_no, s_yes, subagent),
            swarm: make_kind(w_no, w_yes, swarm),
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

#[cfg(test)]
mod tests {
    use super::nth_in_sorted_slices;

    #[test]
    fn nth_in_sorted_slices_matches_a_full_sort_for_any_number_of_slices() {
        for count in 1..=12usize {
            // Uneven lengths, one empty slice, and values that repeat within and across slices.
            let slices: Vec<Vec<f64>> = (0..count)
                .map(|i| {
                    let mut slice: Vec<f64> = (0..(i * 5) % 13)
                        .map(|j| f64::from(u8::try_from((i * 7 + j * 11) % 17).unwrap_or(0)))
                        .collect();
                    slice.sort_by(f64::total_cmp);
                    slice
                })
                .collect();
            let refs: Vec<&[f64]> = slices.iter().map(Vec::as_slice).collect();
            let mut all = slices.concat();
            all.sort_by(f64::total_cmp);
            let got: Vec<f64> = (0..all.len())
                .map(|n| nth_in_sorted_slices(&refs, n))
                .collect();
            assert_eq!(got, all, "{count} slices");
        }
    }
}

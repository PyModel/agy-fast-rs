use std::collections::BTreeMap;

use serde_json::Value;

use crate::utils::mcp_identity;
use crate::utils::telemetry::{canonical_model_label, parse_model_id};

use super::analyze_helpers::{
    PendingSpawn, SpawnPairingContext, evaluate_turn_results_and_timing, extract_pending_spawn,
};
use super::cli_ops::{
    RunChecksFullModeKind, count_cli_logical_ops, count_mcp_logical_ops, get_canonical_tool_name,
    has_corrupted_agy_fast_args, inspect_cli_run_checks, inspect_mcp_run_checks,
};
use super::cli_parse::extract_agy_fast_cli_invocation;
use super::ledger::{
    AnalyzedSession, ModelTransitionRecord, SessionBenchAccum, SubagentSpawnRecord,
    TurnTokenRecord, agy_fast_tool_index, intern_model_str, merge_session_bench,
};
use super::shell::is_readonly_search_shell;
use super::types::{
    BLOCKING_TOOLS, BenchmarkMetrics, CacheMissAttribution, LoadedSession, PLAN_MODE_NOTICE_RE,
    PLAN_MODE_TOOLS, SessionIdentity, SessionKind, TranscriptStep, TranscriptToolCall,
    UI_PROGRESS_TOOLS, get_command_string, get_target_path, has_network_disconnect_error,
    non_neg_f64_to_u64, parse_time_ms, re_is_match, u64_to_f64, value_as_non_empty_str,
    value_to_non_neg_f64,
};

const MIN_READ_PATHS: usize = 3;

// A failed planner response can be followed by a host notification echoing its error.
// Require consecutive source indices because time filters can hide intervening steps.
fn is_planner_error_echo(previous: &TranscriptStep, message: &TranscriptStep) -> bool {
    let index = |step: &TranscriptStep| step.step_index.as_ref()?.as_u64();
    let Some(next) = index(previous).and_then(|n| n.checked_add(1)) else {
        return false;
    };
    if index(message) != Some(next)
        || previous.step_type.as_deref() != Some("PLANNER_RESPONSE")
        || previous.status.as_deref() != Some("ERROR")
    {
        return false;
    }
    let Some((attempt, detail)) = message
        .error
        .as_ref()
        .and_then(Value::as_str)
        .and_then(|s| s.strip_prefix("API error (attempt "))
        .and_then(|s| s.split_once("): "))
    else {
        return false;
    };
    attempt.parse::<std::num::NonZeroU32>().is_ok()
        && previous.error.as_ref().and_then(Value::as_str) == Some(detail)
        && has_network_disconnect_error(previous.error.as_ref(), previous.content.as_ref())
}

/// Analyze one loaded session into its additive benchmark monoid plus per-turn token records.
#[must_use]
pub fn analyze_single_session(
    session: &LoadedSession,
    surface: &str,
    session_id: &str,
) -> AnalyzedSession {
    let step_refs: Vec<&TranscriptStep> = session.steps.iter().collect();
    analyze_session_steps(&step_refs, &session.identity, surface, session_id)
}

/// Zero-clone internal entry point shared by [`analyze_single_session`] and incremental window
/// projections so cached `TranscriptStep` payloads are never deep-cloned per dashboard window.
pub(super) fn analyze_session_steps(
    steps: &[&TranscriptStep],
    identity: &SessionIdentity,
    surface: &str,
    session_id: &str,
) -> AnalyzedSession {
    let session_kind = identity.kind;
    if steps.is_empty() {
        return AnalyzedSession {
            session_id: session_id.to_owned(),
            surface: surface.to_owned(),
            kind: session_kind,
            uses_agy_fast: false,
            startup_model: identity.startup_model.clone(),
            first_ts_ms: None,
            last_ts_ms: None,
            bench: SessionBenchAccum {
                kind: session_kind,
                has_startup_snapshot: identity.has_startup_snapshot,
                ..SessionBenchAccum::default()
            },
            model_benches: Vec::new(),
            turns: Vec::new(),
            spawns: Vec::new(),
            model_transitions: Vec::new(),
        };
    }

    let primary = analyze_session_inner(steps, identity, session_id, None);
    let mut distinct_models: Vec<String> = Vec::new();
    for t in &primary.turns {
        if !distinct_models
            .iter()
            .any(|m| m.as_str() == t.model.as_ref())
        {
            distinct_models.push(t.model.as_ref().to_owned());
        }
    }
    let model_benches = if distinct_models.len() > 1 {
        distinct_models
            .into_iter()
            .map(|m| {
                let pass = analyze_session_inner(steps, identity, session_id, Some(&m));
                (m, pass.bench)
            })
            .collect()
    } else {
        Vec::new()
    };

    let uses_agy_fast = primary.bench.session_fast_calls > 0;
    AnalyzedSession {
        session_id: session_id.to_owned(),
        surface: surface.to_owned(),
        kind: session_kind,
        uses_agy_fast,
        startup_model: identity.startup_model.clone(),
        first_ts_ms: primary.first_ts_ms,
        last_ts_ms: primary.last_ts_ms,
        bench: primary.bench,
        model_benches,
        turns: primary.turns,
        spawns: primary.spawns,
        model_transitions: primary.model_transitions,
    }
}

struct SessionAnalysisPass {
    bench: SessionBenchAccum,
    turns: Vec<TurnTokenRecord>,
    first_ts_ms: Option<i64>,
    last_ts_ms: Option<i64>,
    spawns: Vec<SubagentSpawnRecord>,
    model_transitions: Vec<ModelTransitionRecord>,
}

#[inline(never)]
fn analyze_session_inner(
    steps: &[&TranscriptStep],
    identity: &SessionIdentity,
    session_id: &str,
    model_filter: Option<&str>,
) -> SessionAnalysisPass {
    let session_kind = identity.kind;
    let mut acc = SessionBenchAccum {
        kind: session_kind,
        has_startup_snapshot: identity.has_startup_snapshot,
        ..SessionBenchAccum::default()
    };
    let mut turns: Vec<TurnTokenRecord> = Vec::new();
    let mut first_ts_ms: Option<i64> = None;
    let mut last_ts_ms: Option<i64> = None;

    let mut first_turn_ctx_recorded = false;
    let mut session_media_count = 0u64;
    let mut session_user_media_count = 0u64;
    let mut session_tool_media_count = 0u64;

    let mut prev_single_tool_name: Option<String> = None;
    let mut prev_planner_ms: Option<i64> = None;
    let mut prev_turn_had_user_input_between = false;
    let mut prev_turn_had_calls = false;
    let mut prev_turn_model: Option<String> = None;
    let mut baseline_model: Option<String> = None;
    let mut on_handoff_executor_step = false;
    let mut phase_max_effort_rank: Option<u8> = None;
    let mut saw_user_since_model = false;
    let mut spawns: Vec<SubagentSpawnRecord> = Vec::new();
    let mut transition_counts: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();

    let mut prev_cache_ctx_tok: Option<f64> = None;
    let mut prev_cache_planner_ms: Option<i64> = None;
    let mut prev_cache_model: Option<String> = None;
    let mut prev_cache_had_calls = false;
    let mut prev_cache_had_blocking_tool = false;
    let mut prev_cache_had_plan_switch = false;
    let mut between_cache_user_input = false;
    let mut between_cache_sys_msg = false;
    let mut between_cache_plan_notice = false;
    let mut between_cache_error = false;
    let mut miss_streak = 0u64;

    let flush_miss_streak = |streak: &mut u64, attr: &mut CacheMissAttribution| {
        if *streak >= 3 {
            attr.sustained_collapse_runs += 1;
            attr.sustained_collapse_turns += *streak;
        }
        *streak = 0;
    };

    for (i, &step) in steps.iter().enumerate() {
        let st = step.step_type.as_deref().unwrap_or("");
        if let Some(media) = &step.media
            && !media.is_empty()
        {
            let cnt = u64::try_from(media.len()).unwrap_or(0);
            session_media_count += cnt;
            if st == "USER_INPUT" {
                session_user_media_count += cnt;
            } else {
                session_tool_media_count += cnt;
            }
        }
        if st == "USER_INPUT" {
            prev_single_tool_name = None;
            prev_turn_had_user_input_between = true;
            prev_turn_had_calls = false;
            between_cache_user_input = true;
            saw_user_since_model = true;
            continue;
        }
        if st == "SYSTEM_MESSAGE" {
            between_cache_sys_msg = true;
            if let Some(Value::String(content)) = &step.content
                && re_is_match(&PLAN_MODE_NOTICE_RE, content)
            {
                between_cache_plan_notice = true;
            }
            if !prev_turn_had_calls {
                prev_single_tool_name = None;
                prev_turn_had_user_input_between = true;
            }
            continue;
        }
        if st == "ERROR_MESSAGE" {
            between_cache_error = true;
            if model_filter.is_none()
                && has_network_disconnect_error(step.error.as_ref(), step.content.as_ref())
                && !steps[..i]
                    .last()
                    .is_some_and(|prior| is_planner_error_echo(prior, step))
            {
                acc.network_error_count += 1;
            }
            continue;
        }
        if st != "PLANNER_RESPONSE" {
            continue;
        }

        let t_planner = parse_time_ms(step.created_at.as_deref());
        let safe_out_tok = value_to_non_neg_f64(step.output_tokens.as_ref());
        let safe_in_tok = value_to_non_neg_f64(step.input_tokens.as_ref());
        let safe_cache_tok = value_to_non_neg_f64(step.cache_read_tokens.as_ref());
        let ctx_tok = safe_in_tok + safe_cache_tok;
        let cur_model_canon = canonical_model_label(step.model.as_deref().unwrap_or(""));
        let cur_model = (cur_model_canon != "(unknown)").then(|| cur_model_canon.into_owned());
        let calls: &[TranscriptToolCall] = step.tool_calls.as_deref().unwrap_or(&[]);
        let has_blocking_tool = calls.iter().any(|c| {
            c.name
                .as_deref()
                .is_some_and(|n| BLOCKING_TOOLS.contains(&n))
        });
        let has_plan_mode_tool = calls.iter().any(|c| {
            c.name
                .as_deref()
                .is_some_and(|n| PLAN_MODE_TOOLS.contains(&n))
        });

        let cur_model_label = cur_model.as_deref().unwrap_or("(unknown)");
        let (
            turn_model_switched,
            turn_mid_turn_switch,
            turn_cross_family_switch,
            prev_model_for_transition,
        ) = if let (Some(pm), Some(cm)) = (&prev_turn_model, &cur_model)
            && !pm.eq_ignore_ascii_case(cm)
        {
            let mid_turn = !saw_user_since_model;
            let cross_family = parse_model_id(pm).family != parse_model_id(cm).family;
            (true, mid_turn, cross_family, Some(pm.clone()))
        } else {
            (false, false, false, None)
        };
        if let Some(cm) = &cur_model {
            let cur_effort_rank = parse_model_id(cm).effort.rank();
            if baseline_model.is_none() {
                baseline_model = Some(cm.clone());
            }
            if turn_model_switched {
                if turn_mid_turn_switch {
                    on_handoff_executor_step = baseline_model
                        .as_deref()
                        .is_some_and(|base| !base.eq_ignore_ascii_case(cm));
                    if let Some(r) = cur_effort_rank {
                        phase_max_effort_rank =
                            Some(phase_max_effort_rank.map_or(r, |cur| cur.max(r)));
                    }
                } else {
                    // A manual model switch across USER_INPUT starts a new user-chosen baseline.
                    on_handoff_executor_step = false;
                    baseline_model = Some(cm.clone());
                    phase_max_effort_rank = cur_effort_rank;
                }
            } else if let Some(r) = cur_effort_rank {
                phase_max_effort_rank = Some(phase_max_effort_rank.map_or(r, |cur| cur.max(r)));
            }
            prev_turn_model = Some(cm.clone());
            saw_user_since_model = false;
        }
        if model_filter.is_some_and(|want| cur_model_label != canonical_model_label(want)) {
            prev_turn_had_user_input_between = false;
            if t_planner.is_some() {
                prev_planner_ms = t_planner;
            }
            prev_single_tool_name = None;
            prev_turn_had_calls = !calls.is_empty();
            if ctx_tok > 0.0 {
                flush_miss_streak(&mut miss_streak, &mut acc.cache_miss);
                prev_cache_ctx_tok = Some(ctx_tok);
                prev_cache_planner_ms = t_planner;
                prev_cache_model = cur_model;
                prev_cache_had_calls = !calls.is_empty();
                prev_cache_had_blocking_tool = has_blocking_tool;
                prev_cache_had_plan_switch = has_plan_mode_tool;
                between_cache_user_input = false;
                between_cache_sys_msg = false;
                between_cache_plan_notice = false;
                between_cache_error = step.status.as_deref() == Some("ERROR");
            } else if step.status.as_deref() == Some("ERROR") {
                between_cache_error = true;
            } else {
                flush_miss_streak(&mut miss_streak, &mut acc.cache_miss);
                prev_cache_ctx_tok = None;
                prev_cache_planner_ms = None;
                prev_cache_model = None;
                prev_cache_had_calls = false;
                prev_cache_had_blocking_tool = false;
                prev_cache_had_plan_switch = false;
                between_cache_user_input = false;
                between_cache_sys_msg = false;
                between_cache_plan_notice = false;
                between_cache_error = false;
            }
            continue;
        }

        acc.has_planner = true;
        acc.llm_turns += 1;
        if turn_model_switched {
            if turn_mid_turn_switch {
                acc.mid_turn_model_switches = acc.mid_turn_model_switches.saturating_add(1);
                if turn_cross_family_switch {
                    acc.cross_family_mid_turn_switches =
                        acc.cross_family_mid_turn_switches.saturating_add(1);
                }
            }
            if model_filter.is_none()
                && let (Some(from_model), Some(to_model)) =
                    (prev_model_for_transition, cur_model.as_ref())
            {
                let entry = transition_counts
                    .entry((from_model, to_model.clone()))
                    .or_insert((0, 0));
                if turn_mid_turn_switch {
                    entry.0 = entry.0.saturating_add(1);
                } else {
                    entry.1 = entry.1.saturating_add(1);
                }
            }
        }

        if let Some(ms) = t_planner {
            first_ts_ms = Some(first_ts_ms.map_or(ms, |cur| cur.min(ms)));
            last_ts_ms = Some(last_ts_ms.map_or(ms, |cur| cur.max(ms)));
        }
        if let (Some(prev_ms), Some(cur_ms)) = (prev_planner_ms, t_planner)
            && !prev_turn_had_user_input_between
            && cur_ms >= prev_ms
        {
            let gap_sec = u64_to_f64(u64::try_from(cur_ms - prev_ms).unwrap_or(0)) / 1000.0;
            if gap_sec <= 3600.0 {
                acc.turn_gaps_total += 1;
                if gap_sec > 60.0 {
                    acc.turn_gaps_over60s += 1;
                }
            }
        }
        prev_turn_had_user_input_between = false;
        if t_planner.is_some() {
            prev_planner_ms = t_planner;
        }

        let in_tok = non_neg_f64_to_u64(safe_in_tok);
        let cache_tok = non_neg_f64_to_u64(safe_cache_tok);
        let out_tok = non_neg_f64_to_u64(safe_out_tok);
        acc.total_input_tokens = acc.total_input_tokens.saturating_add(in_tok);
        acc.total_cache_read_tokens = acc.total_cache_read_tokens.saturating_add(cache_tok);
        acc.total_output_tokens = acc.total_output_tokens.saturating_add(out_tok);

        let mut est_thinking_tok = 0u64;
        if safe_out_tok > 0.0 {
            acc.thinking_measured_turns += 1;
            let has_thinking_summary = value_as_non_empty_str(step.thinking.as_ref()).is_some();
            let text_len = match (&step.response, &step.content) {
                (Some(Value::String(r)), _) => r.encode_utf16().count(),
                (_, Some(Value::String(c))) => c.encode_utf16().count(),
                _ => 0,
            };
            let calls_len = if calls.is_empty() {
                0
            } else {
                serde_json::to_string(calls).map_or(0, |s| s.encode_utf16().count())
            };
            let visible_chars = u64_to_f64(u64::try_from(text_len + calls_len).unwrap_or(0));
            let est_hidden = (safe_out_tok - visible_chars / 3.5).max(0.0);
            est_thinking_tok = non_neg_f64_to_u64(est_hidden);
            acc.total_estimated_thinking_tokens = acc
                .total_estimated_thinking_tokens
                .saturating_add(est_thinking_tok);
            acc.estimated_thinking_samples.push(est_hidden);
            if !has_thinking_summary {
                acc.empty_thinking_summary_turns += 1;
                if est_hidden >= 200.0 {
                    acc.empty_summary_with_hidden200_turns += 1;
                }
            }
        }

        if !calls.is_empty()
            && calls.iter().all(|c| {
                c.name
                    .as_deref()
                    .is_some_and(|n| UI_PROGRESS_TOOLS.contains(&n))
            })
        {
            acc.solo_ui_progress_turns += 1;
        }

        let step_idx_ok = match &step.step_index {
            Some(Value::Number(n)) => n.as_f64().is_none_or(|v| v <= 4.0),
            _ => true,
        };
        if !first_turn_ctx_recorded
            && session_kind == SessionKind::Main
            && ctx_tok > 0.0
            && step_idx_ok
        {
            acc.first_turn_context = Some(ctx_tok);
            first_turn_ctx_recorded = true;
        }

        let mut turn_cache_miss = false;
        if ctx_tok > 0.0 {
            acc.context_sum += ctx_tok;
            acc.context_count += 1;
            if ctx_tok >= 150_000.0 {
                acc.over150k_count += 1;
            }
            if ctx_tok >= 300_000.0 {
                acc.over300k_count += 1;
            }
            if session_media_count > 0 && ctx_tok >= 180_000.0 {
                acc.multimodal_high_ctx_turns += 1;
                if session_tool_media_count > 0 {
                    acc.multimodal_high_ctx_tool_turns += 1;
                } else if session_user_media_count > 0 {
                    acc.multimodal_high_ctx_user_only_turns += 1;
                }
            }
            if ctx_tok >= 10_000.0 {
                acc.cache_hit_sum += safe_cache_tok / ctx_tok;
                acc.cache_hit_count += 1;
            }

            if let Some(prev_ctx) = prev_cache_ctx_tok {
                let is_compacted = prev_ctx >= 30_000.0 && ctx_tok < prev_ctx * 0.78;
                if is_compacted {
                    flush_miss_streak(&mut miss_streak, &mut acc.cache_miss);
                    acc.cache_miss.compaction_resets += 1;
                } else if prev_ctx >= 10_000.0 && ctx_tok >= 10_000.0 {
                    let hit_rate = safe_cache_tok / ctx_tok;
                    let retained_ratio = safe_cache_tok / prev_ctx;
                    if hit_rate < 0.5 && retained_ratio < 0.75 {
                        turn_cache_miss = true;
                        acc.cache_miss.total += 1;
                        miss_streak += 1;
                        if miss_streak > acc.cache_miss.max_consecutive_misses {
                            acc.cache_miss.max_consecutive_misses = miss_streak;
                        }
                        let valid_gap_sec = match (prev_cache_planner_ms, t_planner) {
                            (Some(pm), Some(cm)) if cm >= pm => {
                                Some(u64_to_f64(u64::try_from(cm - pm).unwrap_or(0)) / 1000.0)
                            }
                            _ => None,
                        };
                        // A model change invalidates the KV cache regardless of Plan Mode:
                        // Antigravity Orchestrator performs Planner<->Executor handoffs via
                        // `enter_plan_mode`/`exit_plan_mode`, so cross-model switches must be
                        // attributed to `model_switch` (and `orchestrator_handoff` when mid-turn)
                        // while same-model plan transitions remain `plan_mode_switch`.
                        if let (Some(pm), Some(cm)) = (&prev_cache_model, &cur_model)
                            && !pm.eq_ignore_ascii_case(cm)
                        {
                            acc.cache_miss.model_switch += 1;
                            if between_cache_user_input {
                                acc.cache_miss.manual_model_switch += 1;
                            } else {
                                acc.cache_miss.orchestrator_handoff += 1;
                            }
                        } else if prev_cache_had_plan_switch || between_cache_plan_notice {
                            acc.cache_miss.plan_mode_switch += 1;
                        } else if between_cache_error {
                            acc.cache_miss.error_retry += 1;
                        } else if valid_gap_sec.is_some_and(|g| g >= 60.0) {
                            if between_cache_user_input
                                || !prev_cache_had_calls
                                || prev_cache_had_blocking_tool
                            {
                                acc.cache_miss.idle_or_wait_gap += 1;
                            } else {
                                acc.cache_miss.active_slow_gap += 1;
                            }
                        } else if !prev_cache_had_calls
                            && (between_cache_sys_msg || between_cache_user_input)
                        {
                            acc.cache_miss.async_wakeup_fast += 1;
                        } else {
                            acc.cache_miss.fast_replica_or_prefix_miss += 1;
                        }
                    } else {
                        flush_miss_streak(&mut miss_streak, &mut acc.cache_miss);
                        if hit_rate < 0.5 && retained_ratio >= 0.75 {
                            acc.cache_miss.context_dilution_turns += 1;
                        }
                    }
                } else {
                    flush_miss_streak(&mut miss_streak, &mut acc.cache_miss);
                }
            }

            prev_cache_ctx_tok = Some(ctx_tok);
            prev_cache_planner_ms = t_planner;
            prev_cache_model.clone_from(&cur_model);
            prev_cache_had_calls = !calls.is_empty();
            prev_cache_had_blocking_tool = has_blocking_tool;
            prev_cache_had_plan_switch = has_plan_mode_tool;
            between_cache_user_input = false;
            between_cache_sys_msg = false;
            between_cache_plan_notice = false;
            let is_err_status = step.status.as_deref() == Some("ERROR");
            between_cache_error = is_err_status;
            if is_err_status
                && has_network_disconnect_error(step.error.as_ref(), step.content.as_ref())
            {
                acc.network_error_count += 1;
            }
        } else if step.status.as_deref() == Some("ERROR") {
            between_cache_error = true;
            if has_network_disconnect_error(step.error.as_ref(), step.content.as_ref()) {
                acc.network_error_count += 1;
            }
        } else {
            flush_miss_streak(&mut miss_streak, &mut acc.cache_miss);
            prev_cache_ctx_tok = None;
            prev_cache_planner_ms = None;
            prev_cache_model = None;
            prev_cache_had_calls = false;
            prev_cache_had_blocking_tool = false;
            prev_cache_had_plan_switch = false;
            between_cache_user_input = false;
            between_cache_sys_msg = false;
            between_cache_plan_notice = false;
            between_cache_error = false;
        }

        let mut agy_calls_this_turn: Vec<(usize, &TranscriptToolCall, &'static str)> = Vec::new();
        let mut spawn_calls_this_turn: Vec<(usize, PendingSpawn)> = Vec::new();
        let mut turn_corrupted_agy_calls = 0u64;
        let mut turn_fast_calls = 0u64;
        let mut turn_tool_calls = [0u32; 5];
        let mut turn_fast_ops = 0u64;
        let mut turn_total_ops = 0u64;

        if calls.is_empty() {
            prev_single_tool_name = None;
        } else {
            acc.tool_turns += 1;
            acc.total_tool_calls += u64::try_from(calls.len()).unwrap_or(0);

            if calls.len() == 1 {
                acc.single_tool_turns += 1;
                let single_name = calls.first().map_or_default(get_canonical_tool_name);
                if !single_name.is_empty()
                    && prev_single_tool_name.as_deref() == Some(single_name.as_str())
                {
                    acc.consecutive_single_chains_extra_turns += 1;
                }
                prev_single_tool_name = (!single_name.is_empty()).then_some(single_name);
            } else {
                prev_single_tool_name = None;
            }

            let mut edited_files_this_turn: BTreeMap<String, u64> = BTreeMap::new();
            let mut agy_tools_this_turn: BTreeMap<&'static str, u64> = BTreeMap::new();
            let mut mcp_calls_this_turn = 0u64;
            let mut run_cmd_calls_this_turn = 0u64;
            let mut read_paths = Vec::new();

            for (call_idx, call) in calls.iter().enumerate() {
                let name = call.name.as_deref().unwrap_or("");
                let parsed = call.parsed();
                let call_args = parsed.outer.as_deref();
                if model_filter.is_none()
                    && let Some(pending) = extract_pending_spawn(
                        call,
                        call_args,
                        cur_model_label,
                        acc.mid_turn_model_switches > 0,
                        cur_model.is_some() && on_handoff_executor_step,
                        cur_model.as_ref().and(phase_max_effort_rank),
                    )
                {
                    spawn_calls_this_turn.push((call_idx, pending));
                }
                if name == "read_file" {
                    turn_total_ops += 1;
                    if calls.len() >= MIN_READ_PATHS && read_paths.len() < MIN_READ_PATHS {
                        let path = get_target_path(call_args);
                        if !path.trim().is_empty() && !read_paths.contains(&path) {
                            read_paths.push(path);
                        }
                    }
                } else if name == "edit_file" {
                    acc.edit_file_calls += 1;
                    turn_total_ops += 1;
                    let p = get_target_path(call_args);
                    if !p.is_empty() {
                        let cnt = edited_files_this_turn.entry(p).or_insert(0);
                        *cnt += 1;
                        if *cnt > 1 {
                            acc.redundant_same_turn_edit_file_calls += 1;
                        }
                    }
                } else if name == "run_command" {
                    let cmd = get_command_string(call_args);
                    if let Some(cli_inv) = extract_agy_fast_cli_invocation(&cmd)
                        && let Some(tool_idx) = agy_fast_tool_index(cli_inv.tool)
                    {
                        acc.agy_fast_tool_calls[tool_idx] += 1;
                        turn_tool_calls[tool_idx] = turn_tool_calls[tool_idx].saturating_add(1);
                        acc.agy_cli_calls += 1;
                        acc.session_fast_calls += 1;
                        turn_fast_calls += 1;
                        mcp_calls_this_turn += 1;
                        *agy_tools_this_turn.entry(cli_inv.tool).or_insert(0) += 1;
                        agy_calls_this_turn.push((call_idx, call, cli_inv.tool));
                        let rc_info = (cli_inv.tool == "run_checks")
                            .then(|| inspect_cli_run_checks(&cli_inv.args));
                        if let Some(info) = rc_info {
                            if info.is_full_mode {
                                acc.run_checks_full_mode_calls += 1;
                                match info.full_mode_kind {
                                    RunChecksFullModeKind::BuildTest => {
                                        acc.run_checks_full_mode_build_test_calls += 1;
                                    }
                                    RunChecksFullModeKind::ReadonlyInfo => {
                                        acc.run_checks_full_mode_readonly_calls += 1;
                                    }
                                    RunChecksFullModeKind::Unknown => {}
                                }
                            }
                            if info.is_single_command {
                                acc.run_checks_single_command_calls += 1;
                            }
                        }
                        let cli_ops = count_cli_logical_ops(&cli_inv, rc_info);
                        turn_fast_ops += cli_ops;
                        turn_total_ops += cli_ops;
                    } else {
                        acc.run_command_calls += 1;
                        run_cmd_calls_this_turn += 1;
                        turn_total_ops += 1;
                        if is_readonly_search_shell(&cmd) {
                            acc.readonly_search_run_command_calls += 1;
                        }
                    }
                } else if let Some(fast_tool) = parsed.mcp_tool
                    && let Some(tool_idx) = agy_fast_tool_index(fast_tool)
                {
                    acc.agy_fast_tool_calls[tool_idx] += 1;
                    turn_tool_calls[tool_idx] = turn_tool_calls[tool_idx].saturating_add(1);
                    if mcp_identity::is_wrapper(name) {
                        acc.agy_lazy_calls += 1;
                    } else {
                        acc.agy_eager_calls += 1;
                    }
                    acc.session_fast_calls += 1;
                    turn_fast_calls += 1;
                    mcp_calls_this_turn += 1;
                    *agy_tools_this_turn.entry(fast_tool).or_insert(0) += 1;
                    agy_calls_this_turn.push((call_idx, call, fast_tool));
                    let inner = mcp_identity::tool_arguments(name, call_args);
                    let corrupted = has_corrupted_agy_fast_args(inner.as_deref(), fast_tool);
                    if corrupted {
                        acc.agy_corrupted_arg_calls += 1;
                        turn_corrupted_agy_calls += 1;
                    }
                    if fast_tool == "run_checks" {
                        let info = inspect_mcp_run_checks(inner.as_deref(), corrupted);
                        if info.is_full_mode {
                            acc.run_checks_full_mode_calls += 1;
                            match info.full_mode_kind {
                                RunChecksFullModeKind::BuildTest => {
                                    acc.run_checks_full_mode_build_test_calls += 1;
                                }
                                RunChecksFullModeKind::ReadonlyInfo => {
                                    acc.run_checks_full_mode_readonly_calls += 1;
                                }
                                RunChecksFullModeKind::Unknown => {}
                            }
                        }
                        if info.is_single_command {
                            acc.run_checks_single_command_calls += 1;
                        }
                    }
                    let ops = count_mcp_logical_ops(fast_tool, inner.as_deref(), corrupted);
                    turn_fast_ops += ops;
                    turn_total_ops += ops;
                } else {
                    turn_total_ops += 1;
                }
            }

            if mcp_calls_this_turn >= 2 {
                acc.multi_mcp_turns += 1;
                if agy_tools_this_turn.values().any(|&c| c >= 2) {
                    acc.multi_same_mcp_turns += 1;
                } else {
                    acc.multi_diff_mcp_turns += 1;
                }
            }
            if read_paths.len() >= MIN_READ_PATHS {
                acc.multi_file_read_turns += 1;
            }
            if run_cmd_calls_this_turn >= 2 {
                acc.multi_run_command_turns += 1;
            }
        }

        acc.agy_fast_logical_ops = acc.agy_fast_logical_ops.saturating_add(turn_fast_ops);
        acc.total_logical_ops = acc.total_logical_ops.saturating_add(turn_total_ops);
        prev_turn_had_calls = !calls.is_empty();

        let spawn_ctx = (model_filter.is_none() && !spawn_calls_this_turn.is_empty()).then_some(
            SpawnPairingContext {
                calls: spawn_calls_this_turn.as_slice(),
                session_id,
            },
        );
        let turn_deltas = evaluate_turn_results_and_timing(
            step,
            steps.get(i + 1..).unwrap_or(&[]),
            calls,
            &agy_calls_this_turn,
            spawn_ctx,
            t_planner,
            has_blocking_tool,
        );
        spawns.extend(turn_deltas.spawns);
        acc.agy_unpaired_result_calls += turn_deltas.agy_unpaired_result_calls;
        acc.mcp_spill_calls += turn_deltas.mcp_spill_calls;
        acc.agy_spill_calls += turn_deltas.agy_spill_calls;
        acc.agy_truncated_calls += turn_deltas.agy_truncated_calls;
        acc.agy_max_results_capped_calls += turn_deltas.agy_max_results_capped_calls;
        acc.agy_error_calls += turn_deltas.agy_error_calls;
        acc.agy_verify_failed_calls += turn_deltas.agy_verify_failed_calls;
        acc.long_sse60s_turns += turn_deltas.long_sse60s_turns;
        acc.long_sse120s_turns += turn_deltas.long_sse120s_turns;
        acc.llm_time_sec += turn_deltas.llm_time_sec;
        acc.stream_wait_sec += turn_deltas.stream_wait_sec;
        acc.tool_exec_time_sec += turn_deltas.tool_exec_time_sec;
        acc.active_time_sec += turn_deltas.active_time_sec;
        let turn_active_sec = turn_deltas.turn_active_sec;
        let turn_timed = turn_deltas.turn_timed;

        if turn_timed && safe_out_tok > 0.0 {
            acc.timed_output_tokens += safe_out_tok;
        }
        if turn_corrupted_agy_calls > 0 {
            // A call without a time could be new, so it must not look old.
            acc.agy_corrupted_arg_last_ms = acc
                .agy_corrupted_arg_last_ms
                .max(Some(t_planner.unwrap_or(i64::MAX)));
            acc.agy_corrupted_arg_wasted_sec += turn_active_sec;
            if out_tok > 0 {
                acc.agy_corrupted_arg_wasted_out_tokens = acc
                    .agy_corrupted_arg_wasted_out_tokens
                    .saturating_add(out_tok);
            }
        }

        turns.push(TurnTokenRecord {
            ts_ms: t_planner,
            model: intern_model_str(cur_model.as_deref().unwrap_or("(unknown)")),
            input_tokens: in_tok,
            cache_read_tokens: cache_tok,
            output_tokens: out_tok,
            estimated_thinking_tokens: est_thinking_tok,
            context_tokens: in_tok.saturating_add(cache_tok),
            agy_fast_calls: u32::try_from(turn_fast_calls).unwrap_or(u32::MAX),
            agy_fast_logical_ops: u32::try_from(turn_fast_ops).unwrap_or(u32::MAX),
            total_logical_ops: u32::try_from(turn_total_ops).unwrap_or(u32::MAX),
            cache_miss: turn_cache_miss,
            agy_fast_tool_calls: turn_tool_calls,
            mid_turn_model_switch: turn_mid_turn_switch,
        });
    }

    flush_miss_streak(&mut miss_streak, &mut acc.cache_miss);
    if acc.has_planner {
        acc.media_loaded_count = session_media_count;
        acc.user_media_count = session_user_media_count;
        acc.tool_media_count = session_tool_media_count;
    }

    let model_transitions: Vec<ModelTransitionRecord> = transition_counts
        .into_iter()
        .map(|((from_model, to_model), (mid_turn_count, manual_count))| {
            let cross_family =
                parse_model_id(&from_model).family != parse_model_id(&to_model).family;
            ModelTransitionRecord {
                from_model,
                to_model,
                mid_turn_count,
                manual_count,
                cross_family,
            }
        })
        .collect();

    SessionAnalysisPass {
        bench: acc,
        turns,
        first_ts_ms,
        last_ts_ms,
        spawns,
        model_transitions,
    }
}

pub fn analyze_transcript_sessions(sessions: &[LoadedSession]) -> BenchmarkMetrics {
    let refs: Vec<&LoadedSession> = sessions.iter().collect();
    analyze_transcript_sessions_refs(&refs)
}

pub(super) fn analyze_transcript_sessions_refs(sessions: &[&LoadedSession]) -> BenchmarkMetrics {
    let analyzed: Vec<AnalyzedSession> = sessions
        .iter()
        .map(|s| analyze_single_session(s, "Custom", "session"))
        .collect();
    let accs: Vec<&SessionBenchAccum> = analyzed.iter().map(|s| &s.bench).collect();
    merge_session_bench(&accs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disconnects(steps: Vec<TranscriptStep>) -> u64 {
        analyze_single_session(&LoadedSession::new(steps), "CLI", "test")
            .bench
            .network_error_count
    }

    fn failure(index: u64, kind: &str, error: &str) -> TranscriptStep {
        TranscriptStep {
            step_index: Some(index.into()),
            step_type: Some(kind.into()),
            status: Some(
                if kind == "PLANNER_RESPONSE" {
                    "ERROR"
                } else {
                    "DONE"
                }
                .into(),
            ),
            error: Some(error.into()),
            ..TranscriptStep::default()
        }
    }

    #[test]
    fn disconnect_counts_one_failure_per_planner_and_host_echo() {
        let planner = failure(41, "PLANNER_RESPONSE", "stream reading error: timed out");
        let echo = failure(
            42,
            "ERROR_MESSAGE",
            "API error (attempt 1): stream reading error: timed out",
        );
        assert_eq!(disconnects(vec![planner.clone(), echo.clone()]), 1);
        assert_eq!(disconnects(vec![echo.clone()]), 1);
        assert_eq!(
            disconnects(vec![planner.clone(), echo.clone(), planner, echo]),
            2
        );
    }

    #[test]
    fn disconnect_counts_eof_recognized_only_in_the_host_message() {
        let planner = failure(1, "PLANNER_RESPONSE", "unexpected EOF");
        let echo = failure(2, "ERROR_MESSAGE", "API error (attempt 1): unexpected EOF");
        assert_eq!(disconnects(vec![planner, echo]), 1);
    }

    #[test]
    fn disconnect_keeps_independent_messages_and_gaps() {
        let planner = failure(41, "PLANNER_RESPONSE", "broken pipe");
        for message in [
            failure(
                42,
                "ERROR_MESSAGE",
                "API error (attempt 1): connection reset by peer",
            ),
            failure(43, "ERROR_MESSAGE", "API error (attempt 1): broken pipe"),
            failure(42, "ERROR_MESSAGE", "API error (attempt ?): broken pipe"),
            failure(42, "ERROR_MESSAGE", "broken pipe"),
        ] {
            assert_eq!(disconnects(vec![planner.clone(), message]), 2);
        }
    }
}

use std::collections::BTreeMap;

use indexmap::IndexMap;
use serde_json::Value;

use super::analyze_helpers::{evaluate_turn_results_and_timing, median_of, round2};
use super::cli_ops::{
    RunChecksFullModeKind, count_cli_logical_ops, count_mcp_logical_ops, get_canonical_tool_name,
    has_corrupted_agy_fast_args, inspect_cli_run_checks, inspect_mcp_run_checks,
};
use super::cli_parse::{
    classify_session_kind, extract_agy_fast_cli_invocation, extract_agy_fast_inner_args_with_outer,
    extract_agy_fast_tool_name_with_args, session_has_startup_snapshot,
};
use super::shell::is_readonly_search_shell;
use super::types::{
    BLOCKING_TOOLS, BenchmarkMetrics, CacheMissAttribution, LoadedSession, PLAN_MODE_NOTICE_RE,
    PLAN_MODE_TOOLS, SessionKind, TranscriptToolCall, UI_PROGRESS_TOOLS, get_call_args,
    get_command_string, get_target_path, has_network_disconnect_error, non_neg_f64_to_u64,
    parse_time_ms, re_is_match, u64_to_f64, value_as_non_empty_str, value_to_non_neg_f64,
};

pub fn analyze_transcript_sessions(sessions: &[LoadedSession]) -> BenchmarkMetrics {
    let refs: Vec<&LoadedSession> = sessions.iter().collect();
    analyze_transcript_sessions_refs(&refs)
}

pub(super) fn analyze_transcript_sessions_refs(sessions: &[&LoadedSession]) -> BenchmarkMetrics {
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
    let mut total_output_tokens = 0.0f64;
    let mut timed_output_tokens = 0.0f64;
    let mut edit_file_calls = 0u64;
    let mut redundant_same_turn_edit_file_calls = 0u64;
    let mut run_command_calls = 0u64;
    let mut readonly_search_run_command_calls = 0u64;
    let mut agy_fast_tool_calls: IndexMap<String, u64> = IndexMap::new();
    for key in [
        "batch_search",
        "apply_edits",
        "read_slices",
        "quick_outline",
        "run_checks",
    ] {
        agy_fast_tool_calls.insert(key.to_string(), 0);
    }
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
    let mut agy_corrupted_arg_wasted_out_tokens = 0.0f64;
    let mut swarm_worker_sessions = 0u64;
    let mut swarm_worker_sessions_with_agy_fast = 0u64;
    let mut multi_mcp_turns = 0u64;
    let mut multi_same_mcp_turns = 0u64;
    let mut multi_diff_mcp_turns = 0u64;
    let mut multi_run_command_turns = 0u64;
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

    for &session in sessions {
        let steps = &session.steps;
        if steps.is_empty() {
            continue;
        }
        let identity_steps = session.identity_steps();
        let session_kind = classify_session_kind(identity_steps);
        let mut has_planner = false;
        let mut first_turn_ctx_recorded = false;
        let mut session_fast_calls = 0u64;
        let mut session_media_count = 0u64;
        let mut session_user_media_count = 0u64;
        let mut session_tool_media_count = 0u64;

        let mut prev_single_tool_name: Option<String> = None;
        let mut prev_planner_ms: Option<i64> = None;
        let mut prev_turn_had_user_input_between = false;
        let mut prev_turn_had_calls = false;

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

        for (i, step) in steps.iter().enumerate() {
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
                if has_network_disconnect_error(step.error.as_ref(), step.content.as_ref()) {
                    network_error_count += 1;
                }
                continue;
            }
            if st != "PLANNER_RESPONSE" {
                continue;
            }

            has_planner = true;
            llm_turns += 1;

            let t_planner = parse_time_ms(step.created_at.as_deref());
            if let (Some(prev_ms), Some(cur_ms)) = (prev_planner_ms, t_planner)
                && !prev_turn_had_user_input_between
                && cur_ms >= prev_ms
            {
                let gap_sec = u64_to_f64(u64::try_from(cur_ms - prev_ms).unwrap_or(0)) / 1000.0;
                if gap_sec <= 3600.0 {
                    turn_gaps_total += 1;
                    if gap_sec > 60.0 {
                        turn_gaps_over60s += 1;
                    }
                }
            }
            prev_turn_had_user_input_between = false;
            if t_planner.is_some() {
                prev_planner_ms = t_planner;
            }

            let safe_out_tok = value_to_non_neg_f64(step.output_tokens.as_ref());
            if safe_out_tok > 0.0 {
                total_output_tokens += safe_out_tok;
            }

            let safe_in_tok = value_to_non_neg_f64(step.input_tokens.as_ref());
            let safe_cache_tok = value_to_non_neg_f64(step.cache_read_tokens.as_ref());
            let ctx_tok = safe_in_tok + safe_cache_tok;
            let cur_model = step
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let calls: &[TranscriptToolCall] = step.tool_calls.as_deref().unwrap_or(&[]);

            if safe_out_tok > 0.0 {
                thinking_measured_turns += 1;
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
                estimated_thinking_samples.push(est_hidden);
                if !has_thinking_summary {
                    empty_thinking_summary_turns += 1;
                    if est_hidden >= 200.0 {
                        empty_summary_with_hidden200_turns += 1;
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
                solo_ui_progress_turns += 1;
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
                first_turn_context_samples.push(ctx_tok);
                first_turn_ctx_recorded = true;
            }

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

            if ctx_tok > 0.0 {
                context_sum += ctx_tok;
                context_count += 1;
                if ctx_tok >= 150_000.0 {
                    over150k_count += 1;
                }
                if ctx_tok >= 300_000.0 {
                    over300k_count += 1;
                }
                if session_media_count > 0 && ctx_tok >= 180_000.0 {
                    multimodal_high_ctx_turns += 1;
                    if session_tool_media_count > 0 {
                        multimodal_high_ctx_tool_turns += 1;
                    } else if session_user_media_count > 0 {
                        multimodal_high_ctx_user_only_turns += 1;
                    }
                }
                if ctx_tok >= 10_000.0 {
                    cache_hit_sum += safe_cache_tok / ctx_tok;
                    cache_hit_count += 1;
                }

                if let Some(prev_ctx) = prev_cache_ctx_tok {
                    let is_compacted = prev_ctx >= 30_000.0 && ctx_tok < prev_ctx * 0.78;
                    if is_compacted {
                        flush_miss_streak(&mut miss_streak, &mut cache_miss);
                        cache_miss.compaction_resets += 1;
                    } else if prev_ctx >= 10_000.0 && ctx_tok >= 10_000.0 {
                        let hit_rate = safe_cache_tok / ctx_tok;
                        let retained_ratio = safe_cache_tok / prev_ctx;
                        if hit_rate < 0.5 && retained_ratio < 0.75 {
                            cache_miss.total += 1;
                            miss_streak += 1;
                            if miss_streak > cache_miss.max_consecutive_misses {
                                cache_miss.max_consecutive_misses = miss_streak;
                            }
                            let valid_gap_sec = match (prev_cache_planner_ms, t_planner) {
                                (Some(pm), Some(cm)) if cm >= pm => {
                                    Some(u64_to_f64(u64::try_from(cm - pm).unwrap_or(0)) / 1000.0)
                                }
                                _ => None,
                            };
                            if prev_cache_had_plan_switch || between_cache_plan_notice {
                                cache_miss.plan_mode_switch += 1;
                            } else if let (Some(pm), Some(cm)) = (&prev_cache_model, &cur_model)
                                && pm != cm
                            {
                                cache_miss.model_switch += 1;
                            } else if between_cache_error {
                                cache_miss.error_retry += 1;
                            } else if valid_gap_sec.is_some_and(|g| g >= 60.0) {
                                if between_cache_user_input
                                    || !prev_cache_had_calls
                                    || prev_cache_had_blocking_tool
                                {
                                    cache_miss.idle_or_wait_gap += 1;
                                } else {
                                    cache_miss.active_slow_gap += 1;
                                }
                            } else if !prev_cache_had_calls
                                && (between_cache_sys_msg || between_cache_user_input)
                            {
                                cache_miss.async_wakeup_fast += 1;
                            } else {
                                cache_miss.fast_replica_or_prefix_miss += 1;
                            }
                        } else {
                            flush_miss_streak(&mut miss_streak, &mut cache_miss);
                            if hit_rate < 0.5 && retained_ratio >= 0.75 {
                                cache_miss.context_dilution_turns += 1;
                            }
                        }
                    } else {
                        flush_miss_streak(&mut miss_streak, &mut cache_miss);
                    }
                }

                prev_cache_ctx_tok = Some(ctx_tok);
                prev_cache_planner_ms = t_planner;
                prev_cache_model = cur_model;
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
                    network_error_count += 1;
                }
            } else if step.status.as_deref() == Some("ERROR") {
                between_cache_error = true;
                if has_network_disconnect_error(step.error.as_ref(), step.content.as_ref()) {
                    network_error_count += 1;
                }
            } else {
                flush_miss_streak(&mut miss_streak, &mut cache_miss);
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

            let mut agy_calls_this_turn: Vec<(usize, &TranscriptToolCall, &'static str)> =
                Vec::new();
            let mut turn_corrupted_agy_calls = 0u64;

            if calls.is_empty() {
                prev_single_tool_name = None;
            } else {
                tool_turns += 1;
                total_tool_calls += u64::try_from(calls.len()).unwrap_or(0);

                if calls.len() == 1 {
                    single_tool_turns += 1;
                    let single_name = calls
                        .first()
                        .map(get_canonical_tool_name)
                        .unwrap_or_default();
                    if !single_name.is_empty()
                        && prev_single_tool_name.as_deref() == Some(single_name.as_str())
                    {
                        consecutive_single_chains_extra_turns += 1;
                    }
                    prev_single_tool_name = (!single_name.is_empty()).then_some(single_name);
                } else {
                    prev_single_tool_name = None;
                }

                let mut edited_files_this_turn: BTreeMap<String, u64> = BTreeMap::new();
                let mut agy_tools_this_turn: BTreeMap<&'static str, u64> = BTreeMap::new();
                let mut mcp_calls_this_turn = 0u64;
                let mut run_cmd_calls_this_turn = 0u64;

                for (call_idx, call) in calls.iter().enumerate() {
                    let name = call.name.as_deref().unwrap_or("");
                    let call_args = get_call_args(call);
                    if name == "edit_file" {
                        edit_file_calls += 1;
                        total_logical_ops += 1;
                        let p = get_target_path(call_args.as_ref());
                        if !p.is_empty() {
                            let cnt = edited_files_this_turn.entry(p).or_insert(0);
                            *cnt += 1;
                            if *cnt > 1 {
                                redundant_same_turn_edit_file_calls += 1;
                            }
                        }
                    } else if name == "run_command" {
                        let cmd = get_command_string(call_args.as_ref());
                        if let Some(cli_inv) = extract_agy_fast_cli_invocation(&cmd)
                            && let Some(slot) = agy_fast_tool_calls.get_mut(cli_inv.tool)
                        {
                            *slot += 1;
                            agy_cli_calls += 1;
                            session_fast_calls += 1;
                            mcp_calls_this_turn += 1;
                            *agy_tools_this_turn.entry(cli_inv.tool).or_insert(0) += 1;
                            agy_calls_this_turn.push((call_idx, call, cli_inv.tool));
                            let rc_info = (cli_inv.tool == "run_checks")
                                .then(|| inspect_cli_run_checks(&cli_inv.args));
                            if let Some(info) = rc_info {
                                if info.is_full_mode {
                                    run_checks_full_mode_calls += 1;
                                    match info.full_mode_kind {
                                        RunChecksFullModeKind::BuildTest => {
                                            run_checks_full_mode_build_test_calls += 1;
                                        }
                                        RunChecksFullModeKind::ReadonlyInfo => {
                                            run_checks_full_mode_readonly_calls += 1;
                                        }
                                        RunChecksFullModeKind::Unknown => {}
                                    }
                                }
                                if info.is_single_command {
                                    run_checks_single_command_calls += 1;
                                }
                            }
                            let cli_ops = count_cli_logical_ops(&cli_inv, rc_info);
                            agy_fast_logical_ops += cli_ops;
                            total_logical_ops += cli_ops;
                        } else {
                            run_command_calls += 1;
                            run_cmd_calls_this_turn += 1;
                            total_logical_ops += 1;
                            if is_readonly_search_shell(&cmd) {
                                readonly_search_run_command_calls += 1;
                            }
                        }
                    } else if let Some(fast_tool) =
                        extract_agy_fast_tool_name_with_args(call, call_args.as_ref())
                        && let Some(slot) = agy_fast_tool_calls.get_mut(fast_tool)
                    {
                        *slot += 1;
                        if name == "call_mcp_tool" {
                            agy_lazy_calls += 1;
                        } else {
                            agy_eager_calls += 1;
                        }
                        session_fast_calls += 1;
                        mcp_calls_this_turn += 1;
                        *agy_tools_this_turn.entry(fast_tool).or_insert(0) += 1;
                        agy_calls_this_turn.push((call_idx, call, fast_tool));
                        let inner =
                            extract_agy_fast_inner_args_with_outer(call, call_args.as_ref());
                        let corrupted = has_corrupted_agy_fast_args(inner.as_ref(), fast_tool);
                        if corrupted {
                            agy_corrupted_arg_calls += 1;
                            turn_corrupted_agy_calls += 1;
                        }
                        if fast_tool == "run_checks" {
                            let info = inspect_mcp_run_checks(inner.as_ref(), corrupted);
                            if info.is_full_mode {
                                run_checks_full_mode_calls += 1;
                                match info.full_mode_kind {
                                    RunChecksFullModeKind::BuildTest => {
                                        run_checks_full_mode_build_test_calls += 1;
                                    }
                                    RunChecksFullModeKind::ReadonlyInfo => {
                                        run_checks_full_mode_readonly_calls += 1;
                                    }
                                    RunChecksFullModeKind::Unknown => {}
                                }
                            }
                            if info.is_single_command {
                                run_checks_single_command_calls += 1;
                            }
                        }
                        let ops = count_mcp_logical_ops(fast_tool, inner.as_ref(), corrupted);
                        agy_fast_logical_ops += ops;
                        total_logical_ops += ops;
                    } else {
                        total_logical_ops += 1;
                    }
                }

                if mcp_calls_this_turn >= 2 {
                    multi_mcp_turns += 1;
                    if agy_tools_this_turn.values().any(|&c| c >= 2) {
                        multi_same_mcp_turns += 1;
                    } else {
                        multi_diff_mcp_turns += 1;
                    }
                }
                if run_cmd_calls_this_turn >= 2 {
                    multi_run_command_turns += 1;
                }
            }

            prev_turn_had_calls = !calls.is_empty();

            let turn_deltas = evaluate_turn_results_and_timing(
                step,
                steps.get(i + 1..).unwrap_or(&[]),
                calls,
                &agy_calls_this_turn,
                t_planner,
                has_blocking_tool,
            );
            agy_unpaired_result_calls += turn_deltas.agy_unpaired_result_calls;
            mcp_spill_calls += turn_deltas.mcp_spill_calls;
            agy_spill_calls += turn_deltas.agy_spill_calls;
            agy_truncated_calls += turn_deltas.agy_truncated_calls;
            agy_max_results_capped_calls += turn_deltas.agy_max_results_capped_calls;
            agy_error_calls += turn_deltas.agy_error_calls;
            agy_verify_failed_calls += turn_deltas.agy_verify_failed_calls;
            long_sse60s_turns += turn_deltas.long_sse60s_turns;
            long_sse120s_turns += turn_deltas.long_sse120s_turns;
            llm_time_sec += turn_deltas.llm_time_sec;
            stream_wait_sec += turn_deltas.stream_wait_sec;
            tool_exec_time_sec += turn_deltas.tool_exec_time_sec;
            active_time_sec += turn_deltas.active_time_sec;
            let turn_active_sec = turn_deltas.turn_active_sec;
            let turn_timed = turn_deltas.turn_timed;

            if turn_timed && safe_out_tok > 0.0 {
                timed_output_tokens += safe_out_tok;
            }
            if turn_corrupted_agy_calls > 0 {
                agy_corrupted_arg_wasted_sec += turn_active_sec;
                if safe_out_tok > 0.0 {
                    agy_corrupted_arg_wasted_out_tokens += safe_out_tok;
                }
            }
        }

        flush_miss_streak(&mut miss_streak, &mut cache_miss);

        if has_planner {
            valid_sessions += 1;
            media_loaded_count += session_media_count;
            user_media_count += session_user_media_count;
            tool_media_count += session_tool_media_count;
            if session_fast_calls > 0 {
                sessions_with_agy_fast += 1;
            }
            if session_has_startup_snapshot(identity_steps) {
                sessions_with_snapshot += 1;
            }
            match session_kind {
                SessionKind::Swarm => {
                    swarm_worker_sessions += 1;
                    if session_fast_calls > 0 {
                        swarm_worker_sessions_with_agy_fast += 1;
                    }
                }
                SessionKind::Subagent => subagent_sessions += 1,
                SessionKind::Main => main_sessions += 1,
            }
        }
    }

    let fast_total: u64 = agy_fast_tool_calls.values().copied().sum();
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
        avg_agy_fast_packing: if fast_total > 0 {
            round2(u64_to_f64(agy_fast_logical_ops) / u64_to_f64(fast_total))
        } else {
            0.0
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
        total_output_tokens: non_neg_f64_to_u64(total_output_tokens),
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
        agy_corrupted_arg_wasted_out_tokens: non_neg_f64_to_u64(
            agy_corrupted_arg_wasted_out_tokens,
        ),
        swarm_worker_sessions,
        swarm_worker_sessions_with_agy_fast,
        multi_mcp_turns,
        multi_same_mcp_turns,
        multi_diff_mcp_turns,
        multi_run_command_turns,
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

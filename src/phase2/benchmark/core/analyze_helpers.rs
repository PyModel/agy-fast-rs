use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use super::ledger::SubagentSpawnRecord;
use super::types::{
    AGY_BUDGET_TRUNCATED_RE, AGY_ERROR_HEAD_RE, AGY_MAX_RESULTS_CAPPED_RE, AGY_SPILL_FOOTER_RE,
    AGY_VERIFY_FAILED_RE, BenchmarkDiagnostic, BenchmarkMetrics, CLI_CHECKS_SUMMARY_RE,
    CLI_EXIT_CODE_RE, HOST_METADATA_PREFIX_RE, HOST_SPILL_FIRST_LINE_RE,
    HOST_SPILL_MULTILINE_HEAD_RE, TranscriptStep, TranscriptToolCall, UI_PROGRESS_TOOLS,
    parse_time_ms, re_is_match, u64_to_f64, value_as_non_empty_str, value_to_i64_index,
};

fn strip_host_metadata_prefix(res_text: &str) -> String {
    if let Some(re) = HOST_METADATA_PREFIX_RE.as_ref() {
        re.replace(res_text, "").into_owned()
    } else {
        res_text.to_string()
    }
}

fn is_host_spill_body(body: &str) -> bool {
    let head_lines: Vec<&str> = body.lines().take(3).collect();
    let first_line = head_lines.first().copied().unwrap_or("");
    if re_is_match(&HOST_SPILL_FIRST_LINE_RE, first_line) {
        return true;
    }
    re_is_match(&HOST_SPILL_MULTILINE_HEAD_RE, first_line)
        && head_lines.join("\n").contains("output.txt")
}

fn get_tool_call_id_from_call(call: &TranscriptToolCall) -> Option<String> {
    for val in [&call.tool_call_id, &call.call_id, &call.id] {
        if let Some(s) = value_as_non_empty_str(val.as_ref()) {
            return Some(s.to_string());
        }
    }
    None
}

fn get_tool_call_id_from_step(step: &TranscriptStep) -> Option<String> {
    for val in [&step.tool_call_id, &step.call_id, &step.id] {
        if let Some(s) = value_as_non_empty_str(val.as_ref()) {
            return Some(s.to_string());
        }
    }
    None
}

#[expect(
    clippy::too_many_arguments,
    reason = "matches pairToolCallResult indexing tables without extra wrapper allocation"
)]
fn pair_tool_call_result_idx(
    planner_step: &TranscriptStep,
    call: &TranscriptToolCall,
    call_idx: usize,
    total_calls: usize,
    generic_count: usize,
    generic_by_id: &BTreeMap<String, usize>,
    generic_by_index: &BTreeMap<i64, usize>,
    any_generic_has_tool_call_id: bool,
) -> Option<usize> {
    if let Some(call_id) = get_tool_call_id_from_call(call) {
        if let Some(&idx) = generic_by_id.get(&call_id) {
            return Some(idx);
        }
        if any_generic_has_tool_call_id {
            return None;
        }
    }
    if let Some(planner_idx) = value_to_i64_index(planner_step.step_index.as_ref()) {
        if !generic_by_index.is_empty() {
            let offset = i64::try_from(call_idx).ok()?;
            return generic_by_index.get(&(planner_idx + 1 + offset)).copied();
        }
        return None;
    }
    if planner_step.step_index.is_none()
        && generic_by_index.is_empty()
        && generic_count == total_calls
    {
        return Some(call_idx);
    }
    None
}

pub(super) fn median_of(arr: &[f64]) -> f64 {
    if arr.is_empty() {
        return 0.0;
    }
    let mut sorted = arr.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted.get(mid).copied().unwrap_or(0.0)
    } else {
        let a = sorted.get(mid - 1).copied().unwrap_or(0.0);
        let b = sorted.get(mid).copied().unwrap_or(0.0);
        f64::midpoint(a, b)
    }
}

pub(super) fn round2(n: f64) -> f64 {
    if !n.is_finite() {
        return 0.0;
    }
    let rounded = (n * 100.0).round() / 100.0;
    if rounded.is_finite() { rounded } else { 0.0 }
}

pub(super) fn pct(ratio: f64) -> String {
    format!("{:.1}%", ratio * 100.0)
}

pub(super) fn format_commas_u64(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(char::from(b));
    }
    out
}

pub(super) struct TurnResultDeltas {
    pub(super) agy_unpaired_result_calls: u64,
    pub(super) mcp_spill_calls: u64,
    pub(super) agy_spill_calls: u64,
    pub(super) agy_truncated_calls: u64,
    pub(super) agy_max_results_capped_calls: u64,
    pub(super) agy_error_calls: u64,
    pub(super) agy_verify_failed_calls: u64,
    pub(super) long_sse60s_turns: u64,
    pub(super) long_sse120s_turns: u64,
    pub(super) llm_time_sec: f64,
    pub(super) stream_wait_sec: f64,
    pub(super) tool_exec_time_sec: f64,
    pub(super) active_time_sec: f64,
    pub(super) turn_active_sec: f64,
    pub(super) turn_timed: bool,
    pub(super) spawns: Vec<SubagentSpawnRecord>,
}

pub(super) struct SpawnPairingContext<'a> {
    pub(super) calls: &'a [(usize, &'a TranscriptToolCall, PendingSpawn)],
    pub(super) session_id: &'a str,
}

pub(super) fn evaluate_turn_results_and_timing(
    step: &TranscriptStep,
    following_steps: &[TranscriptStep],
    calls: &[TranscriptToolCall],
    agy_calls_this_turn: &[(usize, &TranscriptToolCall, &'static str)],
    spawn_ctx: Option<SpawnPairingContext<'_>>,
    t_planner: Option<i64>,
    has_blocking_tool: bool,
) -> TurnResultDeltas {
    let mut deltas = TurnResultDeltas {
        agy_unpaired_result_calls: 0,
        mcp_spill_calls: 0,
        agy_spill_calls: 0,
        agy_truncated_calls: 0,
        agy_max_results_capped_calls: 0,
        agy_error_calls: 0,
        agy_verify_failed_calls: 0,
        long_sse60s_turns: 0,
        long_sse120s_turns: 0,
        llm_time_sec: 0.0,
        stream_wait_sec: 0.0,
        tool_exec_time_sec: 0.0,
        active_time_sec: 0.0,
        turn_active_sec: 0.0,
        turn_timed: false,
        spawns: Vec::new(),
    };

    let mut generic_times: Vec<i64> = Vec::new();
    let mut generic_steps: Vec<&TranscriptStep> = Vec::new();
    let mut next_planner_ms: Option<i64> = None;
    let mut saw_error_before_next_planner = false;

    for nxt in following_steps {
        let nst = nxt.step_type.as_deref().unwrap_or("");
        if nst == "USER_INPUT" || (nst == "SYSTEM_MESSAGE" && calls.is_empty()) {
            break;
        }
        if nst == "ERROR_MESSAGE" {
            saw_error_before_next_planner = true;
            continue;
        }
        if nst == "PLANNER_RESPONSE" {
            next_planner_ms = parse_time_ms(nxt.created_at.as_deref());
            break;
        }
        if nst == "GENERIC" {
            generic_steps.push(nxt);
            if let Some(gt) = parse_time_ms(nxt.created_at.as_deref()) {
                generic_times.push(gt);
            }
        }
    }

    let has_ui_progress_call = calls.iter().any(|c| {
        c.name
            .as_deref()
            .is_some_and(|n| UI_PROGRESS_TOOLS.contains(&n))
    });
    let mut ui_progress_generic_indices: BTreeSet<usize> = BTreeSet::new();

    let has_spawn_calls = spawn_ctx.as_ref().is_some_and(|ctx| !ctx.calls.is_empty());
    if !agy_calls_this_turn.is_empty()
        || has_spawn_calls
        || (has_ui_progress_call && !generic_steps.is_empty())
    {
        let mut call_ids: BTreeSet<String> = BTreeSet::new();
        for c in calls {
            if let Some(cid) = get_tool_call_id_from_call(c) {
                call_ids.insert(cid);
            }
        }
        let mut generic_by_id: BTreeMap<String, usize> = BTreeMap::new();
        let mut generic_by_index: BTreeMap<i64, usize> = BTreeMap::new();
        let mut any_explicit = false;
        let mut any_matches = false;
        for (g_idx, gs) in generic_steps.iter().enumerate() {
            if value_as_non_empty_str(gs.tool_call_id.as_ref()).is_some()
                || value_as_non_empty_str(gs.call_id.as_ref()).is_some()
            {
                any_explicit = true;
            }
            if let Some(gid) = get_tool_call_id_from_step(gs) {
                if call_ids.contains(&gid) {
                    any_matches = true;
                }
                generic_by_id.entry(gid).or_insert(g_idx);
            }
            if let Some(s_idx) = value_to_i64_index(gs.step_index.as_ref()) {
                generic_by_index.entry(s_idx).or_insert(g_idx);
            }
        }
        let any_generic_has_id = any_explicit || any_matches;

        if has_ui_progress_call && !generic_steps.is_empty() {
            for (call_idx, call) in calls.iter().enumerate() {
                if !call
                    .name
                    .as_deref()
                    .is_some_and(|n| UI_PROGRESS_TOOLS.contains(&n))
                {
                    continue;
                }
                if let Some(g_idx) = pair_tool_call_result_idx(
                    step,
                    call,
                    call_idx,
                    calls.len(),
                    generic_steps.len(),
                    &generic_by_id,
                    &generic_by_index,
                    any_generic_has_id,
                ) {
                    ui_progress_generic_indices.insert(g_idx);
                }
            }
        }

        if let Some(ctx) = spawn_ctx {
            for (call_idx, call, pending) in ctx.calls {
                let Some(g_idx) = pair_tool_call_result_idx(
                    step,
                    call,
                    *call_idx,
                    calls.len(),
                    generic_steps.len(),
                    &generic_by_id,
                    &generic_by_index,
                    any_generic_has_id,
                ) else {
                    continue;
                };
                let Some(&res_step) = generic_steps.get(g_idx) else {
                    continue;
                };
                if let Some((_, child_ids)) = extract_spawn_result_children(
                    res_step.content.as_ref(),
                    ctx.session_id,
                    Some(pending.tool),
                ) {
                    for child_session_id in child_ids {
                        deltas.spawns.push(SubagentSpawnRecord {
                            tool: pending.tool.to_owned(),
                            target: pending.target.clone(),
                            requested_model: pending.requested_model.clone(),
                            parent_active_model: pending.parent_active_model.clone(),
                            child_session_id,
                            from_mid_turn_handoff: pending.from_mid_turn_handoff,
                            parent_max_effort_rank_at_spawn: pending
                                .parent_max_effort_rank_at_spawn,
                        });
                    }
                }
            }
        }

        for &(call_idx, call, fast_tool) in agy_calls_this_turn {
            let Some(g_idx) = pair_tool_call_result_idx(
                step,
                call,
                call_idx,
                calls.len(),
                generic_steps.len(),
                &generic_by_id,
                &generic_by_index,
                any_generic_has_id,
            ) else {
                deltas.agy_unpaired_result_calls += 1;
                continue;
            };
            let Some(&res_step) = generic_steps.get(g_idx) else {
                deltas.agy_unpaired_result_calls += 1;
                continue;
            };
            let res_text = res_step
                .content
                .as_ref()
                .and_then(Value::as_str)
                .unwrap_or("");
            let raw_body = strip_host_metadata_prefix(res_text);
            let mut cli_exit_code: Option<i32> = None;
            let mut body = raw_body.as_str();
            let is_run_cmd = call.name.as_deref() == Some("run_command");
            if is_run_cmd
                && let Some(caps) = CLI_EXIT_CODE_RE
                    .as_ref()
                    .and_then(|re| re.captures(&raw_body))
                && let (Some(full), Some(code_m)) = (caps.get(0), caps.get(1))
            {
                cli_exit_code = code_m.as_str().parse::<i32>().ok();
                body = raw_body.get(full.end()..).unwrap_or("");
            }
            let is_spill = is_host_spill_body(body);
            if is_spill {
                deltas.mcp_spill_calls += 1;
            } else {
                if re_is_match(&AGY_SPILL_FOOTER_RE, body) {
                    deltas.agy_spill_calls += 1;
                }
                if re_is_match(&AGY_BUDGET_TRUNCATED_RE, body) {
                    deltas.agy_truncated_calls += 1;
                }
                if re_is_match(&AGY_MAX_RESULTS_CAPPED_RE, body) {
                    deltas.agy_max_results_capped_calls += 1;
                }
            }
            let is_verify_failure =
                fast_tool == "apply_edits" && !is_spill && re_is_match(&AGY_VERIFY_FAILED_RE, body);
            let is_normal_failed_check = fast_tool == "run_checks"
                && cli_exit_code.is_some_and(|c| c != 0)
                && re_is_match(&CLI_CHECKS_SUMMARY_RE, body);
            let is_cli_error = cli_exit_code.is_some_and(|c| c != 0)
                && !is_verify_failure
                && !is_normal_failed_check;
            let is_error = matches!(res_step.status.as_deref(), Some("ERROR" | "INVALID"))
                || is_cli_error
                || re_is_match(&AGY_ERROR_HEAD_RE, body)
                || (is_run_cmd
                    && !is_verify_failure
                    && !is_normal_failed_check
                    && body.starts_with("Error:"));
            if is_error {
                deltas.agy_error_calls += 1;
            } else if is_verify_failure {
                deltas.agy_verify_failed_calls += 1;
            }
        }
    }

    if let Some(tp) = t_planner
        && !has_blocking_tool
    {
        if !generic_times.is_empty() {
            let mut exec_generic_times: Vec<i64> = Vec::new();
            for (g_idx, gs) in generic_steps.iter().enumerate() {
                if ui_progress_generic_indices.contains(&g_idx) {
                    continue;
                }
                if let Some(gt) = parse_time_ms(gs.created_at.as_deref()) {
                    exec_generic_times.push(gt);
                }
            }
            let anchors = if exec_generic_times.is_empty() {
                &generic_times
            } else {
                &exec_generic_times
            };
            if let (Some(&first_g), Some(&last_g)) =
                (anchors.iter().min(), generic_times.iter().max())
            {
                let diff_sec = |a: i64, b: i64| -> f64 {
                    if a <= b {
                        0.0
                    } else {
                        u64_to_f64(u64::try_from(a - b).unwrap_or(0)) / 1000.0
                    }
                };
                let llm_sec = diff_sec(first_g, tp);
                let spread_sec = diff_sec(last_g, first_g);
                let exec_sec = next_planner_ms.map_or(0.0, |nm| diff_sec(nm, last_g));
                let sse_dur_sec = diff_sec(last_g, tp);
                if sse_dur_sec <= 600.0 {
                    if sse_dur_sec >= 60.0 {
                        deltas.long_sse60s_turns += 1;
                    }
                    if sse_dur_sec >= 120.0 {
                        deltas.long_sse120s_turns += 1;
                    }
                }
                if llm_sec <= 600.0 {
                    deltas.llm_time_sec += llm_sec;
                    deltas.active_time_sec += llm_sec;
                    deltas.turn_active_sec += llm_sec;
                }
                if spread_sec <= 600.0 {
                    deltas.stream_wait_sec += spread_sec;
                    deltas.active_time_sec += spread_sec;
                    deltas.turn_active_sec += spread_sec;
                }
                if exec_sec <= 600.0 {
                    deltas.tool_exec_time_sec += exec_sec;
                    deltas.active_time_sec += exec_sec;
                    deltas.turn_active_sec += exec_sec;
                }
                if llm_sec <= 600.0 && spread_sec <= 600.0 {
                    deltas.turn_timed = true;
                }
            }
        } else if let Some(nm) = next_planner_ms
            && !saw_error_before_next_planner
            && step.status.as_deref() != Some("ERROR")
            && calls.is_empty()
            && generic_steps.is_empty()
        {
            let span_sec = if nm <= tp {
                0.0
            } else {
                u64_to_f64(u64::try_from(nm - tp).unwrap_or(0)) / 1000.0
            };
            if span_sec <= 600.0 {
                if span_sec >= 60.0 {
                    deltas.long_sse60s_turns += 1;
                }
                if span_sec >= 120.0 {
                    deltas.long_sse120s_turns += 1;
                }
                deltas.llm_time_sec += span_sec;
                deltas.active_time_sec += span_sec;
                deltas.turn_active_sec += span_sec;
                deltas.turn_timed = true;
            }
        }
    }

    deltas
}

#[must_use]
pub fn evaluate_benchmark_diagnostics(
    m: &BenchmarkMetrics,
    coverage_metrics: Option<&BenchmarkMetrics>,
) -> Vec<BenchmarkDiagnostic> {
    let mut diagnostics = Vec::new();
    if m.edit_file_calls >= 4
        && m.redundant_same_turn_edit_file_calls >= 3
        && u64_to_f64(m.redundant_same_turn_edit_file_calls) / u64_to_f64(m.edit_file_calls) >= 0.25
    {
        let rate =
            u64_to_f64(m.redundant_same_turn_edit_file_calls) / u64_to_f64(m.edit_file_calls);
        diagnostics.push(BenchmarkDiagnostic {
            code: "redundant-edit-file",
            severity: "warn",
            message: format!(
                "Redundant same-turn edit_file calls: {}/{} ({}); batch multi-hunk/multi-file edits into apply_edits (or --cli edit in Swarm workers).",
                m.redundant_same_turn_edit_file_calls,
                m.edit_file_calls,
                pct(rate)
            ),
        });
    }
    let rc_total = m
        .agy_fast_tool_calls
        .get("run_checks")
        .copied()
        .unwrap_or(0);
    if rc_total >= 4
        && m.run_checks_full_mode_build_test_calls >= 3
        && u64_to_f64(m.run_checks_full_mode_build_test_calls) / u64_to_f64(rc_total) >= 0.35
    {
        let rate = u64_to_f64(m.run_checks_full_mode_build_test_calls) / u64_to_f64(rc_total);
        diagnostics.push(BenchmarkDiagnostic {
            code: "run-checks-full-overuse",
            severity: "warn",
            message: format!(
                "run_checks full-mode on build/test checks: {}/{rc_total} ({}); omit outputMode to default to \"compact\" unless inspecting exit-0 warnings.",
                m.run_checks_full_mode_build_test_calls,
                pct(rate)
            ),
        });
    }
    if rc_total >= 4
        && m.run_checks_single_command_calls >= 3
        && u64_to_f64(m.run_checks_single_command_calls) / u64_to_f64(rc_total) >= 0.5
    {
        let rate = u64_to_f64(m.run_checks_single_command_calls) / u64_to_f64(rc_total);
        diagnostics.push(BenchmarkDiagnostic {
            code: "run-checks-single-cmd",
            severity: "warn",
            message: format!(
                "Single-command run_checks calls: {}/{rc_total} ({}); route standalone single commands and stdout probes to run_command.",
                m.run_checks_single_command_calls,
                pct(rate)
            ),
        });
    }
    let cov = coverage_metrics.unwrap_or(m);
    if cov.swarm_worker_sessions >= 3
        && cov
            .swarm_worker_sessions
            .saturating_sub(cov.swarm_worker_sessions_with_agy_fast)
            >= 2
        && u64_to_f64(cov.swarm_worker_sessions_with_agy_fast)
            / u64_to_f64(cov.swarm_worker_sessions)
            < 0.5
    {
        let rate = u64_to_f64(cov.swarm_worker_sessions_with_agy_fast)
            / u64_to_f64(cov.swarm_worker_sessions);
        diagnostics.push(BenchmarkDiagnostic {
            code: "swarm-low-coverage",
            severity: "warn",
            message: format!(
                "Swarm worker agy-fast coverage is {}/{} ({}); workers read the workspace GEMINI.md, so run agy-fast config --swarm-rules on.",
                cov.swarm_worker_sessions_with_agy_fast,
                cov.swarm_worker_sessions,
                pct(rate)
            ),
        });
    }
    if m.agy_corrupted_arg_calls >= 2 {
        diagnostics.push(BenchmarkDiagnostic {
            code: "corrupted-host-args",
            severity: "warn",
            message: format!(
                "Host corrupted nested arguments on {} agy-fast call(s) (wasted {:.1}s, {} out tok); prefer eager tool loading when safe or switch apply_edits to string mode.",
                m.agy_corrupted_arg_calls,
                m.agy_corrupted_arg_wasted_sec,
                format_commas_u64(m.agy_corrupted_arg_wasted_out_tokens)
            ),
        });
    }
    diagnostics
}

#[must_use]
pub fn format_diagnostics_markdown(diagnostics: &[BenchmarkDiagnostic]) -> String {
    if diagnostics.is_empty() {
        return String::new();
    }
    let mut lines = vec!["## Actionable Diagnostics".to_string(), String::new()];
    for d in diagnostics {
        lines.push(format!("- [{}] {}", d.severity, d.message));
    }
    lines.join("\n")
}

pub(super) struct PendingSpawn {
    pub tool: &'static str,
    pub target: String,
    pub requested_model: Option<String>,
    pub parent_active_model: String,
    pub from_mid_turn_handoff: bool,
    pub parent_max_effort_rank_at_spawn: Option<u8>,
}

static SUBAGENT_CONVERSATION_ID_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#""(conversationId|conversation_id)"\s*:\s*"([A-Za-z0-9][A-Za-z0-9._-]{3,63})""#)
        .ok()
});

fn unwrap_transcript_arg_str(val: Option<&Value>) -> Option<String> {
    let raw = val?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.len() >= 2
        && raw.starts_with('"')
        && raw.ends_with('"')
        && let Ok(inner) = serde_json::from_str::<String>(raw)
    {
        let trimmed = inner.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    Some(raw.to_owned())
}

fn obj_get_either<'a>(obj: &'a Map<String, Value>, a: &str, b: &str) -> Option<&'a Value> {
    obj.get(a).or_else(|| obj.get(b))
}

pub(super) fn extract_pending_spawn(
    call: &TranscriptToolCall,
    call_args: Option<&Map<String, Value>>,
    active_model: &str,
    from_mid_turn_handoff: bool,
    parent_max_effort_rank_at_spawn: Option<u8>,
) -> Option<PendingSpawn> {
    match call.name.as_deref()? {
        "invoke_subagent" => {
            let target = call_args
                .and_then(|o| {
                    unwrap_transcript_arg_str(obj_get_either(o, "TypeName", "type_name"))
                        .or_else(|| unwrap_transcript_arg_str(obj_get_either(o, "Role", "role")))
                })
                .unwrap_or_else(|| "subagent".to_owned());
            let requested_model = call_args
                .and_then(|o| unwrap_transcript_arg_str(obj_get_either(o, "Model", "model")));
            Some(PendingSpawn {
                tool: "invoke_subagent",
                target,
                requested_model,
                parent_active_model: active_model.to_owned(),
                from_mid_turn_handoff,
                parent_max_effort_rank_at_spawn,
            })
        }
        "swarm" => {
            let obj = call_args?;
            let action = unwrap_transcript_arg_str(obj_get_either(obj, "action", "Action"))?;
            if !action.eq_ignore_ascii_case("add") {
                return None;
            }
            let target = unwrap_transcript_arg_str(obj_get_either(obj, "name", "Name"))
                .unwrap_or_else(|| "worker".to_owned());
            let requested_model = unwrap_transcript_arg_str(obj_get_either(obj, "model", "Model"));
            Some(PendingSpawn {
                tool: "swarm",
                target,
                requested_model,
                parent_active_model: active_model.to_owned(),
                from_mid_turn_handoff,
                parent_max_effort_rank_at_spawn,
            })
        }
        _ => None,
    }
}

fn collect_conversation_ids_from_json(
    value: &Value,
    parent_session_id: &str,
    out: &mut Vec<String>,
) {
    match value {
        Value::Object(map) => {
            for key in ["conversation_id", "conversationId"] {
                if let Some(child_id) = map.get(key).and_then(Value::as_str).map(str::trim)
                    && !child_id.is_empty()
                    && child_id != parent_session_id
                    && !out.iter().any(|x| x == child_id)
                {
                    out.push(child_id.to_owned());
                }
            }
            for v in map.values() {
                collect_conversation_ids_from_json(v, parent_session_id, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_conversation_ids_from_json(item, parent_session_id, out);
            }
        }
        _ => {}
    }
}

fn extract_spawn_result_children(
    content: Option<&Value>,
    parent_session_id: &str,
    expected_tool: Option<&'static str>,
) -> Option<(&'static str, Vec<String>)> {
    let allow_subagent = expected_tool.is_none_or(|t| t == "invoke_subagent");
    let allow_swarm = expected_tool.is_none_or(|t| t == "swarm");

    match content? {
        Value::String(s) => {
            let stripped = strip_host_metadata_prefix(s);
            let body = stripped.trim();
            if allow_subagent && body.starts_with("Created the following subagent:") {
                let re = SUBAGENT_CONVERSATION_ID_RE.as_ref()?;
                let mut ids = Vec::new();
                for caps in re.captures_iter(body) {
                    let Some(id_m) = caps.get(2) else {
                        continue;
                    };
                    let child_id = id_m.as_str();
                    if child_id == parent_session_id || ids.iter().any(|x| x == child_id) {
                        continue;
                    }
                    ids.push(child_id.to_owned());
                }
                return (!ids.is_empty()).then_some(("invoke_subagent", ids));
            }
            if allow_swarm
                && body.starts_with('{')
                && let Ok(parsed) = serde_json::from_str::<Value>(body)
                && parsed
                    .as_object()
                    .and_then(|o| o.get("status"))
                    .and_then(Value::as_str)
                    == Some("added")
            {
                let mut ids = Vec::new();
                collect_conversation_ids_from_json(&parsed, parent_session_id, &mut ids);
                return (!ids.is_empty()).then_some(("swarm", ids));
            }
            None
        }
        other @ Value::Object(map) => {
            if allow_swarm && map.get("status").and_then(Value::as_str) == Some("added") {
                let mut ids = Vec::new();
                collect_conversation_ids_from_json(other, parent_session_id, &mut ids);
                return (!ids.is_empty()).then_some(("swarm", ids));
            }
            None
        }
        _ => None,
    }
}

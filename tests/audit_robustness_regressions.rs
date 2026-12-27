//! End-to-end regression tests for telemetry audit robustness fixes (`S1`–`S13`).

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use serde_json::{Map, Value, json};

use agy_fast::phase2::benchmark::core::analyze_transcript_sessions;
use agy_fast::phase2::benchmark::suggest::generate_tuning_recommendations_with_telemetry;
use agy_fast::phase2::installer::doctor::inspect_telemetry_status;
use agy_fast::phase2::telemetry::cli::format_summary_markdown;
use agy_fast::phase2::telemetry::{TelemetryFilter, aggregate_events};
use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::tools::read_slices::run_read_slices;
use agy_fast::tools::run_checks::run_checks;
use agy_fast::utils::output_filter::{
    FenceTracker, clamp_text_to_wire_bytes, json_string_encoded_len,
};
use agy_fast::utils::spill::{
    ReserveSpillOptions, SPILL_MAX_FILE_BYTES, SPILL_MAX_FILES, SpillToolName, reserve_spill,
    write_spill_file,
};
use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, CallStats, ReadEventsResult, TELEMETRY_SCHEMA_VERSION, TelemetryEvent,
    TelemetrySurface, build_event, extract_batch_size, scope_call_stats,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");
const CONV: &str = "a1b2c3d4-0000-4000-8000-000000000011";

fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

fn clean_bin_cmd(home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGY_FAST_AUTO_UPDATE", "off");
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_CACHE_DIR",
        "AGY_FAST_TELEMETRY",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_SPILL",
        "AGY_FAST_SPILL_DIR",
        "AGY_FAST_ROUTING_REMINDERS",
        "AGY_FAST_EDITS_FORMAT",
        "AGY_FAST_INDEX_DISK_CACHE",
        "AGY_FAST_TEST_MODE",
        "PYTEST_CURRENT_TEST",
        "NEXTEST_RUN_ID",
        "CARGO_MANIFEST_DIR",
        "ANTIGRAVITY_LS_VERSION",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn run_routing_hook(home: &Path, payload: &Value) -> Result<Value, Box<dyn std::error::Error>> {
    let mut child = clean_bin_cmd(home)
        .arg("routing-hook")
        .env("AGY_FAST_TELEMETRY", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut pipe) = child.stdin.take() {
        pipe.write_all(payload.to_string().as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "routing-hook failed: {:?}",
        out.status
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn mcp_session(
    home: &Path,
    cwd: &Path,
    extra_env: &[(&str, &str)],
    requests: &[Value],
) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let mut cmd = clean_bin_cmd(home);
    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        for req in requests {
            writeln!(stdin, "{req}")?;
        }
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "mcp server exited {:?}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let mut responses = Vec::new();
    for line in String::from_utf8(out.stdout)?.lines() {
        if !line.trim().is_empty() {
            responses.push(serde_json::from_str(line)?);
        }
    }
    Ok(responses)
}

fn response_by_id(resps: &[Value], id: u64) -> Option<&Value> {
    resps
        .iter()
        .find(|v| v.get("id").and_then(Value::as_u64) == Some(id))
}

#[test]
fn s1_and_s2_routing_hook_persists_context_cursor_and_ignores_unrelated_mcp_args_and_errors()
-> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let post = |tool: &str, args: Value, extra: Option<(&str, Value)>| {
        let mut tc = json!({ "id": "c1", "name": tool, "args": args });
        if let (Some((k, v)), Some(obj)) = (extra, tc.as_object_mut()) {
            obj.insert(k.to_owned(), v);
        }
        run_routing_hook(
            &home,
            &json!({
                "hookEventName": "PostToolUse",
                "conversationId": CONV,
                "cwd": home.to_string_lossy(),
                "toolCall": tc,
            }),
        )
    };

    // Two lone shell searches.
    post(
        "run_command",
        json!({"CommandLine": "rg -n alpha src"}),
        None,
    )?;
    post(
        "run_command",
        json!({"CommandLine": "rg -n beta src"}),
        None,
    )?;

    // Unrelated MCP calls mentioning "agy-fast" or "fast" in arbitrary args must NOT reset count.
    post(
        "call_mcp_tool",
        json!({"ServerName": "github", "ToolName": "search", "query": "agy-fast"}),
        None,
    )?;
    post(
        "mcp_tool",
        json!({"ServerName": "context7", "ToolName": "query-docs", "mode": "fast"}),
        None,
    )?;
    // Errored agy-fast MCP calls must NOT reset count either.
    post(
        "call_mcp_tool",
        json!({"ServerName": "agy-fast_fast", "ToolName": "batch_search"}),
        Some(("isError", json!(true))),
    )?;

    // Third search crosses the reminder threshold.
    post(
        "run_command",
        json!({"CommandLine": "rg -n gamma src"}),
        None,
    )?;
    let reminded = run_routing_hook(
        &home,
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": CONV,
            "cwd": home.to_string_lossy(),
        }),
    )?;
    let text = reminded
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .ok_or("expected routing reminder after 3 searches")?;
    assert!(text.contains("3 shell searches"), "{text}");

    // Context notice incremental cursor: 1 user message persists `<conv>.ctx` without firing.
    let transcript = home.join("transcript.jsonl");
    let user = json!({"type": "USER_INPUT", "content": "hi"}).to_string();
    let turn = json!({
        "type": "PLANNER_RESPONSE",
        "input_tokens": 5_000,
        "cache_read_tokens": 350_000
    })
    .to_string();
    fs::write(&transcript, format!("{user}\n{turn}\n"))?;
    let pre_ctx = run_routing_hook(
        &home,
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": CONV,
            "cwd": home.to_string_lossy(),
            "transcriptPath": transcript.to_string_lossy(),
        }),
    )?;
    assert_eq!(pre_ctx, json!({}), "one-shot transcript must not notify");
    let cursor_file = home
        .join(".gemini")
        .join("cache")
        .join("agy-fast")
        .join("routing")
        .join(format!("{CONV}.ctx"));
    assert!(
        cursor_file.is_file(),
        "expected persisted incremental cursor at {}",
        cursor_file.display()
    );

    // Appending a second user message resumes from cursor and emits context_notice.
    fs::write(&transcript, format!("{user}\n{turn}\n{user}\n{turn}\n"))?;
    let notified = run_routing_hook(
        &home,
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": CONV,
            "cwd": home.to_string_lossy(),
            "transcriptPath": transcript.to_string_lossy(),
        }),
    )?;
    let notice = notified
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .ok_or("expected context notice after second USER_INPUT")?;
    assert!(notice.contains("/compact"), "{notice}");
    Ok(())
}

#[test]
fn s4_suggest_keeps_swarm_and_run_checks_full_diagnostics_visible_when_mitigated() -> TestResult {
    let mut metrics = analyze_transcript_sessions(&[]);
    metrics
        .agy_fast_tool_calls
        .insert("run_checks".to_owned(), 6);
    metrics.run_checks_full_mode_build_test_calls = 4;
    metrics.swarm_worker_sessions = 5;
    metrics.swarm_worker_sessions_with_agy_fast = 1;

    let doctor = json!({
        "toolLoading": {"effective": "lazy", "acpEagerRisk": true},
        "hostCompat": {"editsFormat": "string"},
        "spillCache": {"enabled": true},
        "swarmRules": {"enabled": true},
        "rulesProfile": {"effective": "default"}
    });
    let recs = generate_tuning_recommendations_with_telemetry(Some(&metrics), Some(&doctor), None);
    let swarm = recs
        .iter()
        .find(|r| r.id == "swarm-low-coverage")
        .ok_or("swarm-low-coverage must not be silently dropped when swarmRules=true")?;
    assert_eq!(swarm.severity, "info");
    assert!(
        !swarm.evidence.contains("--swarm-rules on"),
        "mitigated swarm evidence must not contradict enabled config: {swarm:?}"
    );
    assert!(swarm.command.contains("swarm-brief"), "{swarm:?}");

    let full_rc = recs
        .iter()
        .find(|r| r.id == "run-checks-full-overuse")
        .ok_or("run-checks-full-overuse must not be silently dropped when spill=true")?;
    assert_eq!(full_rc.severity, "info");
    assert!(
        !full_rc.command.contains("--spill on"),
        "mitigated run-checks-full-overuse must not suggest --spill on: {full_rc:?}"
    );
    Ok(())
}

#[test]
fn s6_read_slices_schema_honors_string_mode_and_parses_stringified_slices_and_ranges() -> TestResult
{
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("sample.txt"), "line1\nline2\nline3\n")?;

    let init_and_list = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "audit-test", "version": "1.0"}
            }
        }),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    ];

    let str_resps = mcp_session(
        &home,
        &ws,
        &[("AGY_FAST_EDITS_FORMAT", "string")],
        &init_and_list,
    )?;
    let tools_str = response_by_id(&str_resps, 2)
        .and_then(|v| v.pointer("/result/tools"))
        .and_then(Value::as_array)
        .ok_or("missing tools/list response")?;
    let rs_str = tools_str
        .iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some("read_slices"))
        .ok_or("missing read_slices tool")?;
    assert_eq!(
        rs_str
            .pointer("/inputSchema/properties/slices/type")
            .and_then(Value::as_str),
        Some("string")
    );

    let arr_resps = mcp_session(
        &home,
        &ws,
        &[("AGY_FAST_EDITS_FORMAT", "array")],
        &init_and_list,
    )?;
    let tools_arr = response_by_id(&arr_resps, 2)
        .and_then(|v| v.pointer("/result/tools"))
        .and_then(Value::as_array)
        .ok_or("missing tools/list response")?;
    let rs_arr = tools_arr
        .iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some("read_slices"))
        .ok_or("missing read_slices tool")?;
    assert_eq!(
        rs_arr
            .pointer("/inputSchema/properties/slices/type")
            .and_then(Value::as_str),
        Some("array")
    );

    // Stringified slices array AND nested stringified ranges inside slice object.
    let mut args = Map::new();
    args.insert(
        "slices".to_owned(),
        json!("[{\"path\":\"sample.txt\",\"ranges\":\"[[1,2]]\"}]"),
    );
    assert_eq!(extract_batch_size("read_slices", &args), 1);
    let res = run_read_slices(&args, &ws);
    assert!(!res.is_error, "{}", res.text);
    assert!(
        res.text.contains("line1") && res.text.contains("line2"),
        "{}",
        res.text
    );
    Ok(())
}

#[test]
fn s7_over_budget_quick_outline_and_read_slices_spill_and_record_telemetry() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("ws");
    let spill_dir = home.join("spills");
    let telem_dir = home.join("telemetry");
    fs::create_dir_all(&ws)?;

    let mut file_names = Vec::new();
    for file_idx in 0..8 {
        let name = format!("mod_{file_idx}.rs");
        let mut src = String::new();
        for fn_idx in 0..45 {
            let _ = writeln!(
                src,
                "pub fn symbol_{file_idx}_{fn_idx}_long_descriptor(arg: usize) -> usize {{ arg + {fn_idx} }}"
            );
        }
        fs::write(ws.join(&name), src)?;
        file_names.push(name);
    }

    let requests = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "audit-spill", "version": "1.0"}
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "quick_outline",
                "arguments": { "cwd": ws.to_string_lossy(), "paths": file_names }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "read_slices",
                "arguments": {
                    "cwd": ws.to_string_lossy(),
                    "lineRanges": [
                        "mod_0.rs:1-45",
                        "mod_1.rs:1-45",
                        "mod_2.rs:1-45",
                        "mod_3.rs:1-45"
                    ]
                }
            }
        }),
    ];

    let spill_str = spill_dir.to_string_lossy().into_owned();
    let telem_str = telem_dir.to_string_lossy().into_owned();
    let resps = mcp_session(
        &home,
        &ws,
        &[
            ("AGY_FAST_SPILL", "1"),
            ("AGY_FAST_SPILL_DIR", &spill_str),
            ("AGY_FAST_TELEMETRY", "1"),
            ("AGY_FAST_TELEMETRY_DIR", &telem_str),
        ],
        &requests,
    )?;

    let outline_text = response_by_id(&resps, 2)
        .and_then(|v| v.pointer("/result/content/0/text"))
        .and_then(Value::as_str)
        .ok_or("missing quick_outline response")?;
    assert!(
        outline_text.len() <= 9600,
        "quick_outline exceeded 9600B inline cap: {}",
        outline_text.len()
    );
    assert!(
        outline_text.contains("Full output saved:"),
        "expected quick_outline spill footer:\n{outline_text}"
    );
    assert!(
        outline_text.contains("-quick_outline-"),
        "expected quick_outline spill filename:\n{outline_text}"
    );

    let slice_text = response_by_id(&resps, 3)
        .and_then(|v| v.pointer("/result/content/0/text"))
        .and_then(Value::as_str)
        .ok_or("missing read_slices response")?;
    assert!(
        slice_text.len() <= 9600,
        "read_slices exceeded 9600B inline cap: {}",
        slice_text.len()
    );
    assert!(
        slice_text.contains("Full output saved:") && slice_text.contains("-read_slices-"),
        "expected read_slices spill footer:\n{slice_text}"
    );

    let raw_events = fs::read_to_string(telem_dir.join(ACTIVE_SEGMENT_NAME))?;
    let events: Vec<Value> = raw_events
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    for tool in ["quick_outline", "read_slices"] {
        let ev = events
            .iter()
            .find(|v| v.get("tool").and_then(Value::as_str) == Some(tool))
            .ok_or_else(|| format!("missing telemetry event for {tool}"))?;
        assert_eq!(ev.get("wire_clamped").and_then(Value::as_bool), Some(true));
        let spilled = ev.get("spilled_bytes").and_then(Value::as_u64).unwrap_or(0);
        let raw = ev.get("raw_bytes").and_then(Value::as_u64).unwrap_or(0);
        let emitted = ev.get("emitted_bytes").and_then(Value::as_u64).unwrap_or(0);
        assert!(spilled > 9600, "{tool} spilled_bytes={spilled}");
        assert!(raw > emitted, "{tool} raw={raw} emitted={emitted}");
    }
    Ok(())
}

#[tokio::test]
async fn s9_run_checks_and_apply_edits_record_checks_failed_without_mcp_is_error() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let ws = tmp.path();
    fs::write(ws.join("a.txt"), "hello\n")?;

    let rc_stats = Arc::new(CallStats::default());
    let mut rc_args = Map::new();
    rc_args.insert(
        "commands".to_owned(),
        json!([
            {"name": "pass-cmd", "command": "echo ok"},
            {"name": "fail-cmd", "command": "exit 1"}
        ]),
    );
    let rc_res = scope_call_stats(Arc::clone(&rc_stats), run_checks(&rc_args, ws)).await;
    assert!(!rc_res.is_error, "run_checks keeps MCP is_error=false");
    let rc_ev = build_event(
        TelemetrySurface::Mcp,
        "run_checks",
        ws,
        5_000,
        2,
        100,
        u64::try_from(rc_res.text.len()).unwrap_or(0),
        &rc_res.text,
        rc_res.is_error,
        &rc_stats,
    );
    assert!(rc_ev.ok);
    assert_eq!(rc_ev.checks_failed, 1);

    let ae_stats = Arc::new(CallStats::default());
    let mut ae_args = Map::new();
    ae_args.insert(
        "edits".to_owned(),
        json!([{"path": "a.txt", "hunks": [{"target": "hello", "replacement": "world"}]}]),
    );
    ae_args.insert("verify".to_owned(), json!("exit 1"));
    let ae_res = scope_call_stats(Arc::clone(&ae_stats), run_apply_edits(&ae_args, ws)).await;
    assert!(
        !ae_res.is_error,
        "apply_edits without rollback keeps is_error=false"
    );
    let ae_ev = build_event(
        TelemetrySurface::Mcp,
        "apply_edits",
        ws,
        8_000,
        1,
        120,
        u64::try_from(ae_res.text.len()).unwrap_or(0),
        &ae_res.text,
        ae_res.is_error,
        &ae_stats,
    );
    assert!(ae_ev.ok);
    assert_eq!(ae_ev.checks_failed, 1);

    let summary = aggregate_events(
        &ReadEventsResult {
            events: vec![rc_ev, ae_ev],
            ..ReadEventsResult::default()
        },
        &TelemetryFilter::default(),
    );
    let rc_tool = summary
        .by_tool
        .iter()
        .find(|t| t.tool == "run_checks")
        .ok_or("missing run_checks summary")?;
    assert_eq!(rc_tool.checks_failed_total, 1);
    let md = format_summary_markdown(&summary, true, "/tmp/telem", &[], &[]);
    assert!(
        md.contains("Check Failures:** 2 failed check/verify runs"),
        "expected check failure count in summary markdown:\n{md}"
    );
    assert!(
        !md.contains("(tool calls succeeded)"),
        "summary must not falsely claim every counted tool call succeeded:\n{md}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn s10_saved_index_disk_cache_setting_enables_disk_catalog_and_env_overrides() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("alpha.rs"), "pub fn persistent_needle() {}\n")?;

    let cfg_dir = home.join(".gemini").join("cache").join("agy-fast");
    fs::create_dir_all(&cfg_dir)?;
    fs::set_permissions(&cfg_dir, fs::Permissions::from_mode(0o700))?;
    fs::write(cfg_dir.join("config.json"), r#"{"indexDiskCache": true}"#)?;

    // Explicit env=0 overrides saved config.
    let out_off = clean_bin_cmd(&home)
        .current_dir(&ws)
        .args(["--cli", "search", "--text", "persistent_needle"])
        .env("AGY_FAST_INDEX_DISK_CACHE", "0")
        .env("AGY_FAST_TELEMETRY", "0")
        .output()?;
    assert!(out_off.status.success());
    let index_dir = cfg_dir.join("index-cache");
    assert!(
        !index_dir.exists() || fs::read_dir(&index_dir)?.next().is_none(),
        "AGY_FAST_INDEX_DISK_CACHE=0 must override saved indexDiskCache=true"
    );

    // Without env override, saved indexDiskCache=true persists the disk index catalog.
    let out_on = clean_bin_cmd(&home)
        .current_dir(&ws)
        .args(["--cli", "search", "--text", "persistent_needle"])
        .env("AGY_FAST_TELEMETRY", "0")
        .output()?;
    assert!(out_on.status.success());
    let has_catalog = index_dir.is_dir() && fs::read_dir(&index_dir)?.next().is_some();
    assert!(
        has_catalog,
        "saved indexDiskCache=true should persist disk index catalog under {}",
        index_dir.display()
    );
    Ok(())
}

#[test]
fn s12_doctor_telemetry_reports_window_hours_and_24h_label() {
    let status = inspect_telemetry_status(1_800_000_000_000);
    assert_eq!(status.get("windowHours").and_then(Value::as_u64), Some(24));
}

#[test]
fn s13_test_runner_env_guards_telemetry_and_spill_without_cargo_manifest_dir() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("hello.rs"), "pub fn guard_check() {}\n")?;

    for (key, val) in [
        (
            "PYTEST_CURRENT_TEST",
            "tests/test_api.py::test_search (call)",
        ),
        ("NEXTEST_RUN_ID", "nextest-run-0001"),
        ("AGY_FAST_TEST_MODE", "1"),
    ] {
        let out = clean_bin_cmd(&home)
            .current_dir(&ws)
            .args(["--cli", "search", "--text", "guard_check"])
            .env(key, val)
            .output()?;
        assert!(
            out.status.success(),
            "cli search failed under {key}: {out:?}"
        );
    }

    let telem_dir = home
        .join(".gemini")
        .join("cache")
        .join("agy-fast")
        .join("telemetry");
    assert!(
        !telem_dir.exists(),
        "test runner env vars must prevent polluting home telemetry dir: {}",
        telem_dir.display()
    );

    let mut map = HashMap::new();
    map.insert("PYTEST_CURRENT_TEST".to_owned(), "test_x".to_owned());
    assert!(agy_fast::utils::env_flags::is_test_runner_env(Some(&map)));
    Ok(())
}

#[test]
fn suggest_merge_preserves_uncovered_tool_corrupted_args_warning() -> TestResult {
    let mut metrics = analyze_transcript_sessions(&[]);
    metrics.agy_corrupted_arg_calls = 3;
    metrics.agy_corrupted_arg_last_ms = Some(2 * 3_600_000);

    let doctor = json!({
        "toolLoading": { "effective": "lazy", "acpEagerRisk": true },
        "hostCompat": { "editsFormat": "string" }
    });

    // Without telemetry or with only string-mode-covered apply_edits corruption, string mode
    // keeps the benchmark recommendation informational.
    let info_recs =
        generate_tuning_recommendations_with_telemetry(Some(&metrics), Some(&doctor), None);
    let info_corrupted = info_recs
        .iter()
        .find(|r| r.id == "corrupted-host-args")
        .ok_or("expected informational corrupted-host-args")?;
    assert_eq!(info_corrupted.severity, "info");

    // When telemetry shows corruption on an uncovered tool (`batch_search`), even after a quiet
    // window, the merged recommendations must retain a `warn` targeting `batch_search`.
    let make_ev = |tool: &str,
                   hour: u64,
                   err: Option<&str>|
     -> Result<TelemetryEvent, serde_json::Error> {
        serde_json::from_value(json!({
            "v": TELEMETRY_SCHEMA_VERSION, "ts_ms": hour * 3_600_000, "surface": "mcp", "tool": tool, "ws": "ws:1",
            "total_us": 1000, "batch_size": 2, "ok": err.is_none(), "error_code": err,
        }))
    };
    let mut events = vec![
        make_ev("batch_search", 1, Some("corrupted_host_args"))?,
        make_ev("batch_search", 2, Some("corrupted_host_args"))?,
    ];
    for _ in 0..110 {
        events.push(make_ev("batch_search", 30, None)?);
    }
    let summary = aggregate_events(
        &ReadEventsResult {
            events,
            ..ReadEventsResult::default()
        },
        &TelemetryFilter::default(),
    );
    let warn_recs = generate_tuning_recommendations_with_telemetry(
        Some(&metrics),
        Some(&doctor),
        Some(&summary),
    );
    let corrupted = warn_recs
        .iter()
        .find(|r| r.id == "corrupted-host-args" || r.id == "telemetry-corrupted-host-args")
        .ok_or("expected uncovered-tool corrupted-args warning")?;
    assert_eq!(corrupted.severity, "warn", "{corrupted:?}");
    assert!(
        corrupted.command.contains("batch_search") && corrupted.rationale.contains("batch_search"),
        "expected batch_search guidance: {corrupted:?}"
    );
    Ok(())
}

#[test]
fn wire_clamp_preserves_spill_footer_for_escape_heavy_read_slices() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("ws");
    let spill_dir = home.join("spills");
    fs::create_dir_all(&ws)?;

    // Dense quotes and backslashes exceed both raw 9.6 KB (triggering spill) and JSON-encoded
    // 16 KB wire limit (triggering dispatcher wire clamp).
    let mut dense = String::new();
    let escapes = "\\\"".repeat(48);
    for i in 0..120 {
        let _ = writeln!(dense, "line_{i:03} = \"{escapes}\";");
    }
    fs::write(ws.join("escaped.txt"), &dense)?;

    let requests = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "audit-escape-wire", "version": "1.0"}
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "read_slices",
                "arguments": {
                    "cwd": ws.to_string_lossy(),
                    "lineRanges": ["escaped.txt:1-120"]
                }
            }
        }),
    ];
    let spill_str = spill_dir.to_string_lossy().into_owned();
    let resps = mcp_session(
        &home,
        &ws,
        &[("AGY_FAST_SPILL", "1"), ("AGY_FAST_SPILL_DIR", &spill_str)],
        &requests,
    )?;
    let resp = response_by_id(&resps, 2).ok_or("missing read_slices response")?;
    assert!(
        resp.to_string().len() <= 16_384,
        "MCP JSON response exceeded wire limit: {}",
        resp.to_string().len()
    );
    let text = resp
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .ok_or("missing response text")?;
    assert!(
        text.contains("[truncated for wire budget]"),
        "expected dispatcher wire clamp to fire on escape-heavy payload:\n{text}"
    );
    assert!(
        text.contains("Full output saved:") && text.contains("-read_slices-"),
        "wire clamp must preserve spill footer on escape-heavy output:\n{text}"
    );
    assert!(
        FenceTracker::scan(text).closing_fence().is_none(),
        "wire clamp must leave fences balanced"
    );

    // Direct clamp_text_to_wire_bytes check with open fence + capped footer.
    let fenced_capped = format!(
        "```json\n{}\n... [Output saved (capped at 2.00 MB of 3.00 MB): /tmp/spill-1-read_slices-abcdef123456.txt; inspect with read_file(StartLine, EndLine) or batch_search, and read omitted ranges from original source files]",
        "\"\\".repeat(800)
    );
    let clamped = clamp_text_to_wire_bytes(&fenced_capped, 1024, 64);
    assert!(json_string_encoded_len(&clamped) <= 1024 - 64);
    assert!(clamped.contains("Output saved (capped at 2.00 MB of 3.00 MB):"));
    assert!(FenceTracker::scan(&clamped).closing_fence().is_none());
    Ok(())
}

#[test]
fn spill_capped_footer_is_honest_and_rotation_isolates_tools() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let spill_dir = home.join("spills");
    fs::create_dir_all(&spill_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&spill_dir, fs::Permissions::from_mode(0o700))?;
    }
    let env = HashMap::from([
        ("HOME".to_owned(), home.to_string_lossy().into_owned()),
        (
            "USERPROFILE".to_owned(),
            home.to_string_lossy().into_owned(),
        ),
        ("AGY_FAST_SPILL".to_owned(), "1".to_owned()),
        (
            "AGY_FAST_SPILL_DIR".to_owned(),
            spill_dir.to_string_lossy().into_owned(),
        ),
    ]);

    // Capped write_spill_file reports capped status instead of "Full output saved".
    let capped_written = write_spill_file(
        SpillToolName::ReadSlices,
        &"a".repeat(8192),
        Some(&env),
        Some(2048),
    )
    .ok_or("expected capped write_spill_file")?;
    assert!(capped_written.capped);
    assert!(!capped_written.footer.contains("Full output saved:"));
    assert!(
        capped_written.footer.contains("Output saved (capped at ")
            && capped_written.footer.contains("original source files"),
        "unexpected capped footer: {}",
        capped_written.footer
    );

    // Capped reserve_spill (> 2 MiB) reserves exact footer width and commits honest capped footer.
    let huge = "z".repeat(SPILL_MAX_FILE_BYTES + 4096);
    let mut res = reserve_spill(&ReserveSpillOptions {
        tool: SpillToolName::ReadSlices,
        raw_content: &huge,
        total_max_chars: 9600,
        total_max_bytes: 9600,
        available_body_chars: 9000,
        available_body_bytes: 9000,
        min_body_chars: None,
        min_body_bytes: None,
        max_footer_share: None,
        env: Some(&env),
        now_ms: Some(1_800_000_000_000),
    })
    .ok_or("expected huge spill reservation")?;
    let stats = Arc::new(CallStats::default());
    let footer = {
        let _guard = agy_fast::utils::telemetry::SyncCallStatsGuard::enter(Arc::clone(&stats));
        res.commit().ok_or("expected huge spill commit")?
    };
    assert!(!footer.contains("Full output saved:"));
    assert!(footer.contains("Output saved (capped at "));
    assert_eq!(footer.len(), res.footer_bytes);

    // Telemetry wire_clamped is recorded by the spill commit itself, not text matching.
    let ev = build_event(
        TelemetrySurface::Mcp,
        "read_slices",
        &home,
        1000,
        1,
        100,
        u64::try_from(footer.len()).unwrap_or(0),
        &footer,
        false,
        &stats,
    );
    assert!(ev.wire_clamped);

    // Cross-tool rotation isolation: high-volume read_slices/quick_outline spills must not evict
    // unexpired batch_search spill files.
    let isolated_dir = home.join("spills-isolated");
    fs::create_dir_all(&isolated_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&isolated_dir, fs::Permissions::from_mode(0o700))?;
    }
    let mut iso_env = env;
    iso_env.insert(
        "AGY_FAST_SPILL_DIR".to_owned(),
        isolated_dir.to_string_lossy().into_owned(),
    );
    let mut batch_files = Vec::new();
    for i in 0..SPILL_MAX_FILES {
        let written = write_spill_file(
            SpillToolName::BatchSearch,
            &format!("batch search payload {i}"),
            Some(&iso_env),
            None,
        )
        .ok_or("expected batch_search spill")?;
        batch_files.push(written.file_path);
    }
    for i in 0..(SPILL_MAX_FILES + 5) {
        let _ = write_spill_file(
            SpillToolName::ReadSlices,
            &format!("read_slices payload {i}"),
            Some(&iso_env),
            None,
        )
        .ok_or("expected read_slices spill")?;
        let _ = write_spill_file(
            SpillToolName::QuickOutline,
            &format!("quick_outline payload {i}"),
            Some(&iso_env),
            None,
        )
        .ok_or("expected quick_outline spill")?;
    }
    for path in &batch_files {
        assert!(
            path.is_file(),
            "batch_search spill must survive read_slices/quick_outline rotation: {}",
            path.display()
        );
    }
    let count_for = |tool: &str| -> std::io::Result<usize> {
        Ok(fs::read_dir(&isolated_dir)?
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .contains(&format!("-{tool}-"))
            })
            .count())
    };
    assert_eq!(count_for("batch_search")?, SPILL_MAX_FILES);
    assert_eq!(count_for("read_slices")?, SPILL_MAX_FILES);
    assert_eq!(count_for("quick_outline")?, SPILL_MAX_FILES);
    Ok(())
}

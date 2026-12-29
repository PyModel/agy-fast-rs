use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use agy_fast::utils::spill::SPILL_MAX_FILE_BYTES;
use agy_fast::utils::telemetry::ACTIVE_SEGMENT_NAME;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

fn isolated_cmd(home: &Path, ws: &Path, spill_dir: &Path, telem_dir: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(ws)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_SPILL", "1")
        .env("AGY_FAST_SPILL_DIR", spill_dir)
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_TELEMETRY_DIR", telem_dir);
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_CACHE_DIR",
        "AGY_FAST_STABLE_PREFIX_ONLY",
        "AGY_FAST_SWARM_RULES",
        "ANTIGRAVITY_APP_DATA_DIR",
        "ANTIGRAVITY_LS_VERSION",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn read_ndjson_events(telem_dir: &Path) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let raw = fs::read_to_string(telem_dir.join(ACTIVE_SEGMENT_NAME))?;
    let mut events = Vec::new();
    for line in raw.lines() {
        events.push(serde_json::from_str::<Value>(line)?);
    }
    Ok(events)
}

fn find_spill_size_for_tool(
    spill_dir: &Path,
    tool: &str,
) -> Result<u64, Box<dyn std::error::Error>> {
    let marker = format!("-{tool}-");
    let mut matches = Vec::new();
    for entry in fs::read_dir(spill_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains(&marker) {
            matches.push(entry.metadata()?.len());
        }
    }
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one spill file for {tool}, found {matches:?}"
    );
    matches
        .into_iter()
        .next()
        .ok_or_else(|| format!("missing spill file for {tool}").into())
}

#[test]
fn capped_spill_records_actual_written_bytes_for_read_slices_and_run_checks() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("ws");
    let spill_dir = home.join("spills");
    let telem_dir = home.join("telemetry");
    fs::create_dir_all(&ws)?;

    // Exceed SPILL_MAX_FILE_BYTES (2 MiB) while staying well below read_slices' 10 MiB file cap.
    let mut big = String::with_capacity(SPILL_MAX_FILE_BYTES + 400_000);
    let mut line_idx = 0usize;
    while big.len() <= SPILL_MAX_FILE_BYTES + 256 * 1024 {
        let _ = writeln!(
            big,
            "pub fn capped_spill_symbol_{line_idx:05}(value: usize) -> usize {{ value.wrapping_add({line_idx}) }}"
        );
        line_idx += 1;
    }
    fs::write(ws.join("big.rs"), &big)?;

    let check_cmd = if cfg!(windows) {
        "type big.rs"
    } else {
        "cat big.rs"
    };
    let requests = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "accounting-test", "version": "1.0" }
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
                    "lineRanges": [format!("big.rs:1-{line_idx}")]
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "run_checks",
                "arguments": {
                    "cwd": ws.to_string_lossy(),
                    // Each command's captured output is folded around 1 MiB, so 3 commands
                    // push the combined spill payload past SPILL_MAX_FILE_BYTES (2 MiB).
                    "commands": [
                        { "name": "dump1", "command": check_cmd },
                        { "name": "dump2", "command": check_cmd },
                        { "name": "dump3", "command": check_cmd }
                    ]
                }
            }
        }),
    ];

    let mut child = isolated_cmd(&home, &ws, &spill_dir, &telem_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_busy_retry()?;
    if let Some(mut stdin) = child.stdin.take() {
        for req in &requests {
            writeln!(stdin, "{}", serde_json::to_string(req)?)?;
        }
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "mcp session failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout)?;
    let responses: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<Vec<_>, _>>()?;

    for (id, tool) in [(2u64, "read_slices"), (3u64, "run_checks")] {
        let resp = responses
            .iter()
            .find(|v| v.get("id").and_then(Value::as_u64) == Some(id))
            .ok_or_else(|| format!("missing MCP response for {tool}"))?;
        assert_ne!(
            resp.pointer("/result/isError").and_then(Value::as_bool),
            Some(true),
            "{tool} returned MCP error: {resp}"
        );
        let text = resp
            .pointer("/result/content/0/text")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("missing text for {tool}"))?;
        assert!(
            text.contains("Output saved (capped at"),
            "expected capped spill footer for {tool}, got: {text}"
        );
    }

    let max_spill = u64::try_from(SPILL_MAX_FILE_BYTES)?;
    let raw_file_len = u64::try_from(big.len())?;
    let events = read_ndjson_events(&telem_dir)?;
    for tool in ["read_slices", "run_checks"] {
        let ev = events
            .iter()
            .find(|v| v.get("tool").and_then(Value::as_str) == Some(tool))
            .ok_or_else(|| format!("missing telemetry event for {tool}: {events:?}"))?;
        let disk_len = find_spill_size_for_tool(&spill_dir, tool)?;
        let spilled = ev
            .get("spilled_bytes")
            .and_then(Value::as_u64)
            .ok_or("missing spilled_bytes")?;
        let raw = ev
            .get("raw_bytes")
            .and_then(Value::as_u64)
            .ok_or("missing raw_bytes")?;
        assert_eq!(
            ev.get("wire_clamped").and_then(Value::as_bool),
            Some(true),
            "{tool} must record wire_clamped=true"
        );
        assert!(
            disk_len <= max_spill,
            "{tool} spill file exceeded cap: {disk_len} > {max_spill}"
        );
        assert_eq!(
            spilled, disk_len,
            "{tool} spilled_bytes must match actual written spill size"
        );
        assert!(
            raw >= raw_file_len,
            "{tool} raw_bytes must retain full pre-truncation size: raw={raw}, file={raw_file_len}"
        );
        assert!(
            spilled < raw,
            "{tool} spilled_bytes must stay below uncapped raw_bytes: spilled={spilled}, raw={raw}"
        );
    }
    Ok(())
}

#[test]
fn out_of_bounds_only_read_slices_records_zero_tokens_saved_without_file_credit() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("ws");
    let spill_dir = home.join("spills");
    let telem_dir = home.join("telemetry");
    fs::create_dir_all(&ws)?;

    let mut src = String::new();
    for i in 0..120 {
        let _ = writeln!(
            src,
            "pub fn sample_fn_{i}(input: usize) -> usize {{\n    let next = input.wrapping_add({i});\n    next.wrapping_mul(3)\n}}"
        );
    }
    fs::write(ws.join("multi.rs"), &src)?;
    let file_len = u64::try_from(src.len())?;

    let oob_out = isolated_cmd(&home, &ws, &spill_dir, &telem_dir)
        .args(["--cli", "slice", "multi.rs:9999-10000"])
        .output_busy_retry()?;
    assert!(
        oob_out.status.success(),
        "out-of-bounds slice must remain non-error: {}",
        String::from_utf8_lossy(&oob_out.stderr)
    );
    let oob_stdout = String::from_utf8(oob_out.stdout)?;
    assert!(
        oob_stdout.contains("out of bounds"),
        "expected out-of-bounds message: {oob_stdout}"
    );

    let valid_out = isolated_cmd(&home, &ws, &spill_dir, &telem_dir)
        .args(["--cli", "slice", "multi.rs:1-2"])
        .output_busy_retry()?;
    assert!(
        valid_out.status.success(),
        "in-bounds slice failed: {}",
        String::from_utf8_lossy(&valid_out.stderr)
    );

    let mixed_out = isolated_cmd(&home, &ws, &spill_dir, &telem_dir)
        .args(["--cli", "slice", "multi.rs:9999-10000,1-2"])
        .output_busy_retry()?;
    assert!(
        mixed_out.status.success(),
        "mixed slice failed: {}",
        String::from_utf8_lossy(&mixed_out.stderr)
    );

    let events = read_ndjson_events(&telem_dir)?;
    assert_eq!(events.len(), 3, "expected 3 slice telemetry events");

    let oob_ev = &events[0];
    assert_eq!(oob_ev.get("ok").and_then(Value::as_bool), Some(true));
    assert_eq!(
        oob_ev
            .get("tokens_saved")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        0,
        "out-of-bounds-only slice must record tokens_saved=0: {oob_ev}"
    );
    let oob_raw = oob_ev
        .get("raw_bytes")
        .and_then(Value::as_u64)
        .ok_or("missing oob raw_bytes")?;
    let oob_emitted = oob_ev
        .get("emitted_bytes")
        .and_then(Value::as_u64)
        .ok_or("missing oob emitted_bytes")?;
    assert_eq!(
        oob_raw, oob_emitted,
        "out-of-bounds-only slice must not credit file bytes: {oob_ev}"
    );
    assert!(
        oob_raw < file_len,
        "out-of-bounds-only raw_bytes={oob_raw} must be smaller than file_len={file_len}"
    );

    for (label, ev) in [("in-bounds", &events[1]), ("mixed", &events[2])] {
        assert_eq!(ev.get("ok").and_then(Value::as_bool), Some(true));
        let raw = ev
            .get("raw_bytes")
            .and_then(Value::as_u64)
            .ok_or("missing raw_bytes")?;
        let saved = ev
            .get("tokens_saved")
            .and_then(Value::as_u64)
            .ok_or("missing tokens_saved")?;
        assert!(
            raw >= file_len,
            "{label} slice must retain full-file raw_bytes: raw={raw}, file_len={file_len}"
        );
        assert!(
            saved > 0,
            "{label} slice must yield positive tokens_saved: {ev}"
        );
    }
    Ok(())
}

fn cli_event(
    tool: &str,
    args: &Value,
    spill: bool,
) -> Result<(std::process::Output, Value), Box<dyn std::error::Error>> {
    cli_event_with_source(tool, args, spill, "fn hello() {}\n")
}

fn cli_event_with_source(
    tool: &str,
    args: &Value,
    spill: bool,
    source: &str,
) -> Result<(std::process::Output, Value), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("ws");
    let telem_dir = home.join("telemetry");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("tiny.rs"), source)?;
    let out = isolated_cmd(&home, &ws, &home.join("spill"), &telem_dir)
        .env("AGY_FAST_SPILL", if spill { "1" } else { "0" })
        .args(["--cli", tool, "--json", &args.to_string()])
        .output_busy_retry()?;
    let mut events = read_ndjson_events(&telem_dir)?;
    assert_eq!(events.len(), 1);
    let event = events.pop().ok_or("missing telemetry event")?;
    if spill && tool == "search" {
        let on_disk = find_spill_size_for_tool(&home.join("spill"), "batch_search")?;
        assert_eq!(event["spilled_bytes"], on_disk);
    }
    Ok((out, event))
}

#[test]
fn validation_diagnostic_ignores_multiline_query_headings() -> TestResult {
    let pattern = "first\nERROR: fixture";
    let args = json!({"queries":[{"type":"regex","pattern":pattern,"path":42}]});
    let (out, event) = cli_event("search", &args, false)?;
    assert!(!out.status.success());
    let text = String::from_utf8(out.stdout)?;
    assert!(text.contains(pattern) && text.contains("Query 'path' must be a string path"));
    assert_eq!(event["error_code"], "protocol_error");
    assert_eq!(
        event["error_summary"],
        "ERROR: Query 'path' must be a string path"
    );
    Ok(())
}

#[test]
fn runtime_diagnostic_excludes_rejected_regex_text() -> TestResult {
    let invalid = json!({"type":"regex","pattern":"fixture_unclosed("});
    let rejected = json!({"type":"regex","pattern":"fixture","path":42});
    for queries in [json!([invalid]), json!([rejected, invalid])] {
        let (out, event) = cli_event("search", &json!({"queries":queries}), false)?;
        assert!(!out.status.success());
        assert!(String::from_utf8(out.stdout)?.contains("Invalid regex"));
        assert_eq!(event["error_code"], "tool_error");
        assert_eq!(event["error_summary"], "ERROR: Invalid regex");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn check_diagnostic_names_the_command_that_timed_out() -> TestResult {
    let args = json!({"commands":[
        {"name":"lint","command":"exit 1"},
        {"name":"tests","command":"sleep 5","timeoutSec":1}
    ]});
    let (out, event) = cli_event("check", &args, false)?;
    assert!(!out.status.success());
    assert_eq!(event["error_code"], "timeout");
    let summary = event["error_summary"]
        .as_str()
        .ok_or("missing failure summary")?;
    assert!(
        summary.contains("[TIMEOUT] tests") && !summary.contains("lint"),
        "{summary}"
    );
    Ok(())
}

#[test]
fn truncated_out_of_bounds_messages_never_earn_savings() -> TestResult {
    for spill in [false, true] {
        for include_line in [false, true] {
            let mut ranges = vec![[999, 1000]; 80];
            if include_line {
                ranges.insert(0, [1, 1]);
            }
            let args = json!({"slices":[{"path":"tiny.rs","ranges":ranges}],"maxChars":if spill { 2000 } else { 1000 }});
            let (out, event) = cli_event("slice", &args, spill)?;
            assert!(out.status.success(), "{out:?}");
            assert!(String::from_utf8(out.stdout)?.contains("out of bounds"));
            assert_eq!(event["ok"], true);
            assert_eq!(event["wire_clamped"], true);
            assert_eq!(event["spilled_bytes"].as_u64().unwrap_or(0) > 0, spill);
            assert_eq!(event["tokens_saved"].as_u64().unwrap_or(0), 0, "{event}");
            assert_eq!(event["raw_bytes"], event["emitted_bytes"], "{event}");
        }
    }
    Ok(())
}

#[test]
fn truncated_symbol_diagnostics_never_earn_savings() -> TestResult {
    for spill in [false, true] {
        let mut names = vec![String::from("hello")];
        names.extend((0..80).map(|i| format!("missing_{i}")));
        let args = json!({
            "symbols": [{"path":"tiny.rs","names":names}],
            "maxChars": if spill { 2000 } else { 1000 }
        });
        let (out, event) = cli_event("slice", &args, spill)?;
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout)?;
        assert!(
            text.contains("fn hello()") && text.contains("NOT FOUND"),
            "{text}"
        );
        assert_eq!(event["ok"], true);
        assert_eq!(event["wire_clamped"], true);
        assert_eq!(event["spilled_bytes"].as_u64().unwrap_or(0) > 0, spill);
        assert_eq!(event["tokens_saved"].as_u64().unwrap_or(0), 0, "{event}");
        assert_eq!(event["raw_bytes"], event["emitted_bytes"], "{event}");
    }
    Ok(())
}

#[test]
fn mixed_symbol_savings_count_each_rendered_span_once() -> TestResult {
    let mut names: Vec<_> = (0..40).map(|i| format!("method_{i}")).collect();
    let mut source = String::new();
    for name in &names {
        writeln!(source, "fn {name}() {{}}")?;
    }
    let valid = json!({"symbols":[{"path":"tiny.rs","names":names}],"maxChars":20000});
    let (full, _) = cli_event_with_source("slice", &valid, false, &source)?;
    assert!(full.status.success());
    let spans = String::from_utf8(full.stdout)?;
    assert!(spans.contains("fn method_39()"));
    let expected = u64::try_from(spans.trim_end().len())?;

    names.insert(0, String::from("missing"));
    names.push(String::from("method_0"));
    let mixed = json!({"symbols":[{"path":"tiny.rs","names":names}],"maxChars":1000});
    let (out, event) = cli_event_with_source("slice", &mixed, false, &source)?;
    assert!(out.status.success());
    assert!(String::from_utf8(out.stdout)?.contains("NOT FOUND"));
    assert_eq!(event["wire_clamped"], true);
    assert_eq!(event["raw_bytes"], expected, "{event}");
    assert!(event["tokens_saved"].as_u64().unwrap_or(0) > 0, "{event}");
    Ok(())
}

#[test]
fn truncated_search_rejections_never_earn_savings() -> TestResult {
    let queries = json!([
        {"type":"text","pattern":"absent","path":"tiny.rs"},
        {"type":"text","pattern":"x".repeat(4000),"path":42}
    ]);
    let mut events = Vec::new();
    for (spill, limit) in [(false, 500), (true, 2000)] {
        let args = json!({"queries":queries,"maxChars":limit});
        let (out, event) = cli_event("search", &args, spill)?;
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8(out.stdout)?.contains("(no matches)"));
        assert_eq!(event["ok"], true);
        assert_eq!(event["wire_clamped"], true);
        assert_eq!(event["spilled_bytes"].as_u64().unwrap_or(0) > 0, spill);
        events.push(event);
    }
    assert!(
        events
            .iter()
            .all(|event| event["raw_bytes"] == event["emitted_bytes"]
                && event["tokens_saved"].as_u64().unwrap_or(0) == 0),
        "{events:?}"
    );
    Ok(())
}

#[test]
fn mixed_search_credits_only_answered_queries_and_their_separator() -> TestResult {
    let mut source = String::new();
    for i in 0..80 {
        writeln!(source, "pub fn needle_{i}() {{ /* useful content */ }}")?;
    }
    let hits = json!({"type":"text","pattern":"needle","path":"tiny.rs","maxResults":100});
    let empty = json!({"type":"text","pattern":"absent","path":"tiny.rs"});
    let valid = json!({"queries":[hits, empty],"maxChars":20000});
    let (out, _) = cli_event_with_source("search", &valid, false, &source)?;
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout)?;
    assert!(text.contains("needle_79") && text.contains("(no matches)"));
    let expected = u64::try_from(text.trim_end().len())?;

    let failed = json!({"type":"text","pattern":"x".repeat(4000),"path":"missing.rs"});
    for (spill, limit) in [(false, 500), (true, 2000)] {
        // With the default result limit only the spill has text for all 80 hits.
        let mut args = json!({"queries":[hits, empty, failed],"maxChars":limit});
        if spill {
            args["queries"][0]["maxResults"] = Value::Null;
        }
        let (out, event) = cli_event_with_source("search", &args, spill, &source)?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(event["wire_clamped"], true);
        assert_eq!(event["round_trips_saved"], 1);
        assert_eq!(event["raw_bytes"], expected, "{event}");
        assert!(event["tokens_saved"].as_u64().unwrap_or(0) > 0, "{event}");
    }
    Ok(())
}

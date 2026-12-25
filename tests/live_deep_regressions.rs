//! Regression tests for live telemetry and reliability batch `B-live-deep-20261224-1855`.

#![forbid(unsafe_code)]

use std::fs::{self, FileTimes};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use agy_fast::phase2::dashboard::{
    DashboardDataSources, DashboardServer, DashboardServerConfig, DashboardTimeWindow,
};
use agy_fast::phase2::installer::bundle::sync_staged_dir_in_place_atomically;
use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::utils::rules_profile::render_compact_plugin_rules;
use agy_fast::utils::telemetry::{CallStats, TelemetrySurface, build_event, scope_call_stats};
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const REPO_ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn agy_cmd(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"));
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("GEMINI_HOME", home.join(".gemini"))
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_TELEMETRY_DIR", home.join("telemetry"))
        .env_remove("AGY_FAST_CACHE_DIR")
        .env_remove("AGY_FAST_ROUTING_REMINDERS")
        .env_remove("AGY_FAST_SPILL")
        .env_remove("AGY_FAST_SPILL_DIR");
    cmd
}

fn read_telemetry_events(home: &Path) -> Vec<Value> {
    let path = home.join("telemetry").join("events.jsonl");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn run_hook(
    home: &Path,
    subcommand: &str,
    stdin: &[u8],
) -> Result<String, Box<dyn std::error::Error>> {
    let mut child = agy_cmd(home)
        .arg(subcommand)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut pipe) = child.stdin.take() {
        match pipe.write_all(stdin) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => {}
            Err(err) => return Err(err.into()),
        }
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "{subcommand} exited non-zero: {:?}",
        out.status
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[tokio::test]
async fn s1_default_and_compact_rules_specify_json_string_edits_and_slices() -> TestResult {
    let default_rules = fs::read_to_string(Path::new(REPO_ROOT).join("rules/AGENTS.md"))?;
    let compact_rules = render_compact_plugin_rules();

    for (label, text) in [("default", &default_rules), ("compact", &compact_rules)] {
        assert!(
            !text.contains("apply_edits {edits: [{"),
            "{label} rules must not instruct native array edits: {text}"
        );
        assert!(
            text.contains("JSON array string"),
            "{label} rules must instruct JSON array string for edits: {text}"
        );
        assert!(
            text.contains("lineRanges") && text.contains("slices"),
            "{label} rules must guide safe read_slices arguments: {text}"
        );
        assert!(
            text.contains(r#"{\"path\",\"create\"}"#),
            "{label} rules must show that `create` belongs inside an edit object: {text}"
        );
    }

    // Verify apply_edits accepts the documented JSON array string format cleanly.
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("a.txt"), "hello world\n")?;
    let mut args = Map::new();
    args.insert(
        "edits".to_owned(),
        Value::String(
            json!([{"path": "a.txt", "hunks": [{"target": "hello", "replacement": "hi"}]}])
                .to_string(),
        ),
    );
    let res = run_apply_edits(&args, tmp.path()).await;
    assert!(!res.is_error, "{}", res.text);
    assert_eq!(fs::read_to_string(tmp.path().join("a.txt"))?, "hi world\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s3_single_query_batch_search_reports_zero_concurrency_saved_us() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let body = "alpha beta gamma delta epsilon\n".repeat(400);
    // > 128 files forces multiple FILES_PER_BATCH (64) scan workers inside one single query.
    for i in 0..160u32 {
        fs::write(tmp.path().join(format!("f_{i:03}.txt")), &body)?;
    }

    let stats = Arc::new(CallStats::default());
    let mut args = Map::new();
    args.insert(
        "queries".to_owned(),
        json!([{"type": "regex", "pattern": "alpha [a-z]+ gamma"}]),
    );
    let started = Instant::now();
    let res = scope_call_stats(Arc::clone(&stats), run_batch_search(&args, tmp.path())).await;
    let total_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let ev = build_event(
        TelemetrySurface::Mcp,
        "batch_search",
        tmp.path(),
        total_us,
        1,
        64,
        u64::try_from(res.text.len()).unwrap_or(0),
        &res.text,
        res.is_error,
        &stats,
    );
    assert!(!res.is_error, "{}", res.text);
    assert_eq!(
        ev.concurrency_saved_us, 0,
        "single-query batch_search must report 0 concurrency_saved_us: {ev:?}"
    );
    Ok(())
}

#[test]
fn s4_session_start_and_routing_hook_handle_350k_turn0_payload_and_log_typed_errors() -> TestResult
{
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("Cargo.toml"), "[package]\nname = \"demo\"\n")?;

    // 1. Valid 350 KiB Turn-0 payload (> old 256 KiB cap) succeeds for session-start.
    let big_prompt = "P".repeat(350 * 1024);
    let ss_payload = json!({
        "cwd": ws.to_string_lossy(),
        "workspacePaths": [ws.to_string_lossy()],
        "prompt": big_prompt,
    })
    .to_string();
    assert!(ss_payload.len() > 256 * 1024);
    let ss_out = run_hook(&home, "session-start", ss_payload.as_bytes())?;
    let ss_json: Value = serde_json::from_str(ss_out.trim())?;
    assert!(
        ss_json.get("injectSteps").is_some(),
        "350 KiB SessionStart must inject snapshot: {ss_out}"
    );

    // 2. Valid 350 KiB PostToolUse + PreInvocation payloads succeed for routing-hook.
    let conv_id = "c0ffee00-0000-4000-8000-000000000042";
    let post_payload = json!({
        "hookEventName": "PostToolUse",
        "conversationId": conv_id,
        "cwd": ws.to_string_lossy(),
        "prompt": "Q".repeat(350 * 1024),
        "toolCall": {
            "name": "run_command",
            "args": {"CommandLine": "rg -n demo Cargo.toml"}
        }
    })
    .to_string();
    for _ in 0..3 {
        let out = run_hook(&home, "routing-hook", post_payload.as_bytes())?;
        assert_eq!(out.trim(), "{}");
    }
    let pre_payload = json!({
        "hookEventName": "PreInvocation",
        "conversationId": conv_id,
        "cwd": ws.to_string_lossy(),
        "prompt": "R".repeat(350 * 1024),
    })
    .to_string();
    let pre_out = run_hook(&home, "routing-hook", pre_payload.as_bytes())?;
    let pre_json: Value = serde_json::from_str(pre_out.trim())?;
    assert!(
        pre_json.get("injectSteps").is_some(),
        "350 KiB routing-hook must record markers and inject reminder: {pre_out}"
    );

    // 3. Invalid JSON logs typed invalid_json error_code and non-empty summary for both hooks.
    let err_home = tmp.path().join("err_home");
    fs::create_dir_all(&err_home)?;
    assert_eq!(run_hook(&err_home, "session-start", b"{bad")?.trim(), "{}");
    assert_eq!(run_hook(&err_home, "routing-hook", b"{bad")?.trim(), "{}");

    // 4. Over-cap (> 4 MiB) payload logs typed stdin_truncated for both hooks.
    let over_cap = format!("{{\"prompt\":\"{}\"}}", "Z".repeat(4 * 1024 * 1024 + 64));
    assert_eq!(
        run_hook(&err_home, "session-start", over_cap.as_bytes())?.trim(),
        "{}"
    );
    assert_eq!(
        run_hook(&err_home, "routing-hook", over_cap.as_bytes())?.trim(),
        "{}"
    );

    let events = read_telemetry_events(&err_home);
    assert_eq!(
        events.len(),
        4,
        "expected 4 hook failure events: {events:?}"
    );
    assert_eq!(events[0]["tool"], "session_start");
    assert_eq!(events[0]["error_code"], "invalid_json");
    assert!(
        events[0]["error_summary"]
            .as_str()
            .is_some_and(|s| s.contains("4 bytes")),
        "{:?}",
        events[0]
    );
    assert_eq!(events[1]["tool"], "routing_hook");
    assert_eq!(events[1]["error_code"], "invalid_json");
    assert_eq!(events[2]["tool"], "session_start");
    assert_eq!(events[2]["error_code"], "stdin_truncated");
    assert_eq!(events[3]["tool"], "routing_hook");
    assert_eq!(events[3]["error_code"], "stdin_truncated");
    Ok(())
}

#[test]
fn s5_dashboard_sse_emits_compact_versions_and_client_subscribes() -> TestResult {
    let app_js =
        fs::read_to_string(Path::new(REPO_ROOT).join("src/phase2/dashboard/assets/app.js"))?;
    assert!(
        app_js.contains("\"versions\"") && app_js.contains("visibilitychange"),
        "dashboard app.js must listen for SSE versions and visibilitychange"
    );

    let brain_root = tempfile::tempdir()?;
    let tx_dir = brain_root.path().join("sess-1");
    fs::create_dir_all(&tx_dir)?;
    let tx_path = tx_dir.join("transcript.jsonl");
    fs::write(
        &tx_path,
        format!(
            "{}\n",
            json!({
                "step_index": 0,
                "type": "PLANNER_RESPONSE",
                "model": "gemini-pro",
                "created_at": "2026-12-24T12:00:00Z",
                "input_tokens": 500,
                "cache_read_tokens": 100,
                "output_tokens": 50
            })
        ),
    )?;

    let mut server = DashboardServer::start(DashboardServerConfig {
        port: Some(0),
        initial_window: DashboardTimeWindow::default(),
        sources: DashboardDataSources {
            telemetry_sources: Some(Vec::new()),
            transcript_roots: Some(vec![brain_root.path().to_path_buf()]),
            telemetry_enabled: Some(true),
        },
        poll_interval_ms: 20,
    })?;

    let mut stream = TcpStream::connect(server.addr())?;
    stream.set_read_timeout(Some(Duration::from_secs(4)))?;
    let req = format!(
        "GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAccept: text/event-stream\r\n\r\n",
        server.addr().port()
    );
    stream.write_all(req.as_bytes())?;
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line == "\r\n" || line == "\n" {
            break;
        }
    }

    // Read initial versions event, then wait for ready + transcript tick without ever seeing event: snapshot.
    let mut saw_versions = 0usize;
    let mut saw_ready = false;
    let mut last_trv = 0u64;
    let mut cur_event = String::new();
    let mut appended = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(ev) = trimmed.strip_prefix("event: ") {
            assert_ne!(ev, "snapshot", "SSE must not push full snapshot bodies");
            cur_event = ev.to_owned();
        } else if let Some(data) = trimmed.strip_prefix("data: ")
            && cur_event == "versions"
        {
            assert!(
                data.len() < 256,
                "versions tick too large: {} B",
                data.len()
            );
            let parsed: Value = serde_json::from_str(data)?;
            saw_versions += 1;
            let trv = parsed["transcriptVersion"].as_u64().unwrap_or(0);
            if parsed["transcriptReady"].as_bool() == Some(true) {
                saw_ready = true;
                if !appended {
                    appended = true;
                    last_trv = trv;
                    let mut f = fs::OpenOptions::new().append(true).open(&tx_path)?;
                    writeln!(
                        f,
                        "{}",
                        json!({
                            "step_index": 1,
                            "type": "PLANNER_RESPONSE",
                            "model": "gemini-pro",
                            "created_at": "2026-12-24T12:01:00Z",
                            "input_tokens": 600,
                            "cache_read_tokens": 200,
                            "output_tokens": 60
                        })
                    )?;
                } else if trv > last_trv {
                    break;
                }
            }
        }
    }
    assert!(
        saw_versions >= 2 && saw_ready,
        "expected ready + transcript update versions ticks"
    );
    server.shutdown();
    Ok(())
}

#[cfg(unix)]
#[test]
fn s6_mcp_server_exits_promptly_on_sigterm_with_open_stdin() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"))
        .env("HOME", tmp.path())
        .env("USERPROFILE", tmp.path())
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let mut stdin = child.stdin.take().ok_or("missing stdin")?;
    let stdout = child.stdout.take().ok_or("missing stdout")?;
    let mut reader = BufReader::new(stdout);

    // Complete initialize handshake so the server is live and blocked on stdin read(0).
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "sigterm-test", "version": "1.0"}
        }
    });
    writeln!(stdin, "{init}")?;
    stdin.flush()?;
    let mut reply = String::new();
    reader.read_line(&mut reply)?;
    assert!(
        reply.contains("\"result\""),
        "expected initialize reply: {reply}"
    );

    // Keep stdin OPEN while sending SIGTERM; pre-fix hung ~2,003 ms waiting on stdin thread.
    let pid = child.id().to_string();
    let started = Instant::now();
    let kill_status = Command::new("kill").args(["-TERM", &pid]).status()?;
    assert!(kill_status.success(), "kill -TERM failed");
    let status = child.wait()?;
    let elapsed = started.elapsed();
    drop(stdin);

    assert!(
        status.success(),
        "expected clean exit 0 on SIGTERM, got {status:?}"
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "MCP server hung {elapsed:?} on SIGTERM with open stdin (expected < 500 ms)"
    );
    Ok(())
}

/// A host can stop reading replies before it stops the server. The full pipe must not block the exit.
#[cfg(unix)]
#[test]
fn s6_sigterm_exits_while_the_host_does_not_read_replies() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut child = agy_cmd(tmp.path())
        .env("AGY_FAST_TELEMETRY", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("missing stdin")?;
    let mut stdout = child.stdout.take().ok_or("missing stdout")?;
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": {"name": "stalled-host", "version": "1.0"}
        }})
    )?;
    for id in 2..200 {
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/list"})
        )?;
    }
    stdin.flush()?;
    // One byte shows that replies flow. The rest is far more than a pipe holds.
    std::io::Read::read_exact(&mut stdout, &mut [0_u8; 1])?;
    std::thread::sleep(Duration::from_millis(500));

    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    assert!(status.success(), "kill -TERM failed");
    let deadline = Instant::now() + Duration::from_secs(5);
    let exit = loop {
        if let Some(exit) = child.try_wait()? {
            break Some(exit);
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(
        exit.is_some_and(|exit| exit.success()),
        "SIGTERM must stop a server whose replies nobody reads: {exit:?}"
    );
    Ok(())
}

/// Starts a guarded edit of `files` files, sends SIGTERM once `reached(workspace)` is true, and
/// checks that the server stops soon, restores every file and never lets verify finish.
#[cfg(unix)]
fn assert_guarded_edit_is_undone_on_sigterm(
    files: usize,
    verify: &str,
    reached: impl Fn(&Path) -> bool,
) -> TestResult {
    let tmp = tempfile::tempdir()?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    let old = "old\n".repeat(50_000);
    let mut edits = Vec::new();
    for i in 0..files {
        fs::write(ws.join(format!("f{i}.txt")), &old)?;
        edits.push(json!({
            "path": format!("f{i}.txt"),
            "hunks": [{"target": "old\n", "replacement": "new\n", "replaceAll": true}]
        }));
    }

    let mut child = agy_cmd(&tmp.path().join("home"))
        .env("AGY_FAST_TELEMETRY", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("missing stdin")?;
    let mut reader = BufReader::new(child.stdout.take().ok_or("missing stdout")?);
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": {"name": "guarded-edit", "version": "1.0"}
        }})
    )?;
    let mut reply = String::new();
    reader.read_line(&mut reply)?;
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "apply_edits",
            "arguments": {
                "cwd": ws, "edits": edits, "rollbackOnVerifyFail": true, "verify": verify
            }
        }})
    )?;
    stdin.flush()?;

    let deadline = Instant::now() + Duration::from_secs(60);
    while !reached(&ws) {
        assert!(Instant::now() < deadline, "the edit never got that far");
        std::thread::sleep(Duration::from_micros(200));
    }
    let started = Instant::now();
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    assert!(status.success(), "kill -TERM failed");
    let status = child.wait()?;
    let elapsed = started.elapsed();
    drop(stdin);

    assert!(status.success(), "expected exit 0 on SIGTERM: {status:?}");
    let changed: Vec<usize> = (0..files)
        .filter(|i| {
            fs::read_to_string(ws.join(format!("f{i}.txt")))
                .ok()
                .as_ref()
                != Some(&old)
        })
        .collect();
    assert!(
        changed.is_empty(),
        "an unverified guarded edit must be rolled back; still changed: {changed:?}"
    );
    assert!(
        !ws.join("verify-finished").exists(),
        "verify must not run to its end"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "shutdown must not wait for the verify command: {elapsed:?}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn s6_sigterm_while_a_guarded_edit_writes_restores_every_file() -> TestResult {
    assert_guarded_edit_is_undone_on_sigterm(50, "sleep 4 && touch verify-finished", |ws| {
        fs::read(ws.join("f0.txt")).is_ok_and(|text| text.starts_with(b"new"))
    })
}

/// A command can catch the stop signal and still exit 0. That is not a passed check.
#[cfg(unix)]
#[test]
fn s6_sigterm_during_verify_restores_files_even_if_verify_then_exits_zero() -> TestResult {
    assert_guarded_edit_is_undone_on_sigterm(
        2,
        "trap 'exit 0' TERM; touch verify-started; sleep 4 & wait; touch verify-finished",
        |ws| ws.join("verify-started").exists(),
    )
}

#[tokio::test]
async fn s8_apply_edits_records_dropped_diff_and_file_lines() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let ws = tmp.path();
    let run = async |args: Value| -> Result<(String, bool), Box<dyn std::error::Error>> {
        let stats = Arc::new(CallStats::default());
        let args = args.as_object().ok_or("args must be an object")?.clone();
        let res = scope_call_stats(Arc::clone(&stats), run_apply_edits(&args, ws)).await;
        let clamped = stats
            .wire_clamped
            .load(std::sync::atomic::Ordering::Relaxed);
        Ok((res.text, clamped))
    };
    let replace_all = |path: &str| json!({"path": path, "hunks": [{"target": "old", "replacement": "new", "replaceAll": true}]});

    fs::write(ws.join("small.txt"), "old\n")?;
    let (text, clamped) = run(json!({"diff": true, "edits": [replace_all("small.txt")]})).await?;
    assert!(text.contains("+new") && !clamped, "{clamped}: {text}");

    let lines: Vec<String> = (0..600)
        .map(|i| format!("old line {i} {}", "x".repeat(40)))
        .collect();
    fs::write(ws.join("large.txt"), lines.join("\n"))?;
    let (text, clamped) = run(json!({"diff": true, "edits": [replace_all("large.txt")]})).await?;
    assert!(text.contains("[diff truncated"), "{text}");
    assert!(clamped, "a cut diff must set wire_clamped");

    // Long paths make the applied-file list larger than one reply.
    let dir = format!("{}/{}", "d".repeat(180), "e".repeat(180));
    fs::create_dir_all(ws.join(&dir))?;
    let mut edits = Vec::new();
    for i in 0..45 {
        let path = format!("{dir}/f{i}.txt");
        fs::write(ws.join(&path), "old\n")?;
        edits.push(replace_all(&path));
    }
    let (text, clamped) = run(json!({"edits": edits.clone(), "verify": "exit 0"})).await?;
    assert!(text.contains("more applied file(s) omitted"), "{text}");
    assert!(clamped, "omitted file lines must set wire_clamped");

    let missing = json!({"path": "small.txt", "hunks": [{"target": "absent", "replacement": "x"}]});
    for i in 0..45 {
        fs::write(ws.join(format!("{dir}/f{i}.txt")), "old\n")?;
    }
    edits.push(missing);
    let (text, clamped) = run(json!({"edits": edits, "bestEffort": true})).await?;
    assert!(text.contains("more applied file(s) omitted"), "{text}");
    assert!(clamped, "a cut partial result must set wire_clamped");
    Ok(())
}

/// The last limit counts JSON escapes, so a reply below the text limit can still be cut there.
#[test]
fn s8_final_wire_limit_records_the_cut() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let ws = tmp.path().join("ws");
    let home = tmp.path().join("home");
    fs::create_dir_all(&ws)?;
    let quotes = "\"".repeat(160);
    let body: Vec<String> = (0..52).map(|i| format!("hit {quotes} {i}")).collect();
    fs::write(ws.join("dense.txt"), body.join("\n"))?;
    fs::write(ws.join("plain.txt"), "plain hit\n")?;

    let mut child = agy_cmd(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("missing stdin")?;
    let mut reader = BufReader::new(child.stdout.take().ok_or("missing stdout")?);
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": {"name": "wire-limit", "version": "1.0"}
        }})
    )?;
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut replies = Vec::new();
    for (id, file) in [(2, "dense.txt"), (3, "plain.txt")] {
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
                "name": "read_slices", "arguments": {"cwd": ws, "lineRanges": [format!("{file}:1-60")]}
            }})
        )?;
        line.clear();
        reader.read_line(&mut line)?;
        replies.push(line.clone());
    }
    // Under load the exit can be faster than the telemetry writer, so wait for both events first.
    let deadline = Instant::now() + Duration::from_secs(30);
    while read_telemetry_events(&home).len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(stdin);
    child.wait()?;

    assert!(
        replies[0].contains("[truncated for wire budget]")
            && !replies[0].contains("Full output saved"),
        "{}",
        replies[0]
    );
    let flags: Vec<bool> = read_telemetry_events(&home)
        .iter()
        .map(|e| e["wire_clamped"] == json!(true))
        .collect();
    assert_eq!(flags, [true, false], "only the cut reply is clamped");
    Ok(())
}

#[tokio::test]
async fn f6_create_type_error_shows_a_create_example() -> TestResult {
    let tmp = tempfile::tempdir()?;
    // A client that fills every field sends `hunks: null` with `create`.
    let args = json!({"edits": [{"path": "new.css", "create": true, "hunks": null}]});
    let res = run_apply_edits(args.as_object().ok_or("object")?, tmp.path()).await;
    assert!(res.text.contains("whole file text"), "{}", res.text);

    let args = json!({"edits": [
        {"path": "new.css", "create": true, "replacement": "body {}"},
        {"path": "other.css", "create": "a {}"}
    ]});
    let res = run_apply_edits(args.as_object().ok_or("object")?, tmp.path()).await;
    assert!(res.is_error);
    assert!(res.text.contains("0 files modified"), "{}", res.text);
    assert!(
        res.text.contains("whole file text") && res.text.contains("boolean"),
        "the error must say what `create` holds and what arrived: {}",
        res.text
    );
    let example = res.text.rsplit("Example: ").next().ok_or("no example")?;
    let example: Value = serde_json::from_str(example)?;
    assert!(
        example["edits"]
            .as_array()
            .is_some_and(|edits| edits.iter().any(|e| e["create"].is_string())),
        "the example must show a string `create`: {example}"
    );
    // The example itself must be a valid call.
    fs::create_dir_all(tmp.path().join("src"))?;
    fs::write(tmp.path().join("src/app.ts"), "old\n")?;
    let res = run_apply_edits(example.as_object().ok_or("object")?, tmp.path()).await;
    assert!(!res.is_error, "{}", res.text);
    Ok(())
}

#[tokio::test]
async fn s8_wire_clamped_ignores_output_text_literals_and_tracks_real_clamps() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(
        ws.join("notes.rs"),
        "// Full output saved: /tmp/fake (1 KB)\n\
         // Output saved (capped at 2 MB)\n\
         // [truncated: 10 lines omitted]\n\
         // [output truncated for preview]\n",
    )?;

    // 1. Small unclamped batch_search matching those literal strings must NOT set wire_clamped.
    let stats = Arc::new(CallStats::default());
    let mut args = Map::new();
    args.insert(
        "queries".to_owned(),
        json!([{"type": "text", "pattern": "Full output saved:"}]),
    );
    let res = scope_call_stats(Arc::clone(&stats), run_batch_search(&args, &ws)).await;
    assert!(!res.is_error, "{}", res.text);
    assert!(res.text.contains("Full output saved:"));
    let ev = build_event(
        TelemetrySurface::Mcp,
        "batch_search",
        &ws,
        1000,
        1,
        64,
        u64::try_from(res.text.len()).unwrap_or(0),
        &res.text,
        res.is_error,
        &stats,
    );
    assert!(
        !ev.wire_clamped,
        "matching literal spill/truncation strings must not set wire_clamped: {ev:?}"
    );

    // 2. CLI surface matching the same literals must also record wire_clamped == false.
    let home = tmp.path().join("home");
    fs::create_dir_all(&home)?;
    let out = agy_cmd(&home)
        .current_dir(&ws)
        .args(["--cli", "search", "--text", "Full output saved:"])
        .output()?;
    assert!(out.status.success());
    let events = read_telemetry_events(&home);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        events[0].get("wire_clamped").and_then(Value::as_bool),
        None,
        "CLI wire_clamped false is omitted from JSON: {:?}",
        events[0]
    );

    // 3. Genuine over-budget batch_search with spill disabled MUST still set wire_clamped == true.
    let big_ws = tmp.path().join("big_ws");
    fs::create_dir_all(&big_ws)?;
    for i in 0..80u32 {
        fs::write(
            big_ws.join(format!("m_{i:02}.rs")),
            format!(
                "pub fn match_target_{i}() {{ let payload = \"{}\"; }}\n",
                "x".repeat(220)
            ),
        )?;
    }
    let home_nospill = tmp.path().join("home_nospill");
    fs::create_dir_all(&home_nospill)?;
    let out_clamped = agy_cmd(&home_nospill)
        .env("AGY_FAST_SPILL", "0")
        .current_dir(&big_ws)
        .args([
            "--cli",
            "search",
            "--max-chars",
            "500",
            "--text",
            "match_target_",
        ])
        .output()?;
    assert!(out_clamped.status.success());
    assert!(
        out_clamped.stdout.len() <= 600,
        "expected genuinely truncated output under --max-chars 500, got {} B",
        out_clamped.stdout.len()
    );
    let clamped_events = read_telemetry_events(&home_nospill);
    assert_eq!(clamped_events.len(), 1, "{clamped_events:?}");
    assert_eq!(
        clamped_events[0]
            .get("wire_clamped")
            .and_then(Value::as_bool),
        Some(true),
        "real over-budget truncation with spill disabled must record wire_clamped=true: {:?}",
        clamped_events[0]
    );

    // 4. Oversized apply_edits validation error list records wire_clamped == true,
    //    while a small validation error leaves wire_clamped == false.
    let small_err_stats = Arc::new(CallStats::default());
    let mut small_err_args = Map::new();
    small_err_args.insert(
        "edits".to_owned(),
        json!([{"path": "a.rs", "create": true}]),
    );
    let small_err = scope_call_stats(
        Arc::clone(&small_err_stats),
        run_apply_edits(&small_err_args, &ws),
    )
    .await;
    assert!(small_err.is_error);
    let small_ev = build_event(
        TelemetrySurface::Mcp,
        "apply_edits",
        &ws,
        500,
        1,
        64,
        u64::try_from(small_err.text.len()).unwrap_or(0),
        &small_err.text,
        small_err.is_error,
        &small_err_stats,
    );
    assert!(
        !small_ev.wire_clamped,
        "small apply_edits validation error must not set wire_clamped: {small_ev:?}"
    );

    let big_err_stats = Arc::new(CallStats::default());
    let bad_edits: Vec<Value> = (0..50u32)
        .map(|i| {
            json!({
                "path": format!("{}/file_{i:02}.rs", "d".repeat(200)),
                "create": true
            })
        })
        .collect();
    let mut big_err_args = Map::new();
    big_err_args.insert("edits".to_owned(), Value::Array(bad_edits));
    let big_err = scope_call_stats(
        Arc::clone(&big_err_stats),
        run_apply_edits(&big_err_args, &ws),
    )
    .await;
    assert!(big_err.is_error);
    let big_ev = build_event(
        TelemetrySurface::Mcp,
        "apply_edits",
        &ws,
        500,
        50,
        2048,
        u64::try_from(big_err.text.len()).unwrap_or(0),
        &big_err.text,
        big_err.is_error,
        &big_err_stats,
    );
    assert!(
        big_ev.wire_clamped,
        "truncated apply_edits validation error must set wire_clamped=true: {big_ev:?}"
    );
    Ok(())
}

#[test]
fn s2_routing_hook_prunes_stale_entries_past_256() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    fs::create_dir_all(&home)?;

    let post_tool_payload = |conv: &str| {
        serde_json::to_vec(&json!({
            "hookEventName": "PostToolUse",
            "conversationId": conv,
            "toolCall": {
                "name": "run_command",
                "args": {"CommandLine": "rg needle src"}
            }
        }))
    };

    // Bootstrap the routing state directory with exact host permissions via the real CLI hook.
    let _ = run_hook(&home, "routing-hook", &post_tool_payload("conv-bootstrap")?)?;
    let routing_dir = home
        .join(".gemini")
        .join("cache")
        .join("agy-fast")
        .join("routing");
    assert!(
        routing_dir.is_dir(),
        "expected routing state dir at {}",
        routing_dir.display()
    );
    let _ = fs::remove_file(routing_dir.join(".prune-stamp"));

    // Seed 260 fresh entries (> legacy MAX_PRUNE_SCAN = 256) plus 80 stale entries (> 7 days old).
    let old_mtime = SystemTime::now()
        .checked_sub(Duration::from_secs(10 * 24 * 3600))
        .ok_or("clock underflow")?;
    for i in 0..260u32 {
        fs::write(routing_dir.join(format!("a-fresh-{i:03}")), b"s")?;
    }
    for i in 0..80u32 {
        let p = routing_dir.join(format!("z-stale-{i:03}"));
        let file = fs::File::create(&p)?;
        file.set_times(FileTimes::new().set_modified(old_mtime))?;
    }

    // Trigger up to 3 fresh conversations so even a slow CI filesystem finishes within 50 ms budgets.
    for i in 0..3u32 {
        let _ = run_hook(
            &home,
            "routing-hook",
            &post_tool_payload(&format!("conv-trigger-{i}"))?,
        )?;
    }

    let remaining_stale: Vec<String> = (0..80u32)
        .map(|i| format!("z-stale-{i:03}"))
        .filter(|name| routing_dir.join(name).exists())
        .collect();
    assert!(
        remaining_stale.is_empty(),
        "stale routing state entries past 256 must be pruned, {} remained (first: {:?})",
        remaining_stale.len(),
        remaining_stale.first()
    );
    assert!(
        routing_dir.join("a-fresh-000").exists() && routing_dir.join("a-fresh-259").exists(),
        "fresh routing state entries must be preserved"
    );
    Ok(())
}

#[test]
fn s7_bundle_sync_skips_rewriting_unchanged_files() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let dst = tmp.path().join("dst");
    let bin_src = tmp.path().join("agy-fast-mcp-src");
    fs::create_dir_all(&stage)?;
    fs::create_dir_all(&dst)?;
    fs::write(&bin_src, b"fake-native-binary")?;

    let mcp_v1 = br#"{"mcpServers":{"fast":{"command":"agy-fast-mcp"}}}"#;
    let hooks_v1 = br#"{"hooks":{"SessionStart":[]}}"#;
    let hooks_v2 = br#"{"hooks":{"SessionStart":[{"type":"command"}]}}"#;
    fs::write(stage.join("mcp_config.json"), mcp_v1)?;
    fs::write(stage.join("hooks.json"), hooks_v1)?;

    let rels = ["mcp_config.json", "hooks.json"];
    sync_staged_dir_in_place_atomically(&stage, &dst, Some(&bin_src), &rels)?;

    let mcp_dst = dst.join("mcp_config.json");
    let hooks_dst = dst.join("hooks.json");
    let old_mtime = SystemTime::now()
        .checked_sub(Duration::from_secs(3600))
        .ok_or("clock underflow")?;
    fs::OpenOptions::new()
        .write(true)
        .open(&mcp_dst)?
        .set_times(FileTimes::new().set_modified(old_mtime))?;
    let meta_before = fs::symlink_metadata(&mcp_dst)?;
    let mtime_before = meta_before.modified()?;
    #[cfg(unix)]
    let ino_before = {
        use std::os::unix::fs::MetadataExt;
        meta_before.ino()
    };

    // Change only hooks.json; mcp_config.json stays identical and must not be replaced.
    fs::write(stage.join("hooks.json"), hooks_v2)?;
    sync_staged_dir_in_place_atomically(&stage, &dst, Some(&bin_src), &rels)?;

    let meta_after = fs::symlink_metadata(&mcp_dst)?;
    assert_eq!(
        meta_after.modified()?,
        mtime_before,
        "unchanged mcp_config.json must keep its original mtime instead of being rewritten"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            meta_after.ino(),
            ino_before,
            "unchanged mcp_config.json must keep its original inode instead of being replaced"
        );
    }
    assert_eq!(fs::read(&hooks_dst)?, hooks_v2);
    Ok(())
}

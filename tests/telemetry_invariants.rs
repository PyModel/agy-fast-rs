//! Property and end-to-end invariant tests for `agy-fast-rs` local telemetry.

#![forbid(unsafe_code)]

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use proptest::prelude::*;
use serde_json::{Map, Value, json};

use agy_fast::phase2::telemetry::{
    TelemetryFilter, aggregate_events, evaluate_telemetry_decisions,
};
use agy_fast::runtime::mcp_server_core::{AgyFastServerOptions, create_agy_fast_server};
use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, CallStats, MAX_EVENT_LINE_BYTES, RotationPolicy, TELEMETRY_SCHEMA_VERSION,
    TelemetryEvent, TelemetryPaths, TelemetrySurface, append_line_strict, build_event,
    flush_background, hash_workspace, prune_telemetry, read_events, sanitize_diagnostic_summary,
    serialize_event_bounded,
};

fn test_paths(dir: &Path) -> TelemetryPaths {
    let telem = dir.join("telemetry");
    TelemetryPaths {
        cache_dir: dir.to_path_buf(),
        strict_dirs: vec![dir.to_path_buf(), telem.clone()],
        telemetry_dir: telem,
    }
}

fn sample_event(tool: &str, ok: bool, error_code: Option<&str>, total_us: u64) -> TelemetryEvent {
    TelemetryEvent {
        v: TELEMETRY_SCHEMA_VERSION,
        ts_ms: 1_770_000_000_000,
        surface: TelemetrySurface::Mcp,
        tool: tool.to_owned(),
        ws: "ws:0123456789ab".to_owned(),
        total_us,
        verify_us: 0,
        batch_size: 1,
        round_trips_saved: 0,
        input_bytes: 120,
        raw_bytes: 4000,
        emitted_bytes: 400,
        spilled_bytes: 0,
        tokens_in: 30,
        tokens_out: 100,
        tokens_saved: 900,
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
        ok,
        error_code: error_code.map(str::to_owned),
        error_summary: error_code.map(|c| format!("simulated {c}")),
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

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    // Invariant (a): 100% secret redaction across generated tokens/keys/userinfo/paths.
    #[test]
    fn prop_telemetry_secret_redaction_never_leaks_tokens(
        kind in 0u8..8u8,
        body in "[A-Za-z0-9]{24,36}",
        user in "[a-z]{4,10}",
    ) {
        let secret = match kind {
            0 => format!("ghp_{body}"),
            1 => format!("github_pat_{body}"),
            2 => format!("sk-proj-{body}"),
            3 => format!("AKIA{}", &body.to_ascii_uppercase()[..16]),
            4 => format!("AIza{}ABCDEFGHIJK", &body[..24]),
            5 => format!("xoxb-{body}"),
            6 => format!("Bearer {body}"),
            _ => format!("api_key={body}"),
        };
        let raw_msg = format!(
            "Error at /Users/{user}/secret-repo/src/lib.rs:42 with {secret} and https://{user}:{body}@api.example.com/v1"
        );
        let summary = sanitize_diagnostic_summary(&raw_msg);
        prop_assert!(!summary.contains(&body), "raw secret body leaked: {summary}");
        prop_assert!(!summary.contains(&format!("/Users/{user}/")), "raw user path leaked: {summary}");
        prop_assert!(summary.len() <= 160);

        let stats = CallStats::default();
        let ev = build_event(
            TelemetrySurface::Mcp,
            "batch_search",
            Path::new("/tmp/nonexistent-ws"),
            150,
            2,
            80,
            u64::try_from(raw_msg.len()).unwrap_or(0),
            &raw_msg,
            true,
            &stats,
        );
        let line = serialize_event_bounded(&ev).ok_or_else(|| TestCaseError::fail("serialize"))?;
        prop_assert!(line.len() <= MAX_EVENT_LINE_BYTES);
        prop_assert!(!line.contains(&body), "secret leaked in NDJSON: {line}");
        prop_assert!(!line.contains("/tmp/nonexistent-ws"), "raw cwd leaked in NDJSON: {line}");
    }

    // Invariant (b): disk usage stays bounded under high-rate bursts.
    #[test]
    fn prop_rotation_enforces_hard_disk_cap_under_bursts(
        burst in 25usize..90usize,
    ) {
        let tmp = tempfile::tempdir().map_err(|e| TestCaseError::fail(e.to_string()))?;
        let paths = test_paths(tmp.path());
        let policy = RotationPolicy {
            max_segment_bytes: 1_200,
            max_segments: 3,
            max_age_ms: 60_000,
        };
        let ev = sample_event("quick_outline", true, None, 650);
        let line = serialize_event_bounded(&ev).ok_or_else(|| TestCaseError::fail("serialize"))?;
        for _ in 0..burst {
            prop_assert!(append_line_strict(&paths, &line, policy));
        }
        let read = read_events(&paths);
        prop_assert!(read.corrupt_lines == 0);
        prop_assert!(!read.events.is_empty());
        prop_assert!(read.files_read <= policy.max_segments + 1);
        let hard_bound = policy.max_segment_bytes * u64::try_from(policy.max_segments + 1).unwrap_or(4);
        prop_assert!(
            read.total_bytes <= hard_bound,
            "disk cap exceeded: {} > {hard_bound}",
            read.total_bytes
        );
    }

    // Invariant (c): corrupt/truncated NDJSON lines never crash reading or aggregation.
    #[test]
    fn prop_corrupt_and_truncated_ndjson_never_crashes_aggregation(
        valid_count in 1usize..12usize,
        garbage in prop::collection::vec("[^\n\r]{1,80}", 1..10),
    ) {
        let tmp = tempfile::tempdir().map_err(|e| TestCaseError::fail(e.to_string()))?;
        let paths = test_paths(tmp.path());
        fs::create_dir_all(&paths.telemetry_dir).map_err(|e| TestCaseError::fail(e.to_string()))?;

        let mut raw = String::new();
        let ev = sample_event("batch_search", true, None, 2_400);
        let valid_line = serialize_event_bounded(&ev).ok_or_else(|| TestCaseError::fail("serialize"))?;
        let mut expected_corrupt = 0usize;
        for i in 0..valid_count {
            raw.push_str(&valid_line);
            raw.push('\n');
            if let Some(g) = garbage.get(i % garbage.len()) {
                let candidate = format!("{{broken-{g}");
                raw.push_str(&candidate);
                raw.push('\n');
                expected_corrupt += 1;
            }
        }
        fs::write(paths.telemetry_dir.join(ACTIVE_SEGMENT_NAME), raw)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;

        let read = read_events(&paths);
        prop_assert_eq!(read.events.len(), valid_count);
        prop_assert_eq!(read.corrupt_lines, expected_corrupt);
        let summary = aggregate_events(&read, &TelemetryFilter::default());
        prop_assert_eq!(summary.calls, u64::try_from(valid_count).unwrap_or(0));
        prop_assert_eq!(summary.corrupt_lines, expected_corrupt);
    }
}

#[tokio::test]
async fn end_to_end_mcp_telemetry_captures_speed_tokens_caches_and_errors()
-> Result<(), Box<dyn std::error::Error>> {
    let ws = tempfile::tempdir()?;
    let cache_dir = tempfile::tempdir()?;
    let telem_dir = cache_dir.path().join("telemetry");

    let mut big_rs = String::new();
    for i in 0..120 {
        use std::fmt::Write;
        let _ = writeln!(
            big_rs,
            "pub fn compute_value_{i}(x: usize) -> usize {{\n    let a = x + {i};\n    a * 2\n}}"
        );
    }
    fs::write(ws.path().join("lib.rs"), &big_rs)?;
    fs::write(
        ws.path().join("helper.rs"),
        "pub fn helper_marker() -> &'static str { \"TELEM_NEEDLE_ALPHA\" }\n",
    )?;

    let mut env = HashMap::new();
    env.insert(
        "AGY_FAST_TELEMETRY_DIR".to_owned(),
        telem_dir.to_string_lossy().into_owned(),
    );
    env.insert("AGY_FAST_TELEMETRY".to_owned(), "1".to_owned());

    let server = create_agy_fast_server(AgyFastServerOptions {
        env: Some(env),
        ..AgyFastServerOptions::default()
    })
    .map_err(std::io::Error::other)?;

    let cwd_str = ws.path().to_string_lossy().into_owned();
    let call_tool = |id: u64, name: &str, args: Value| -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        })
    };

    let init_line = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "test", "version": "1.0" } }
    }))?;

    // Round 1: Cold quick_outline populates SKELETON_CACHE.
    let cold_req = format!(
        "{init_line}\n{}\n",
        serde_json::to_string(&call_tool(
            2,
            "quick_outline",
            json!({ "cwd": cwd_str, "paths": ["lib.rs"], "mode": "skeleton" }),
        ))?
    );
    let mut cold_out = Vec::new();
    server.listen(cold_req.as_bytes(), &mut cold_out).await;

    // Round 2: Warm quick_outline (cache hit), 2-query batch_search, and deliberate hunk_miss.
    let mut reqs = format!("{init_line}\n");
    reqs.push_str(&serde_json::to_string(&call_tool(
        3,
        "quick_outline",
        json!({ "cwd": cwd_str, "paths": ["lib.rs"], "mode": "skeleton" }),
    ))?);
    reqs.push('\n');
    // 3) 2-query batch_search
    reqs.push_str(&serde_json::to_string(&call_tool(
        4,
        "batch_search",
        json!({
            "cwd": cwd_str,
            "queries": [
                { "type": "text", "pattern": "TELEM_NEEDLE_ALPHA" },
                { "type": "text", "pattern": "compute_value_10" }
            ]
        }),
    ))?);
    reqs.push('\n');
    // 4) Deliberate apply_edits hunk_miss error
    reqs.push_str(&serde_json::to_string(&call_tool(
        5,
        "apply_edits",
        json!({
            "cwd": cwd_str,
            "edits": [{
                "path": "helper.rs",
                "hunks": [{ "target": "NONEXISTENT_TARGET_TEXT", "replacement": "X" }]
            }]
        }),
    ))?);
    reqs.push('\n');

    let mut out_buf = Vec::new();
    server.listen(reqs.as_bytes(), &mut out_buf).await;
    flush_background(Duration::from_secs(2));

    let paths = test_paths(cache_dir.path());
    let read = read_events(&paths);
    assert_eq!(read.events.len(), 4, "expected 4 MCP telemetry events");
    let summary = aggregate_events(&read, &TelemetryFilter::default());
    assert_eq!(summary.calls, 4);
    assert_eq!(summary.errors, 1);
    assert_eq!(summary.error_counts.get("hunk_miss").copied(), Some(1));
    assert!(summary.tokens_saved > 0, "expected positive tokens_saved");
    assert_eq!(
        summary.round_trips_saved, 1,
        "2-query batch saves 1 round-trip"
    );

    let outline_stats = summary
        .by_tool
        .iter()
        .find(|t| t.tool == "quick_outline")
        .ok_or("missing quick_outline telemetry")?;
    assert_eq!(outline_stats.calls, 2);
    assert!(
        outline_stats.cache_hits >= 1,
        "expected warm skeleton cache hit"
    );
    assert!(outline_stats.tokens_saved > 0);
    assert!(outline_stats.compression_ratio > 1.0);
    assert_eq!(
        read.events[0].ws,
        hash_workspace(ws.path()),
        "workspace hash must match"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn fail_open_on_unwritable_and_symlink_telemetry_dir_causes_zero_tool_errors()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let ws = tempfile::tempdir()?;
    fs::write(ws.path().join("a.rs"), "pub fn ok_fn() -> u32 { 7 }\n")?;

    // Case 1: Read-only telemetry directory.
    let ro_root = tempfile::tempdir()?;
    let ro_dir = ro_root.path().join("readonly-telem");
    fs::create_dir_all(&ro_dir)?;
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500))?;

    let mut env = HashMap::new();
    env.insert(
        "AGY_FAST_TELEMETRY_DIR".to_owned(),
        ro_dir.to_string_lossy().into_owned(),
    );
    env.insert("AGY_FAST_TELEMETRY".to_owned(), "1".to_owned());

    let server = create_agy_fast_server(AgyFastServerOptions {
        env: Some(env),
        ..AgyFastServerOptions::default()
    })
    .map_err(std::io::Error::other)?;

    let req = format!(
        "{}\n{}\n",
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "test", "version": "1.0" } }
        }))?,
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "quick_outline", "arguments": { "cwd": ws.path().to_string_lossy(), "paths": ["a.rs"] } }
        }))?,
    );
    let mut out = Vec::new();
    server.listen(req.as_bytes(), &mut out).await;
    flush_background(Duration::from_secs(1));

    let out_str = String::from_utf8(out)?;
    assert!(
        out_str.contains("ok_fn"),
        "tool output corrupted: {out_str}"
    );
    assert!(!out_str.contains("\"isError\":true"));

    // Case 2: Symlink at the active segment must be refused without writing target.
    let sym_root = tempfile::tempdir()?;
    let sym_paths = test_paths(sym_root.path());
    fs::create_dir_all(&sym_paths.telemetry_dir)?;
    let decoy = sym_root.path().join("decoy.txt");
    fs::write(&decoy, "UNTOUCHED")?;
    std::os::unix::fs::symlink(&decoy, sym_paths.telemetry_dir.join(ACTIVE_SEGMENT_NAME))?;
    let ev = sample_event("quick_outline", true, None, 100);
    let line = serialize_event_bounded(&ev).ok_or("serialize")?;
    assert!(!append_line_strict(
        &sym_paths,
        &line,
        RotationPolicy::default()
    ));
    assert_eq!(fs::read_to_string(&decoy)?, "UNTOUCHED");

    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[test]
fn closed_loop_decision_engine_fires_expected_recommendations() {
    let empty_read = agy_fast::utils::telemetry::ReadEventsResult::default();
    let empty_sum = aggregate_events(&empty_read, &TelemetryFilter::default());
    assert_eq!(
        evaluate_telemetry_decisions(&empty_sum, Some(true), "").len(),
        0
    );

    let mut events = Vec::new();
    for _ in 0..6 {
        let mut bs = sample_event("batch_search", true, None, 600_000);
        bs.batch_size = 1;
        bs.wire_clamped = true;
        bs.file_index_misses = 2;
        events.push(bs);
    }
    for _ in 0..2 {
        events.push(sample_event(
            "apply_edits",
            false,
            Some("corrupted_host_args"),
            200,
        ));
        let mut rb = sample_event("apply_edits", false, Some("hunk_miss"), 300);
        rb.rollback_triggered = true;
        events.push(rb);
        events.push(sample_event(
            "run_checks",
            false,
            Some("timeout"),
            5_000_000,
        ));
    }
    for _ in 0..2 {
        events.push(sample_event("run_checks", true, None, 10_000));
    }

    let read = agy_fast::utils::telemetry::ReadEventsResult {
        events,
        corrupt_lines: 0,
        unsupported_lines: 0,
        files_read: 1,
        total_bytes: 2048,
        read_errors: 0,
        gap_markers: Vec::new(),
        hook_attributions: Vec::new(),
    };
    let summary = aggregate_events(&read, &TelemetryFilter::default());
    let recs = evaluate_telemetry_decisions(&summary, Some(false), "");
    let ids: Vec<&str> = recs.iter().map(|r| r.id.as_str()).collect();
    for expected in [
        "telemetry-corrupted-host-args",
        "telemetry-wire-clamp-no-spill",
        "telemetry-low-batch-search",
        "telemetry-low-batch-checks",
        "telemetry-apply-edits-miss-rate",
        "telemetry-frequent-rollbacks",
        "telemetry-timeout-spike",
        "telemetry-low-cache-hit-rate",
        "telemetry-slow-batch_search",
    ] {
        assert!(
            ids.contains(&expected),
            "expected recommendation '{expected}', got: {ids:?}"
        );
    }
}

#[test]
fn cli_hook_telemetry_commands_and_config_toggle_roundtrip()
-> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_agy-fast-mcp");
    let ws = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    fs::write(
        ws.path().join("demo.rs"),
        "pub fn demo_fn() -> i32 { 42 }\n",
    )?;

    let cache_str = cache.path().to_string_lossy().into_owned();
    let home_str = home.path().to_string_lossy().into_owned();
    let base_cmd = || {
        let mut c = Command::new(bin);
        c.env("AGY_FAST_CACHE_DIR", &cache_str)
            .env("AGY_FAST_TELEMETRY", "1")
            .env("HOME", &home_str)
            .env("USERPROFILE", &home_str)
            .current_dir(ws.path());
        c
    };

    // 1) --cli outline emits a CLI telemetry event.
    let out = base_cmd()
        .args(["--cli", "outline", "demo.rs"])
        .output_busy_retry()?;
    assert!(out.status.success(), "cli outline failed: {out:?}");

    // 1b) session-start hook emits a Hook telemetry event.
    let mut hook_child = base_cmd()
        .args(["session-start"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn_busy_retry()?;
    if let Some(mut stdin) = hook_child.stdin.take() {
        use std::io::Write;
        let payload = serde_json::to_string(&json!({
            "cwd": ws.path().to_string_lossy()
        }))?;
        let _ = stdin.write_all(payload.as_bytes());
    }
    let hook_out = hook_child.wait_with_output()?;
    assert!(
        hook_out.status.success(),
        "session-start failed: {hook_out:?}"
    );

    // 2) telemetry summary --json reports both CLI and Hook events.
    let sum_out = base_cmd()
        .args(["telemetry", "summary", "--json"])
        .output_busy_retry()?;
    assert!(sum_out.status.success());
    let sum_json: Value = serde_json::from_slice(&sum_out.stdout)?;
    assert_eq!(
        sum_json.pointer("/summary/calls").and_then(Value::as_u64),
        Some(2)
    );
    assert_eq!(
        sum_json
            .pointer("/summary/bySurface/cli")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        sum_json
            .pointer("/summary/bySurface/hook")
            .and_then(Value::as_u64),
        Some(1)
    );

    // 3) export streams valid NDJSON, tail/errors/slow succeed.
    for args in [
        &["telemetry", "export"][..],
        &["telemetry", "tail", "--json"][..],
        &["telemetry", "errors", "--json"][..],
        &["telemetry", "slow", "--json"][..],
    ] {
        let res = base_cmd().args(args).output_busy_retry()?;
        assert!(res.status.success(), "subcmd {args:?} failed: {res:?}");
    }

    // 4) prune --all clears events cleanly.
    let prune_out = base_cmd()
        .args(["telemetry", "prune", "--all", "--json"])
        .output_busy_retry()?;
    assert!(prune_out.status.success());
    let prune_json: Value = serde_json::from_slice(&prune_out.stdout)?;
    assert_eq!(
        prune_json.get("removedFiles").and_then(Value::as_u64),
        Some(1)
    );

    let after_prune = read_events(&test_paths(cache.path()));
    assert_eq!(after_prune.events.len(), 0);
    let _ = prune_telemetry(&test_paths(cache.path()), None, true);

    // 5) config --telemetry off persists and reports in JSON.
    let cfg_off = Command::new(bin)
        .env("AGY_FAST_CACHE_DIR", &cache_str)
        .env_remove("AGY_FAST_TELEMETRY")
        .env("HOME", ws.path())
        .env("USERPROFILE", ws.path())
        .args(["config", "--telemetry", "off", "--json"])
        .output_busy_retry()?;
    assert!(
        cfg_off.status.success(),
        "config --telemetry off failed: {cfg_off:?}"
    );
    let cfg_json: Value = serde_json::from_slice(&cfg_off.stdout)?;
    assert_eq!(
        cfg_json
            .pointer("/effective/telemetry")
            .and_then(Value::as_bool),
        Some(false)
    );
    let _ = Map::<String, Value>::new();
    Ok(())
}

#[test]
fn s1_cli_outline_records_exact_emitted_bytes_and_tokens_saved()
-> Result<(), Box<dyn std::error::Error>> {
    use std::fmt::Write as _;

    let bin = env!("CARGO_BIN_EXE_agy-fast-mcp");
    let ws = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;

    // Write a ~2 KB Rust source file so outline compresses raw bytes -> emitted bytes.
    let mut src = String::from("// padding comment block\n");
    for i in 0..25 {
        let _ = writeln!(
            src,
            "pub fn helper_{i}(x: i32) -> i32 {{\n    let y = x.wrapping_add({i});\n    y.wrapping_mul(3)\n}}"
        );
    }
    fs::write(ws.path().join("big.rs"), &src)?;

    let out = Command::new(bin)
        .env("AGY_FAST_CACHE_DIR", cache.path())
        .env("AGY_FAST_TELEMETRY", "1")
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .current_dir(ws.path())
        .args(["--cli", "outline", "big.rs"])
        .output_busy_retry()?;
    assert!(out.status.success(), "cli outline failed: {out:?}");
    let stdout_len = u64::try_from(out.stdout.len())?;
    assert!(stdout_len > 0);

    let read = read_events(&test_paths(cache.path()));
    assert_eq!(read.corrupt_lines, 0);
    assert_eq!(read.events.len(), 1);
    let ev = read.events.first().ok_or("missing cli event")?;
    assert_eq!(ev.surface, TelemetrySurface::Cli);
    assert_eq!(ev.tool, "quick_outline");
    assert_eq!(
        ev.emitted_bytes, stdout_len,
        "S1: CLI telemetry emitted_bytes must match exact stdout byte length"
    );
    assert!(ev.tokens_out > 0);
    assert!(
        ev.raw_bytes >= u64::try_from(src.len())?,
        "expected raw_bytes >= {}, got {}",
        src.len(),
        ev.raw_bytes
    );
    assert!(
        ev.tokens_saved > 0,
        "expected positive tokens_saved for compressed outline, got {ev:?}"
    );
    Ok(())
}

#[tokio::test]
async fn s2_run_checks_records_concurrency_saved_us_and_raw_bytes()
-> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use agy_fast::tools::run_checks::run_checks;
    use agy_fast::utils::telemetry::{CallStats, scope_call_stats};

    let ws = tempfile::tempdir()?;
    let sleep_cmd = if cfg!(windows) {
        "ping -n 2 127.0.0.1 >nul && echo ok"
    } else {
        "sleep 0.12 && echo ok_parallel_check"
    };
    let mut args = Map::new();
    args.insert(
        "commands".to_owned(),
        json!([
            {"name": "c1", "command": sleep_cmd},
            {"name": "c2", "command": sleep_cmd},
            {"name": "c3", "command": sleep_cmd},
        ]),
    );
    args.insert("concurrency".to_owned(), json!(3));

    let stats = Arc::new(CallStats::default());
    let res = scope_call_stats(Arc::clone(&stats), run_checks(&args, ws.path())).await;
    assert!(!res.is_error, "run_checks failed: {}", res.text);
    assert!(res.text.contains("3/3 passed"), "unexpected: {}", res.text);

    let saved_us = stats.concurrency_saved_us.load(Ordering::Relaxed);
    assert!(
        saved_us >= 50_000,
        "S2: 3 parallel ~120ms checks must save >=50ms concurrency time, got {saved_us} us"
    );
    assert!(
        stats.raw_bytes.load(Ordering::Relaxed) > 0,
        "run_checks must record pre-truncation raw_bytes"
    );
    Ok(())
}

#[test]
fn multiprocess_concurrent_ndjson_burst_and_rotation_zero_corrupt_lines()
-> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_agy-fast-mcp");
    let ws = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    fs::write(ws.path().join("demo.rs"), "pub fn demo() -> i32 { 1 }\n")?;

    // Part A: 6 parallel real OS child processes emitting CLI telemetry concurrently.
    let mut children = Vec::new();
    for _ in 0..6 {
        let child = Command::new(bin)
            .env("AGY_FAST_CACHE_DIR", cache.path())
            .env("AGY_FAST_TELEMETRY", "1")
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .current_dir(ws.path())
            .args(["--cli", "outline", "demo.rs"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn_busy_retry()?;
        children.push(child);
    }
    for mut child in children {
        let st = child.wait()?;
        assert!(st.success(), "parallel cli child failed: {st:?}");
    }
    let mp_read = read_events(&test_paths(cache.path()));
    assert_eq!(
        mp_read.corrupt_lines, 0,
        "multi-process torn lines detected"
    );
    assert_eq!(mp_read.events.len(), 6);

    // Part B: 6 concurrent writers hammering tight rotation boundaries (1 KB segments, max 4).
    let rot_cache = tempfile::tempdir()?;
    let rot_paths = test_paths(rot_cache.path());
    let policy = RotationPolicy {
        max_segment_bytes: 1024,
        max_segments: 4,
        max_age_ms: 60_000,
    };
    let mut handles = Vec::new();
    for worker in 0..6u64 {
        let paths_clone = rot_paths.clone();
        handles.push(std::thread::spawn(move || {
            for seq in 0..40u64 {
                let ev = sample_event("batch_search", true, None, worker * 1000 + seq);
                if let Some(line) = serialize_event_bounded(&ev) {
                    let _ = append_line_strict(&paths_clone, &line, policy);
                }
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
    let rot_read = read_events(&rot_paths);
    assert_eq!(
        rot_read.corrupt_lines, 0,
        "concurrent rotation produced corrupt lines"
    );
    assert_ne!(rot_read.events.len(), 0);
    assert!(
        rot_read.files_read <= policy.max_segments + 1,
        "rotation leaked segments: files_read={}",
        rot_read.files_read
    );
    Ok(())
}

#[test]
fn doctor_json_exposes_telemetry_health_section() -> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_agy-fast-mcp");
    let ws = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    fs::write(ws.path().join("demo.rs"), "pub fn demo() -> i32 { 7 }\n")?;

    // Emit 1 real CLI event first.
    let cli = Command::new(bin)
        .env("AGY_FAST_CACHE_DIR", cache.path())
        .env("AGY_FAST_TELEMETRY", "1")
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .current_dir(ws.path())
        .args(["--cli", "outline", "demo.rs"])
        .output_busy_retry()?;
    assert!(cli.status.success());

    // doctor --json with telemetry enabled must report real calls & storageBytes.
    let doc_on = Command::new(bin)
        .env("AGY_FAST_CACHE_DIR", cache.path())
        .env("AGY_FAST_TELEMETRY", "1")
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .current_dir(ws.path())
        .args(["doctor", "--json"])
        .output_busy_retry()?;
    let on_json: Value = serde_json::from_slice(&doc_on.stdout)?;
    assert_eq!(
        on_json
            .pointer("/telemetry/enabled")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert!(
        on_json
            .pointer("/telemetry/calls")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            >= 1,
        "expected doctor telemetry.calls >= 1, got {on_json}"
    );
    assert!(
        on_json
            .pointer("/telemetry/storageBytes")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0,
        "expected doctor telemetry.storageBytes > 0, got {on_json}"
    );
    assert_eq!(
        on_json
            .pointer("/telemetry/corruptLines")
            .and_then(Value::as_u64),
        Some(0)
    );

    // doctor --json with telemetry disabled must report enabled=false and 0 calls.
    let doc_off = Command::new(bin)
        .env("AGY_FAST_CACHE_DIR", cache.path())
        .env("AGY_FAST_TELEMETRY", "0")
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .current_dir(ws.path())
        .args(["doctor", "--json"])
        .output_busy_retry()?;
    let off_json: Value = serde_json::from_slice(&doc_off.stdout)?;
    assert_eq!(
        off_json
            .pointer("/telemetry/enabled")
            .and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        off_json.pointer("/telemetry/calls").and_then(Value::as_u64),
        Some(0)
    );
    Ok(())
}

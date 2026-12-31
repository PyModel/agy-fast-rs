//! Telemetry must account for what it fails to record. Live reconciliation of transcripts against
//! the event store showed two blind spots: `droppedEvents` read the reader's own counter (always 0),
//! and a `session-start` run that injected nothing left no event at all.
//!
//! This file is its own test binary on purpose: `d1` drives the process-wide MCP background writer
//! and its drop counter, which no other test in this binary touches.

#![forbid(unsafe_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, CallStats, RotationPolicy, TELEMETRY_SCHEMA_VERSION, TelemetryEvent,
    TelemetryPaths, TelemetrySurface, append_line_strict, build_event, close_background,
    enqueue_mcp_event, flush_background, read_events, serialize_event_bounded,
};
use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

/// A temporary home whose path has no symlink, as the strict cache checks require.
fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

/// `agy-fast-mcp` confined to a synthetic home so no test reads or writes the real one.
fn agy(home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", if cfg!(windows) { "" } else { "/usr/bin:/bin" })
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY", "1");
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_CACHE_DIR",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_SPILL",
        "AGY_FAST_SPILL_DIR",
        "AGY_FAST_STABLE_PREFIX_ONLY",
        "AGY_FAST_EDITS_FORMAT",
        "AGY_FAST_HOST",
        "AGY_FAST_SWARM_RULES",
        "ANTIGRAVITY_APP_DATA_DIR",
        "ANTIGRAVITY_LS_VERSION",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn mcp_event(tool: &str, cwd: &Path) -> TelemetryEvent {
    build_event(
        TelemetrySurface::Mcp,
        tool,
        cwd,
        1_000,
        1,
        0,
        10,
        "",
        false,
        &CallStats::default(),
    )
}

fn telemetry_dir(home: &Path) -> PathBuf {
    home.join(".gemini/cache/agy-fast/telemetry")
}

fn session_start_events(home: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(telemetry_dir(home).join(ACTIVE_SEGMENT_NAME)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["tool"] == "session_start")
        .collect()
}

#[test]
fn d1_dropped_events_are_persisted_and_reported() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let dir = home.join("telemetry");
    let paths = TelemetryPaths {
        cache_dir: home.clone(),
        telemetry_dir: dir.clone(),
        strict_dirs: vec![dir.clone()],
    };

    // A regular file where the directory belongs makes every append fail. The events wait.
    fs::write(&dir, b"not a directory")?;
    for tool in ["batch_search", "read_slices", "run_checks"] {
        enqueue_mcp_event(mcp_event(tool, &home), paths.clone());
    }
    flush_background(Duration::from_secs(10));
    fs::remove_file(&dir)?;
    enqueue_mcp_event(mcp_event("apply_edits", &home), paths.clone());
    flush_background(Duration::from_secs(10));

    let read = read_events(&paths);
    let tools: Vec<&str> = read.events.iter().map(|e| e.tool.as_str()).collect();
    assert_eq!(
        tools,
        ["batch_search", "read_slices", "run_checks", "apply_edits"],
        "a store that comes back gets every event, in order"
    );
    assert!(read.events.iter().all(|e| e.dropped == 0));

    // A server that shuts down cannot wait any longer: these are lost, and the count is not.
    fs::rename(&dir, home.join("aside"))?;
    fs::write(&dir, b"not a directory")?;
    for _ in 0..2 {
        enqueue_mcp_event(mcp_event("read_slices", &home), paths.clone());
    }
    close_background(Duration::from_secs(10));
    fs::remove_file(&dir)?;
    fs::rename(home.join("aside"), &dir)?;
    enqueue_mcp_event(mcp_event("quick_outline", &home), paths.clone());
    flush_background(Duration::from_secs(10));
    let read = read_events(&paths);
    assert_eq!(read.events.len(), 5);
    assert_eq!(
        read.events[4].dropped, 2,
        "the next one carries the 2 lost events"
    );

    // Losses after the last recorded event: the server records one gap marker as it shuts down.
    for _ in 0..3 {
        let mut unusable = mcp_event("read_slices", &home);
        unusable.v = 0;
        enqueue_mcp_event(unusable, paths.clone());
    }
    close_background(Duration::from_secs(10));
    let read = read_events(&paths);
    assert_eq!(read.events.len(), 5, "a gap marker is not an event");
    assert_eq!(read.gap_markers.len(), 1, "one marker at shutdown");
    assert_eq!(read.gap_markers[0].dropped, 3);

    let out = agy(&home)
        .env("AGY_FAST_TELEMETRY_DIR", &dir)
        .args(["telemetry", "summary", "--json"])
        .output()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("5 dropped events"));
    let summary: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(summary["summary"]["coverage"], "partial");
    assert_eq!(
        summary["summary"]["droppedEvents"], 5,
        "summary reads drops from the store: {summary}"
    );
    assert_eq!(summary["summary"]["calls"], 5, "markers are not calls");
    assert_eq!(summary["summary"]["eventsTotal"], 5);
    Ok(())
}

#[test]
fn d3_a_torn_tail_from_a_short_write_does_not_swallow_the_next_event() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let dir = home.join("telemetry");
    let paths = TelemetryPaths {
        cache_dir: home.clone(),
        telemetry_dir: dir.clone(),
        strict_dirs: vec![dir.clone()],
    };
    let first = serialize_event_bounded(&mcp_event("batch_search", &home)).ok_or("serialize")?;
    assert!(append_line_strict(
        &paths,
        &first,
        RotationPolicy::default()
    ));
    // A full disk cuts a write short: the store ends in the middle of a record.
    let mut f = fs::OpenOptions::new()
        .append(true)
        .open(dir.join(ACTIVE_SEGMENT_NAME))?;
    write!(f, r#"{{"v":{TELEMETRY_SCHEMA_VERSION},"ts_ms":17978"#)?;
    drop(f);

    let next = serialize_event_bounded(&mcp_event("apply_edits", &home)).ok_or("serialize")?;
    assert!(append_line_strict(&paths, &next, RotationPolicy::default()));

    let read = read_events(&paths);
    let tools: Vec<_> = read.events.iter().map(|e| e.tool.as_str()).collect();
    assert_eq!(
        tools,
        ["batch_search", "apply_edits"],
        "the next record survives"
    );
    assert_eq!(read.corrupt_lines, 1, "only the fragment is corrupt");
    let raw = fs::read_to_string(dir.join(ACTIVE_SEGMENT_NAME))?;
    assert!(
        raw.lines().all(|l| !l.is_empty()),
        "the file format stays one record per line, no blank lines: {raw:?}"
    );
    Ok(())
}

fn run_session_start(
    home: &Path,
    stdin: Option<&[u8]>,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut child = agy(home)
        .arg("session-start")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut pipe) = child.stdin.take()
        && let Some(bytes) = stdin
    {
        pipe.write_all(bytes)?;
    }
    let out = child.wait_with_output()?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
fn d2_session_start_without_payload_records_one_failed_event() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let stdout = run_session_start(&home, None)?;
    assert_eq!(stdout.trim(), "{}", "fails open");
    let events = session_start_events(&home);
    assert_eq!(events.len(), 1, "one event per run: {events:?}");
    assert_eq!(events[0]["ok"], false);
    assert_eq!(events[0]["error_code"], "no_payload");
    Ok(())
}

#[test]
fn d2_session_start_without_a_workspace_records_one_failed_event() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let missing = home.join("gone");
    let payload = serde_json::json!({
        "workspacePaths": [missing.to_string_lossy()],
        "cwd": missing.to_string_lossy(),
    })
    .to_string();
    let stdout = run_session_start(&home, Some(payload.as_bytes()))?;
    assert_eq!(stdout.trim(), "{}", "fails open");
    let events = session_start_events(&home);
    assert_eq!(events.len(), 1, "one event per run: {events:?}");
    assert_eq!(events[0]["ok"], false);
    assert_eq!(events[0]["error_code"], "no_workspace");
    Ok(())
}

#[test]
fn d2_session_start_with_nothing_to_inject_records_one_ok_event() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("ws");
    fs::create_dir_all(&ws)?;
    let payload = serde_json::json!({ "workspacePaths": [ws.to_string_lossy()] }).to_string();
    let stdout = run_session_start(&home, Some(payload.as_bytes()))?;
    assert_eq!(stdout.trim(), "{}", "an empty workspace injects nothing");
    let events = session_start_events(&home);
    assert_eq!(events.len(), 1, "one event per run: {events:?}");
    assert_eq!(events[0]["ok"], true);
    assert!(events[0].get("emitted_bytes").is_none(), "nothing emitted");
    Ok(())
}

#[test]
fn d2_session_start_that_injects_a_snapshot_records_exactly_one_event() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("AGENTS.md"), "# Rules\nUse tabs.\n")?;
    let payload = serde_json::json!({ "workspacePaths": [ws.to_string_lossy()] }).to_string();
    let stdout = run_session_start(&home, Some(payload.as_bytes()))?;
    assert!(
        stdout.contains("injectSteps"),
        "snapshot injected: {stdout}"
    );
    let events = session_start_events(&home);
    assert_eq!(events.len(), 1, "one event per run: {events:?}");
    assert_eq!(events[0]["ok"], true);
    Ok(())
}

/// Messages of `apply_edits` name files, and a file name must not decide the error code.
#[test]
fn a_file_name_does_not_change_the_error_code() {
    use agy_fast::utils::telemetry::classify_error;

    for (text, expect) in [
        (
            "Write failed (changes rolled back): locked/corrupted.txt: Permission denied (os error 13)",
            "rollback_triggered",
        ),
        (
            "Write failed (rollback incomplete; inspect affected files before retrying):\n- Original write error: locked/timeout.txt: Permission denied (os error 13)",
            "rollback_triggered",
        ),
        (
            "Write failed (changes rolled back): src/timeout.rs: Permission denied (os error 13)",
            "rollback_triggered",
        ),
        (
            "Atomic edit aborted (0 files modified):\n- src/deadline.rs hunk #1: target text not found.",
            "hunk_miss",
        ),
        (
            "Atomic edit aborted (0 files modified):\n- src/cancelled.rs hunk #2: target text not found.",
            "hunk_miss",
        ),
        (
            "Atomic edit aborted (0 files modified):\n- a.rs: expectedRev mismatch\n- b.rs hunk #1: target text not found.",
            "rev_mismatch",
        ),
        (
            "Atomic edit aborted (0 files modified):\n- src/nested argument serialization corruption.rs hunk #1: target text not found.",
            "hunk_miss",
        ),
        ("verify command timed out after 60s", "timeout"),
    ] {
        let (code, _) = classify_error("apply_edits", text, true, false, false);
        assert_eq!(code.as_deref(), Some(expect), "{text}");
    }
}

/// Rejected arguments never ran. Field names in the message, such as `timeoutSec`, are no timeout.
#[test]
fn rejected_arguments_are_no_timeout() {
    use agy_fast::utils::telemetry::classify_error;

    let head = "Validation failed (0 files modified):\n- ";
    for (detail, expect) in [
        (
            "'verify' must be a command string or { command, cwd?, timeoutSec? } object.",
            "protocol_error",
        ),
        (
            "src/rollback.rs: must specify either non-empty 'hunks' or 'create'",
            "protocol_error",
        ),
        (
            "../deadline.rs: refusing to write outside workspace cwd (/w).",
            "outside_cwd",
        ),
        (
            "'verify.cwd' escapes workspace cwd (/w): ../timeout.",
            "outside_cwd",
        ),
    ] {
        let (code, _) = classify_error(
            "apply_edits",
            &format!("{head}{detail}"),
            true,
            false,
            false,
        );
        assert_eq!(code.as_deref(), Some(expect), "{detail}");
    }
}

#[test]
fn only_a_call_that_gave_an_answer_saves_round_trips() {
    use std::sync::atomic::Ordering;

    let saved = |is_error: bool, checks_failed: u32, rolled_back: bool| {
        let stats = CallStats::default();
        stats
            .rollback_triggered
            .store(rolled_back, Ordering::Relaxed);
        stats.checks_failed.store(checks_failed, Ordering::Relaxed);
        build_event(
            TelemetrySurface::Mcp,
            "run_checks",
            Path::new("/w"),
            1,
            5,
            1,
            1,
            "output",
            is_error,
            &stats,
        )
        .round_trips_saved
    };
    assert_eq!(saved(false, 0, false), 4);
    assert_eq!(saved(true, 1, false), 4, "a failed check is an answer");
    assert_eq!(
        saved(true, 0, false),
        0,
        "a failed call has to be made again"
    );
    assert_eq!(
        saved(true, 1, true),
        0,
        "a rolled back edit has to be made again"
    );
}

//! CLI contract for partial stores, retention and bounded invocation lists.

use std::fmt::Write as _;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output};

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, EventAttribution, HOOK_ATTRIBUTION_SEGMENT_NAME, HookOutcome,
    MAX_EVENT_LINE_BYTES, TELEMETRY_SCHEMA_VERSION, TelemetryEvent, TelemetryPaths,
    TelemetrySurface, read_events, serialize_event_bounded,
};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn agy(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"));
    cmd.current_dir(home)
        .env("PATH", "")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("GEMINI_HOME", home.join(".gemini"))
        .env("AGY_FAST_TELEMETRY_DIR", home.join("store"))
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_AUTO_UPDATE", "off");
    cmd
}

fn telemetry(home: &Path, args: &[&str]) -> std::io::Result<Output> {
    agy(home).arg("telemetry").args(args).output_busy_retry()
}

fn fixture(home: &Path, count: u64) -> std::io::Result<()> {
    let store = home.join("store");
    fs::create_dir(&store)?;
    // An async writer can append older events after newer ones.
    let mut lines = Vec::new();
    for i in (1..=count).rev() {
        let event = json!({
            "v": TELEMETRY_SCHEMA_VERSION, "ts_ms":i, "surface":"mcp", "tool":"batch_search",
            "ws":"ws:0123456789ab", "total_us": (count + 1 - i) * 5, "batch_size":1,
            "ok":false, "error_code":"tool_error",
        });
        writeln!(lines, "{event}")?;
    }
    fs::write(store.join(ACTIVE_SEGMENT_NAME), lines)
}

#[test]
fn reject_ignored_or_conflicting_prune_options_before_touching_either_stream() -> TestResult {
    let home = tempfile::tempdir()?;
    fixture(home.path(), 1)?;
    let store = home.path().join("store");
    let active = store.join(ACTIVE_SEGMENT_NAME);
    let hook = store.join(HOOK_ATTRIBUTION_SEGMENT_NAME);
    let rotated = store.join("events.older.jsonl");
    fs::File::create(&rotated)?
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))?;
    fs::write(&hook, "marker\n")?;
    for args in [
        ["prune", "--all", "--days", "7"].as_slice(),
        &["prune", "--days", "7", "--all"],
        &["prune", "--days", "7", "--days", "1"],
        &["prune", "--days", "18446744073709551615"],
        &["prune", "--all", "--all"],
        &["prune", "--all", "--tool", "batch_search"],
        &["prune", "--surface", "mcp", "--all"],
        &["prune", "--since", "1d"],
        &["prune", "--until", "today"],
        &["prune", "--limit", "1"],
    ] {
        let out = telemetry(home.path(), args)?;
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert!(active.exists() && hook.exists() && rotated.exists());
    }
    let out = telemetry(home.path(), &["prune", "--days", "7", "--json"])?;
    assert!(out.status.success(), "{out:?}");
    assert!(!rotated.exists());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout)?["remainingFiles"],
        2
    );
    let out = telemetry(home.path(), &["prune", "--all", "--json"])?;
    assert!(out.status.success(), "{out:?}");
    assert!(!active.exists() && !hook.exists());
    Ok(())
}

#[test]
fn invalid_store_override_never_redirects_prune_to_the_default_store() -> TestResult {
    let home = tempfile::tempdir()?;
    let cache = home.path().join("cache");
    let fallback = cache.join("telemetry");
    fs::create_dir_all(&fallback)?;
    let sentinel = fallback.join(ACTIVE_SEGMENT_NAME);
    fs::write(&sentinel, "untouched")?;
    for invalid in ["bad\nname", "   ", ""] {
        let out = agy(home.path())
            .env("AGY_FAST_CACHE_DIR", &cache)
            .env("AGY_FAST_TELEMETRY_DIR", invalid)
            .args(["telemetry", "prune", "--all"])
            .output_busy_retry()?;
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert_eq!(fs::read_to_string(&sentinel)?, "untouched");
    }
    let out = agy(home.path())
        .env_remove("AGY_FAST_TELEMETRY_DIR")
        .env("AGY_FAST_CACHE_DIR", " ")
        .args(["telemetry", "prune", "--all"])
        .output_busy_retry()?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    Ok(())
}

#[test]
fn unreadable_store_never_looks_empty_or_produces_a_partial_export() -> TestResult {
    let home = tempfile::tempdir()?;
    fs::write(home.path().join("store"), "not a directory")?;
    for subcmd in ["summary", "errors", "slow", "tail", "export", "prune"] {
        let out = telemetry(home.path(), &[subcmd])?;
        assert_eq!(out.status.code(), Some(1), "{subcmd}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("read errors"));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("No telemetry"));
    }
    for command in ["summary", "errors"] {
        let out = telemetry(home.path(), &[command, "--json"])?;
        assert_incomplete(&out);
        let result: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(result["readErrors"], 1);
        assert_eq!(
            result.get("summary").unwrap_or(&result)["coverage"],
            "unavailable"
        );
    }
    let doctor = agy(home.path())
        .args(["doctor", "--json"])
        .output_busy_retry()?;
    let report: Value = serde_json::from_slice(&doctor.stdout)?;
    assert_eq!(report["telemetry"]["readErrors"], 1);
    assert_eq!(report["telemetry"]["sources"][0]["readErrors"], 1);
    Ok(())
}

#[test]
fn malformed_and_oversized_lines_do_not_hide_later_records() -> TestResult {
    let home = tempfile::tempdir()?;
    fixture(home.path(), 1)?;
    let active = home.path().join("store").join(ACTIVE_SEGMENT_NAME);
    let mut bytes = vec![b'a'; 100_000];
    bytes.extend_from_slice(b"\r\n\xff\n");
    bytes.extend(fs::read(&active)?);
    fs::write(active, bytes)?;
    let out = telemetry(home.path(), &["summary", "--json"])?;
    assert_incomplete(&out);
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(report["summary"]["coverage"], "partial");
    assert_eq!(report["summary"]["corruptLines"], 2);
    assert_eq!(report["summary"]["calls"], 1);
    assert_eq!(report["sources"][0]["readErrors"], 0);
    Ok(())
}

#[test]
fn one_unreadable_segment_invalidates_the_export() -> TestResult {
    let home = tempfile::tempdir()?;
    fixture(home.path(), 1)?;
    fs::create_dir(home.path().join("store/events.older.jsonl"))?;
    let out = telemetry(home.path(), &["export"])?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(out.stdout, b"");
    assert!(String::from_utf8_lossy(&out.stderr).contains("read errors"));
    Ok(())
}

#[test]
fn partial_reads_return_complete_profiles_with_a_failure_status() -> TestResult {
    let home = tempfile::tempdir()?;
    fixture(home.path(), 1)?;
    let default = home.path().join(".gemini/cache/agy-fast");
    fs::create_dir_all(&default)?;
    fs::rename(home.path().join("store"), default.join("telemetry"))?;
    let other = home.path().join("other");
    fs::create_dir_all(other.join("cache/agy-fast"))?;
    fs::write(other.join("cache/agy-fast/telemetry"), "not a directory")?;
    for subcmd in ["export", "summary", "errors", "slow", "tail"] {
        let out = agy(home.path())
            .env_remove("AGY_FAST_CACHE_DIR")
            .env_remove("AGY_FAST_TELEMETRY_DIR")
            .env("GEMINI_HOME", &other)
            .args(["telemetry", subcmd, "--json", "--tool", "batch_search"])
            .output_busy_retry()?;
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("incomplete"));
        let payload: Value = serde_json::from_slice(&out.stdout)?;
        assert!(payload.to_string().contains("batch_search"), "{subcmd}");
        if subcmd == "summary" {
            assert_eq!(payload["readErrors"], 1);
            assert_eq!(payload["recommendations"], json!([]));
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn failed_deletion_counts_remaining_file_and_returns_failure() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir()?;
    fixture(home.path(), 1)?;
    let store = home.path().join("store");
    let segment = store.join(ACTIVE_SEGMENT_NAME);
    let size = fs::metadata(&segment)?.len();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o500))?;
    let out = telemetry(home.path(), &["prune", "--all", "--json"])?;
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700))?;
    assert!(
        segment.exists(),
        "prune requires an unprivileged test runner"
    );
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(out.status.code(), Some(1), "{report}");
    assert_eq!(report["failedRemovals"], 1);
    assert_eq!(report["remainingFiles"], 1);
    assert_eq!(report["remainingBytes"], size);
    assert_eq!(report["removedFiles"], 0);
    assert_eq!(report["freedBytes"], 0);
    Ok(())
}

#[test]
fn errors_and_slow_have_independent_limits_from_summary_samples() -> TestResult {
    let home = tempfile::tempdir()?;
    fixture(home.path(), 510)?;
    let invoke = |args: &[&str]| -> Result<Value, Box<dyn std::error::Error>> {
        let out = telemetry(home.path(), args)?;
        assert!(out.status.success(), "{out:?}");
        Ok(serde_json::from_slice(&out.stdout)?)
    };
    let summary = invoke(&["summary", "--json"])?;
    assert_eq!(
        summary["summary"]["recentErrors"]
            .as_array()
            .ok_or("errors")?
            .len(),
        25
    );
    assert_eq!(
        summary["summary"]["slowest"]
            .as_array()
            .ok_or("slow")?
            .len(),
        20
    );
    for (limit, expected) in [("1", 1), ("30", 30), ("501", 500)] {
        let errors = invoke(&["errors", "--limit", limit, "--json"])?;
        let slow = invoke(&["slow", "--limit", limit, "--json"])?;
        assert_eq!(errors["errors"], 510);
        for rows in [&errors["recentErrors"], &slow] {
            assert_eq!(rows.as_array().ok_or("samples")?.len(), expected);
        }
        assert_eq!(errors["recentErrors"][0]["tsMs"], 510);
        assert_eq!(errors["recentErrors"][expected - 1]["tsMs"], 511 - expected);
        assert_eq!(slow[0]["tsMs"], 1);
        assert_eq!(slow[expected - 1]["tsMs"], expected);
    }
    Ok(())
}

#[test]
fn single_store_tail_uses_timestamps_not_append_order() -> TestResult {
    let home = tempfile::tempdir()?;
    fixture(home.path(), 30)?;
    let out = telemetry(home.path(), &["tail", "--limit", "2", "--json"])?;
    assert!(out.status.success(), "{out:?}");
    let rows: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(rows[0]["ts_ms"], 29);
    assert_eq!(rows[1]["ts_ms"], 30);
    Ok(())
}

#[test]
fn time_filters_allow_a_single_instant_but_reject_reversed_windows() -> TestResult {
    let home = tempfile::tempdir()?;
    let end = "2026-01-01T00:00:00Z";
    for (start, status) in [(end, 0), ("2026-01-01T00:00:01Z", 1)] {
        let out = telemetry(
            home.path(),
            &["errors", "--since", start, "--until", end, "--json"],
        )?;
        assert_eq!(out.status.code(), Some(status), "{out:?}");
    }
    Ok(())
}

#[test]
fn unresolved_store_is_visible_in_both_reports() -> TestResult {
    let home = tempfile::tempdir()?;
    for (command, key) in [
        ("dashboard", "telemetryReadErrors"),
        ("doctor", "readErrors"),
    ] {
        for (flag, errors) in [(None, 1), (Some("1"), 1), (Some("0"), 0)] {
            let mut cmd = agy(home.path());
            cmd.env_remove("AGY_FAST_TELEMETRY");
            if let Some(value) = flag {
                cmd.env("AGY_FAST_TELEMETRY", value);
            }
            let out = cmd
                .env("AGY_FAST_TELEMETRY_DIR", "bad\nname")
                .args([command, "--json"])
                .output_busy_retry()?;
            let report: Value = serde_json::from_slice(&out.stdout)?;
            assert_eq!(report["telemetry"][key], errors, "{command} {flag:?}");
        }
    }
    Ok(())
}

#[test]
fn incompatible_records_are_separate_from_malformed_lines_until_pruned() -> TestResult {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let store = root.join("store");
    fs::create_dir(&store)?;
    let non_segment = store.join("notes.txt");
    fs::write(&non_segment, "keep me\n")?;
    let legacy_v1 = r#"{"v":1,"ts_ms":1,"surface":"mcp","tool":"apply_edits","ws":"old","total_us":10,"ok":false,"error_code":"tool_error"}"#;
    let legacy_v2 = r#"{"v":2,"ts_ms":2,"surface":"mcp","tool":"batch_search","ws":"old","total_us":10,"ok":true}"#;
    fs::write(
        store.join(ACTIVE_SEGMENT_NAME),
        format!("{legacy_v1}\n{legacy_v2}\n"),
    )?;
    let bad_hook = format!(
        r#"{{"v":{TELEMETRY_SCHEMA_VERSION},"ts_ms":1,"surface":"hook","tool":"hook_attribution","ws":"old","total_us":0,"ok":true,"observed_tool":"batch_search"}}"#
    );
    fs::write(
        store.join(HOOK_ATTRIBUTION_SEGMENT_NAME),
        format!("{bad_hook}\n"),
    )?;
    let summary = |complete: bool| -> Result<Value, Box<dyn std::error::Error>> {
        let out = telemetry(root, &["summary", "--json"])?;
        if complete {
            assert!(out.status.success(), "{out:?}");
        } else {
            assert_incomplete(&out);
        }
        Ok(serde_json::from_slice::<Value>(&out.stdout)?["summary"].clone())
    };
    let before = summary(false)?;
    assert_eq!(before["calls"], 0);
    assert_eq!(before["filesRead"], 2);
    assert_eq!(before["corruptLines"], 1);
    assert_eq!(before["unsupportedLines"], 2);
    assert_eq!(before["coverage"], "unavailable");
    fs::write(root.join("sample.rs"), "fn example() {}\n")?;
    let out = agy(root)
        .args(["--cli", "slice", "sample.rs:1-1"])
        .output_busy_retry()?;
    assert!(out.status.success(), "{out:?}");
    let with_call = summary(false)?;
    assert_eq!(with_call["calls"], 1);
    assert_eq!(with_call["filesRead"], 2);
    assert_eq!(with_call["corruptLines"], 1);
    assert_eq!(with_call["unsupportedLines"], 2);
    assert_eq!(with_call["coverage"], "partial");
    let out = telemetry(root, &["prune", "--all", "--json"])?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout)?["removedFiles"],
        2
    );
    let after = summary(true)?;
    assert_eq!(after["calls"], 0);
    assert_eq!(after["filesRead"], 0);
    assert_eq!(after["corruptLines"], 0);
    assert_eq!(after["unsupportedLines"], 0);
    assert_eq!(after["coverage"], "complete");
    assert_eq!(fs::read_to_string(&non_segment)?, "keep me\n");
    Ok(())
}

#[test]
fn unsupported_versions_never_enter_a_current_stream() -> TestResult {
    let home = tempfile::tempdir()?;
    let store = home.path().join("store");
    fs::create_dir(&store)?;
    let mut data = Vec::new();
    let mut event = TelemetryEvent::gap_marker("ws:test".to_owned(), 43);
    for version in [0, 1, 2, TELEMETRY_SCHEMA_VERSION + 1, u8::MAX] {
        event.v = version;
        assert!(serialize_event_bounded(&event).is_none());
        writeln!(data, "{}", serde_json::to_string(&event)?)?;
    }
    event.v = TELEMETRY_SCHEMA_VERSION;
    writeln!(
        data,
        "{}",
        serialize_event_bounded(&event).ok_or("missing event")?
    )?;
    fs::write(store.join(ACTIVE_SEGMENT_NAME), data)?;
    let report = telemetry(home.path(), &["summary", "--json"])?;
    assert_incomplete(&report);
    let data: Value = serde_json::from_slice(&report.stdout)?;
    assert_eq!(data["summary"]["corruptLines"], 0);
    assert_eq!(data["summary"]["unsupportedLines"], 5);
    assert_eq!(data["summary"]["droppedEvents"], 43);
    Ok(())
}

#[test]
fn record_limit_excludes_only_line_endings_and_recovers_at_the_next_line() -> TestResult {
    let home = tempfile::tempdir()?;
    let store = home.path().join("store");
    fs::create_dir(&store)?;
    let event = TelemetryEvent::gap_marker("ws:test".to_owned(), 7);
    let line = serde_json::to_string(&event)?;
    let padded = format!("{line:MAX_EVENT_LINE_BYTES$}");
    fs::write(
        store.join(ACTIVE_SEGMENT_NAME),
        format!("{padded}\r\n{padded} \n{line}\n"),
    )?;
    let report = telemetry(home.path(), &["summary", "--json"])?;
    assert_incomplete(&report);
    let data: Value = serde_json::from_slice(&report.stdout)?;
    assert_eq!(data["summary"]["corruptLines"], 1);
    assert_eq!(data["summary"]["droppedEvents"], 14);
    Ok(())
}

#[test]
fn attribution_requires_a_real_hook_and_an_observed_transport() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = dir.path().join("store");
    fs::create_dir(&store)?;
    let mut data = Vec::new();
    let marker = TelemetryEvent::hook_attribution(
        dir.path(),
        "read_slices",
        TelemetrySurface::Cli,
        &EventAttribution::default(),
    );
    let cli = Some(TelemetrySurface::Cli);
    for (surface, transport, tool) in [
        (TelemetrySurface::Hook, None, Some("read_slices")),
        (
            TelemetrySurface::Hook,
            Some(TelemetrySurface::Hook),
            Some("read_slices"),
        ),
        (TelemetrySurface::Mcp, cli, Some("read_slices")),
        (TelemetrySurface::Hook, cli, None),
        (TelemetrySurface::Hook, cli, Some(" ")),
    ] {
        let mut invalid = marker.clone();
        invalid.surface = surface;
        invalid.observed_surface = transport;
        invalid.observed_tool = tool.map(str::to_owned);
        assert!(serialize_event_bounded(&invalid).is_none());
        writeln!(data, "{}", serde_json::to_string(&invalid)?)?;
    }
    writeln!(
        data,
        "{}",
        serialize_event_bounded(&marker).ok_or("missing marker")?
    )?;
    fs::write(store.join(HOOK_ATTRIBUTION_SEGMENT_NAME), data)?;
    let report = telemetry(dir.path(), &["summary", "--json"])?;
    assert_incomplete(&report);
    let data: Value = serde_json::from_slice(&report.stdout)?;
    assert_eq!(data["summary"]["corruptLines"], 5);
    assert_eq!(data["summary"]["calls"], 0);
    Ok(())
}

fn assert_incomplete(out: &Output) {
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("incomplete telemetry"),
        "{out:?}"
    );
}

#[test]
fn incompatible_only_and_mixed_stores_never_report_a_clean_window() -> TestResult {
    let home = tempfile::tempdir()?;
    let root = home.path();
    fixture(root, 1)?;
    let file = root.join("store").join(ACTIVE_SEGMENT_NAME);
    let current = fs::read_to_string(&file)?;
    for (records, status, count) in [("", "unavailable", 0), (current.as_str(), "partial", 1)] {
        let original = format!("{{\"v\":1}}\n{{\"v\":65536,\"tool\":42}}\n{records}");
        fs::write(&file, &original)?;
        for command in ["errors", "summary", "slow", "tail", "export"] {
            let out = telemetry(root, &[command, "--json"])?;
            assert_incomplete(&out);
            assert!(String::from_utf8_lossy(&out.stderr).contains("2 unsupported"));
            if command == "export" {
                assert_eq!(String::from_utf8(out.stdout)?.lines().count(), count);
                continue;
            }
            let json: Value = serde_json::from_slice(&out.stdout)?;
            if matches!(command, "slow" | "tail") {
                assert_eq!(json.as_array().map(Vec::len), Some(count));
                continue;
            }
            let result = if command == "summary" {
                assert_eq!(json["recommendations"], json!([]));
                assert_eq!(json["sources"][0]["unsupportedLines"], 2);
                &json["summary"]
            } else {
                &json
            };
            assert_eq!(result["errors"], count);
            assert_eq!(result["coverage"], status);
            assert_eq!(result["unsupportedLines"], 2);
            assert_eq!(result["corruptLines"], 0);
        }
        let text = telemetry(root, &["errors", "--tool", "read_slices"])?;
        assert_incomplete(&text);
        assert!(!String::from_utf8(text.stdout)?.contains("No telemetry errors"));
        let doctor = agy(root).args(["doctor", "--json"]).output_busy_retry()?;
        let report: Value = serde_json::from_slice(&doctor.stdout)?;
        assert_eq!(report["telemetry"]["coverage"], status);
        assert_eq!(report["telemetry"]["unsupportedLines"], 2);
        let dashboard = agy(root)
            .args(["dashboard", "--json"])
            .output_busy_retry()?;
        assert!(dashboard.status.success());
        let snap: Value = serde_json::from_slice(&dashboard.stdout)?;
        assert_eq!(snap["telemetry"]["summary"]["unsupportedLines"], 2);
        assert_eq!(snap["telemetry"]["summary"]["coverage"], status);
        assert_eq!(snap["telemetry"]["sources"][0]["unsupportedLines"], 2);
        assert_eq!(fs::read_to_string(&file)?, original);
    }
    Ok(())
}

#[test]
fn invalid_session_keys_never_reach_summary_or_export() -> TestResult {
    let home = tempfile::tempdir()?;
    let root = home.path();
    fixture(root, 1)?;
    let path = root.join("store").join(ACTIVE_SEGMENT_NAME);
    let mut row: Value = serde_json::from_slice(&fs::read(&path)?)?;
    row["session_key"] = json!("0123456789abcdef");
    row["root_session_key"] = json!("abcdef0123456789");
    let mut stream = format!("{row}\n");
    for field in ["session_key", "root_session_key"] {
        for key in ["", "invalid-key", "0123456789abcdeg", "0123456789abcdef0"] {
            let mut malformed = row.clone();
            malformed[field] = json!(key);
            writeln!(stream, "{malformed}")?;
        }
    }
    fs::write(&path, &stream)?;
    let report = telemetry(root, &["summary", "--json"])?;
    assert_incomplete(&report);
    let summary = &serde_json::from_slice::<Value>(&report.stdout)?["summary"];
    assert_eq!(summary["coverage"], "partial");
    assert_eq!(summary["corruptLines"], 8);
    assert_eq!(summary["calls"], 1);
    assert_eq!(summary["attribution"]["sessionCorrelatedCalls"], 1);
    assert_eq!(
        summary["attribution"]["sessionHealth"]["callsWithSession"],
        1
    );
    let out = telemetry(root, &["export"])?;
    assert_incomplete(&out);
    let exported: Value = serde_json::from_slice(&out.stdout)?;
    for field in ["session_key", "root_session_key"] {
        assert_eq!(exported[field], row[field]);
        let mut invalid = row.clone();
        invalid[field] = json!("invalid-key");
        assert!(serialize_event_bounded(&serde_json::from_value(invalid)?).is_none());
    }
    assert_eq!(fs::read_to_string(&path)?, stream);
    Ok(())
}

#[test]
fn disabled_recording_keeps_history_without_tuning_it() -> TestResult {
    let home = tempfile::tempdir()?;
    fixture(home.path(), 5)?;
    for enabled in [true, false] {
        let out = agy(home.path())
            .env("AGY_FAST_TELEMETRY", if enabled { "1" } else { "0" })
            .args(["telemetry", "summary", "--json"])
            .output_busy_retry()?;
        assert!(out.status.success());
        let report: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(report["enabled"], enabled);
        assert_eq!(report["summary"]["calls"], 5);
        let recs = report["recommendations"]
            .as_array()
            .ok_or("expected array")?;
        if enabled {
            assert!(recs.iter().any(|r| r["id"] == "telemetry-low-batch-search"));
        } else {
            assert_eq!(report["recommendations"], json!([]));
        }
    }
    Ok(())
}

#[test]
fn hook_exit_numbers_and_legacy_attribution_agree() -> TestResult {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let cases = [
        (json!(1), "failed"),
        (json!(1.0), "failed"),
        (json!(-2.0), "failed"),
        (json!(0.0), "success"),
        (json!(0.5), "unknown"),
    ];
    for (code, _) in &cases {
        let payload = json!({
            "hookEventName":"PostToolUse","conversationId":"session","modelName":"test-model",
            "toolCall":{"name":"mcp_agy-fast_fast_read_slices","requestId":"req","args":{}},
            "toolResult":{"exitCode":code},"cwd":root
        });
        let mut child = agy(root)
            .arg("routing-hook")
            .stdout(std::process::Stdio::null())
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("missing pipe")?
            .write_all(payload.to_string().as_bytes())?;
        assert!(child.wait()?.success());
    }
    let file = root.join("store").join(HOOK_ATTRIBUTION_SEGMENT_NAME);
    let rows: Vec<Value> = fs::read_to_string(&file)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(rows.len(), cases.len());
    for (row, (_, expected)) in rows.iter().zip(cases) {
        assert_eq!(row["observed_outcome"], expected);
    }
    let out = telemetry(root, &["summary", "--json"])?;
    assert!(out.status.success());
    let data: Value = serde_json::from_slice(&out.stdout)?;
    let attr = &data["summary"]["attribution"];
    assert_eq!(attr["sessionHealth"]["hookFailed"], 3);
    assert_eq!(attr["sessionHealth"]["hookUnknown"], 1);
    assert_eq!(attr["hookSessionCorrelatedCalls"], 2);
    // Bare TelemetryEvent no longer accepts failed_* aliases globally; read_events restores
    // them strictly for failed hook_attribution rows so outcome-unaware readers skip them.
    let store = root.join("store");
    let read = read_events(&TelemetryPaths {
        cache_dir: store.clone(),
        telemetry_dir: store.clone(),
        strict_dirs: vec![store],
    });
    assert_eq!(read.hook_attributions.len(), rows.len());
    for row in &rows[..3] {
        assert!(row.get("session_key").is_none() && row.get("model").is_none());
        let decoded: TelemetryEvent = serde_json::from_value(row.clone())?;
        assert!(
            decoded.session_key.is_none()
                && decoded.model.is_none()
                && decoded.request_key.is_some()
        );
    }
    let failed_reads: Vec<_> = read
        .hook_attributions
        .iter()
        .filter(|ev| ev.observed_outcome == Some(HookOutcome::Failed))
        .collect();
    assert_eq!(failed_reads.len(), 3);
    assert!(
        failed_reads
            .iter()
            .all(|ev| ev.session_key.is_some() && ev.model.is_some() && ev.request_key.is_some())
    );
    Ok(())
}

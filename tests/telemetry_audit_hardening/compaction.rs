//! Integration tests for legacy compaction, lock safety, source retention, and strict `FailedHook` decoding.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, HOOK_ATTRIBUTION_SEGMENT_NAME, MAX_EVENT_LINE_BYTES,
    TELEMETRY_SCHEMA_VERSION, TelemetryPaths, prune_legacy_telemetry, prune_telemetry, read_events,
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

fn agy_multi(home: &Path, gemini_home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"));
    cmd.current_dir(home)
        .env("PATH", "")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("GEMINI_HOME", gemini_home)
        .env_remove("AGY_FAST_TELEMETRY_DIR")
        .env_remove("AGY_FAST_CACHE_DIR")
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_AUTO_UPDATE", "off");
    cmd
}

fn paths_for(dir: &Path) -> TelemetryPaths {
    TelemetryPaths {
        cache_dir: dir.to_path_buf(),
        telemetry_dir: dir.to_path_buf(),
        strict_dirs: vec![dir.to_path_buf()],
    }
}

fn v3_event(ts_ms: u64, tool: &str, ok: bool) -> Value {
    json!({
        "v": TELEMETRY_SCHEMA_VERSION,
        "ts_ms": ts_ms,
        "surface": "mcp",
        "tool": tool,
        "ws": "ws:0123456789ab",
        "total_us": 100,
        "batch_size": 1,
        "ok": ok,
    })
}

fn v3_hook(ts_ms: u64, outcome: &str, ok: bool) -> Value {
    json!({
        "v": TELEMETRY_SCHEMA_VERSION,
        "ts_ms": ts_ms,
        "surface": "hook",
        "tool": "hook_attribution",
        "ws": "ws:0123456789ab",
        "total_us": 0,
        "batch_size": 1,
        "ok": ok,
        "observed_tool": "batch_search",
        "observed_surface": "mcp",
        "observed_outcome": outcome,
    })
}

fn assert_json_ok(out: &Output) -> Result<Value, Box<dyn std::error::Error>> {
    assert!(out.status.success(), "{out:?}");
    Ok(serde_json::from_slice(&out.stdout)?)
}

#[test]
fn prune_legacy_compacts_mixed_and_isolated_stores_to_complete() -> TestResult {
    let home = tempfile::tempdir()?;
    let primary = home.path().join(".gemini/cache/agy-fast/telemetry");
    let isolated_gemini = home.path().join("isolated-gemini");
    let isolated = isolated_gemini.join("cache/agy-fast/telemetry");
    fs::create_dir_all(&primary)?;
    fs::create_dir_all(&isolated)?;

    let legacy_v1 = r#"{"v":1,"ts_ms":1,"tool":"old"}"#;
    let legacy_v2 = r#"{"v":2,"ts_ms":2,"surface":"mcp","tool":"batch_search"}"#;
    let current = v3_event(10, "batch_search", true);
    let mut hook = v3_hook(11, "success", true);
    hook["model"] = json!("gemini-4-carbon-medium");
    hook["session_key"] = json!("0123456789abcdef");

    fs::write(
        primary.join(ACTIVE_SEGMENT_NAME),
        format!("{legacy_v1}\r\n{current}\n{legacy_v2}\n"),
    )?;
    fs::write(
        primary.join(HOOK_ATTRIBUTION_SEGMENT_NAME),
        format!("{legacy_v1}\n{hook}\n"),
    )?;
    fs::write(isolated.join(ACTIVE_SEGMENT_NAME), format!("{legacy_v2}\n"))?;
    let note_path = primary.join("notes.txt");
    fs::write(&note_path, "keep me\n")?;

    let before = agy_multi(home.path(), &isolated_gemini)
        .args(["telemetry", "summary", "--json"])
        .output_busy_retry()?;
    assert_eq!(before.status.code(), Some(1), "{before:?}");
    let before_err = String::from_utf8_lossy(&before.stderr);
    assert!(
        before_err
            .contains("Reload older MCP sessions, then run `agy-fast telemetry prune --legacy`"),
        "expected legacy hint in stderr: {before_err}"
    );
    let before_json: Value = serde_json::from_slice(&before.stdout)?;
    assert_eq!(before_json["summary"]["coverage"], "partial");
    assert_eq!(before_json["summary"]["unsupportedLines"], 4);

    let pruned = agy_multi(home.path(), &isolated_gemini)
        .args(["telemetry", "prune", "--legacy", "--json"])
        .output_busy_retry()?;
    let report = assert_json_ok(&pruned)?;
    assert_eq!(report["compactedFiles"], 2);
    assert_eq!(report["removedFiles"], 1);
    assert_eq!(report["removedLegacyLines"], 4);
    assert_eq!(report["remainingFiles"], 2);
    assert_eq!(report["readErrors"], 0);
    assert_eq!(report["failedRemovals"], 0);
    assert!(primary.join(ACTIVE_SEGMENT_NAME).exists());
    assert!(primary.join(HOOK_ATTRIBUTION_SEGMENT_NAME).exists());
    let primary_jsonl: Vec<String> = fs::read_dir(&primary)?
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        })
        .collect();
    assert_eq!(primary_jsonl.len(), 2, "{primary_jsonl:?}");
    assert!(!isolated.join(ACTIVE_SEGMENT_NAME).exists());
    assert_eq!(fs::read_to_string(&note_path)?, "keep me\n");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for entry in fs::read_dir(&primary)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if Path::new(&name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
            {
                assert_eq!(entry.metadata()?.permissions().mode() & 0o777, 0o600);
            }
        }
    }

    let after = agy_multi(home.path(), &isolated_gemini)
        .args(["telemetry", "summary", "--json"])
        .output_busy_retry()?;
    let after_json = assert_json_ok(&after)?;
    assert_eq!(after_json["summary"]["coverage"], "complete");
    assert_eq!(after_json["summary"]["unsupportedLines"], 0);
    assert_eq!(after_json["summary"]["corruptLines"], 0);
    assert_eq!(after_json["summary"]["calls"], 1);
    assert_eq!(
        after_json["summary"]["attribution"]["hookAttributedCalls"],
        1
    );
    Ok(())
}

#[test]
fn prune_legacy_preserves_corrupt_and_oversized_lines_and_suppresses_hint() -> TestResult {
    let home = tempfile::tempdir()?;
    let store = home.path().join("store");
    fs::create_dir(&store)?;
    let oversized = "x".repeat(MAX_EVENT_LINE_BYTES + 200);
    let current = v3_event(20, "read_slices", true);
    fs::write(
        store.join(ACTIVE_SEGMENT_NAME),
        format!("{{\"v\":1}}\n{{bad-json\n{oversized}\n{current}\n"),
    )?;

    let before = agy(home.path())
        .args(["telemetry", "summary", "--json"])
        .output_busy_retry()?;
    assert_eq!(before.status.code(), Some(1), "{before:?}");
    let before_err = String::from_utf8_lossy(&before.stderr);
    assert!(
        !before_err.contains("prune --legacy"),
        "hint must stay off when corrupt lines are present: {before_err}"
    );

    let text_prune = agy(home.path())
        .args(["telemetry", "prune", "--legacy"])
        .output_busy_retry()?;
    assert!(text_prune.status.success(), "{text_prune:?}");
    let stdout = String::from_utf8_lossy(&text_prune.stdout);
    assert!(stdout.contains("1 legacy telemetry record(s)"), "{stdout}");
    // The stream lock is never unlinked. Prune leaves it as a private regular file.
    let lock = fs::symlink_metadata(store.join(".rotate.lock"))?;
    assert!(lock.is_file(), "{lock:?}");
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&lock.permissions()) & 0o777,
        0o600
    );

    let after = agy(home.path())
        .args(["telemetry", "summary", "--json"])
        .output_busy_retry()?;
    assert_eq!(after.status.code(), Some(1), "{after:?}");
    let after_json: Value = serde_json::from_slice(&after.stdout)?;
    assert_eq!(after_json["summary"]["unsupportedLines"], 0);
    assert_eq!(after_json["summary"]["corruptLines"], 2);
    assert_eq!(after_json["summary"]["calls"], 1);
    assert_eq!(after_json["summary"]["coverage"], "partial");
    Ok(())
}

#[test]
fn malformed_legacy_rows_survive_pruning_verbatim() -> TestResult {
    let home = tempfile::tempdir()?;
    let store = home.path().join("store");
    fs::create_dir(&store)?;
    let active = store.join(ACTIVE_SEGMENT_NAME);
    let malformed =
        b"{\"v\":1,\"tool\":\"\xff\"}\r\n{\"v\":2,\"extra\":[\"\\ud800\"]}\n{\"v\":1,\"v\":3}\n";
    fs::write(&active, [b"{\"v\":1}\n".as_slice(), malformed].concat())?;
    let hooks = store.join(HOOK_ATTRIBUTION_SEGMENT_NAME);
    let invalid_hook = b"{\"v\":2,\"extra\":{\"name\":\"\xff\"}}";
    fs::write(&hooks, invalid_hook)?;

    let before = agy(home.path())
        .args(["telemetry", "summary", "--json"])
        .output_busy_retry()?;
    let summary: Value = serde_json::from_slice(&before.stdout)?;
    let output = agy(home.path())
        .args(["telemetry", "prune", "--legacy", "--json"])
        .output_busy_retry()?;
    let report = assert_json_ok(&output)?;
    assert_eq!(fs::read(&active)?, malformed);
    assert_eq!(fs::read(&hooks)?, invalid_hook);
    assert_eq!(report["removedLegacyLines"], 1);
    assert_eq!(report["removedFiles"], 0);
    assert_eq!(summary["summary"]["corruptLines"], 4);
    assert_eq!(summary["summary"]["unsupportedLines"], 1);
    assert!(!String::from_utf8_lossy(&before.stderr).contains("prune --legacy"));
    Ok(())
}

#[test]
fn schema_hint_distinguishes_legacy_and_newer_stores() -> TestResult {
    let home = tempfile::tempdir()?;
    let primary = home.path().join(".gemini/cache/agy-fast/telemetry");
    let isolated_home = home.path().join("isolated");
    let isolated = isolated_home.join("cache/agy-fast/telemetry");
    fs::create_dir_all(&primary)?;
    fs::create_dir_all(&isolated)?;
    let newer = json!({"v": TELEMETRY_SCHEMA_VERSION + 1});
    fs::write(primary.join(ACTIVE_SEGMENT_NAME), format!("{newer}\n"))?;
    for mixed in [false, true] {
        if mixed {
            fs::write(isolated.join(HOOK_ATTRIBUTION_SEGMENT_NAME), "{\"v\":1}\n")?;
        }
        let out = agy_multi(home.path(), &isolated_home)
            .args(["telemetry", "summary", "--json"])
            .output_busy_retry()?;
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let stderr = String::from_utf8(out.stderr)?;
        assert_eq!(stderr.contains("prune --legacy"), mixed, "{stderr}");
        assert!(stderr.contains("Upgrade agy-fast"), "{stderr}");
    }
    Ok(())
}

#[test]
fn prune_legacy_rejects_invalid_flags_and_overrides() -> TestResult {
    let home = tempfile::tempdir()?;
    let store = home.path().join("store");
    fs::create_dir(&store)?;
    let active = store.join(ACTIVE_SEGMENT_NAME);
    fs::write(&active, "{\"v\":1}\n")?;

    for args in [
        ["summary", "--legacy"].as_slice(),
        &["errors", "--legacy"],
        &["slow", "--legacy"],
        &["tail", "--legacy"],
        &["export", "--legacy"],
        &["prune", "--legacy", "--all"],
        &["prune", "--all", "--legacy"],
        &["prune", "--legacy", "--days", "7"],
        &["prune", "--days", "7", "--legacy"],
        &["prune", "--legacy", "--legacy"],
    ] {
        let out = agy(home.path())
            .arg("telemetry")
            .args(args)
            .output_busy_retry()?;
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert_eq!(fs::read_to_string(&active)?, "{\"v\":1}\n");
    }

    let cache = home.path().join("cache");
    let default_store = cache.join("telemetry");
    fs::create_dir_all(&default_store)?;
    let sentinel = default_store.join(ACTIVE_SEGMENT_NAME);
    fs::write(&sentinel, "{\"v\":1}\n")?;
    let bad = agy(home.path())
        .env("AGY_FAST_CACHE_DIR", &cache)
        .env("AGY_FAST_TELEMETRY_DIR", "bad\npath")
        .args(["telemetry", "prune", "--legacy"])
        .output_busy_retry()?;
    assert_eq!(bad.status.code(), Some(1), "{bad:?}");
    assert_eq!(fs::read_to_string(&sentinel)?, "{\"v\":1}\n");

    let missing = home.path().join("missing-store");
    let empty_report = prune_legacy_telemetry(&paths_for(&missing));
    assert_eq!(empty_report.read_errors, 0);
    assert_eq!(empty_report.removed_files, 0);
    assert_eq!(empty_report.compacted_files, 0);
    assert_eq!(empty_report.removed_legacy_lines, 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn prune_legacy_refuses_symlink_store() -> TestResult {
    let home = tempfile::tempdir()?;
    let real = home.path().join("real");
    let link = home.path().join("link");
    fs::create_dir(&real)?;
    fs::write(real.join(ACTIVE_SEGMENT_NAME), "{\"v\":1}\n")?;
    std::os::unix::fs::symlink(&real, &link)?;
    let report = prune_legacy_telemetry(&paths_for(&link));
    assert_eq!(report.read_errors, 1);
    assert_eq!(report.removed_files, 0);
    assert!(real.join(ACTIVE_SEGMENT_NAME).exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn prune_all_removes_a_segment_that_its_owner_cannot_read() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir()?;
    let store = fs::canonicalize(home.path())?.join("store");
    fs::create_dir(&store)?;
    let segment = store.join(ACTIVE_SEGMENT_NAME);
    fs::write(&segment, format!("{}\n", v3_event(20, "read_slices", true)))?;
    fs::set_permissions(&segment, fs::Permissions::from_mode(0o000))?;

    let out = agy(home.path())
        .args(["telemetry", "prune", "--all", "--json"])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    assert!(!segment.exists(), "{out:?}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn compaction_under_a_strict_umask_leaves_a_segment_that_accepts_appends() -> TestResult {
    use agy_fast::utils::telemetry::{RotationPolicy, append_line_strict};
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir()?;
    let store = fs::canonicalize(home.path())?.join("store");
    fs::create_dir(&store)?;
    let segment = store.join(ACTIVE_SEGMENT_NAME);
    fs::write(
        &segment,
        format!("{{\"v\":1}}\n{}\n", v3_event(20, "read_slices", true)),
    )?;
    // The locks exist already, as they do in a store that was used before.
    for lock in [".rotate.lock", ".rotate-hook-attr.lock"] {
        fs::write(store.join(lock), "")?;
        fs::set_permissions(store.join(lock), fs::Permissions::from_mode(0o600))?;
    }

    let prune = agy(home.path());
    let out = Command::new("/bin/sh")
        .args([
            "-c",
            "umask 0200; exec \"$0\" telemetry prune --legacy --json",
        ])
        .arg(prune.get_program())
        .current_dir(home.path())
        .envs(prune.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .output()?;
    assert!(out.status.success(), "{out:?}");
    assert!(
        !fs::read_to_string(&segment)?.contains("\"v\":1"),
        "{out:?}"
    );
    assert_eq!(fs::metadata(&segment)?.permissions().mode() & 0o777, 0o600);
    let line = v3_event(30, "batch_search", true).to_string();
    assert!(append_line_strict(
        &paths_for(&store),
        &line,
        RotationPolicy::default()
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_linked_stream_lock_stops_appends_and_pruning_without_following_the_link() -> TestResult {
    use agy_fast::utils::telemetry::{RotationPolicy, append_line_strict};

    let home = tempfile::tempdir()?;
    let store = fs::canonicalize(home.path())?.join("store");
    fs::create_dir(&store)?;
    let segment = format!("{{\"v\":1}}\n{}\n", v3_event(20, "read_slices", true));
    fs::write(store.join(ACTIVE_SEGMENT_NAME), &segment)?;
    let outside = store.join("outside");
    std::os::unix::fs::symlink(&outside, store.join(".rotate.lock"))?;
    let paths = paths_for(&store);

    let line = v3_event(30, "batch_search", true).to_string();
    assert!(!append_line_strict(
        &paths,
        &line,
        RotationPolicy::default()
    ));
    let report = prune_legacy_telemetry(&paths);
    assert_eq!(report.read_errors, 1);
    assert_eq!(report.removed_files, 0);
    assert_eq!(
        fs::read_to_string(store.join(ACTIVE_SEGMENT_NAME))?,
        segment
    );
    assert!(!outside.exists());

    // The same store works once the lock path is free again.
    fs::remove_file(store.join(".rotate.lock"))?;
    assert!(append_line_strict(&paths, &line, RotationPolicy::default()));
    Ok(())
}

#[cfg(unix)]
#[test]
fn prune_refuses_a_symlinked_cache_root_before_touching_either_stream() -> TestResult {
    let home = tempfile::tempdir()?;
    let real = home.path().join("real");
    let store = real.join("telemetry");
    let cache = home.path().join("cache");
    fs::create_dir_all(&store)?;
    std::os::unix::fs::symlink(&real, &cache)?;
    let events = store.join(ACTIVE_SEGMENT_NAME);
    let rotated = store.join("hook-attributions.1000.abcdef.jsonl");
    let current = format!("{}\n", v3_event(10, "batch_search", true));
    let mixed = format!("{{\"v\":1}}\n{current}");
    fs::write(&events, &mixed)?;
    fs::write(&rotated, "{\"v\":1}\n")?;
    fs::File::options()
        .write(true)
        .open(&rotated)?
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))?;

    for mode in [["--legacy"].as_slice(), &["--days", "7"], &["--all"]] {
        let out = agy(home.path())
            .env_remove("AGY_FAST_TELEMETRY_DIR")
            .env("AGY_FAST_CACHE_DIR", &cache)
            .args(["telemetry", "prune", "--json"])
            .args(mode)
            .output_busy_retry()?;
        assert_eq!(out.status.code(), Some(1), "{mode:?}: {out:?}");
        let report: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(report["readErrors"], 1);
        assert_eq!(report["removedFiles"], 0);
        assert_eq!(report["freedBytes"], 0);
        assert_eq!(fs::read_to_string(&events)?, mixed);
        assert_eq!(fs::read_to_string(&rotated)?, "{\"v\":1}\n");
        assert_eq!(fs::read_dir(&store)?.count(), 2, "unexpected lock files");
    }

    // An explicit telemetry directory requires ownership of the leaf only.
    let out = agy(home.path())
        .env("AGY_FAST_TELEMETRY_DIR", cache.join("telemetry"))
        .args(["telemetry", "prune", "--legacy", "--json"])
        .output_busy_retry()?;
    let report = assert_json_ok(&out)?;
    assert_eq!(report["removedLegacyLines"], 2);
    assert_eq!(fs::read_to_string(events)?, current);
    assert!(!rotated.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn prune_refuses_a_symlinked_profile_cache_above_the_store_parent() -> TestResult {
    let home = tempfile::tempdir()?;
    let gemini = home.path().join(".gemini");
    let real = home.path().join("real");
    let store = real.join("agy-fast/telemetry");
    fs::create_dir(&gemini)?;
    fs::create_dir_all(&store)?;
    std::os::unix::fs::symlink(&real, gemini.join("cache"))?;
    let active = store.join(ACTIVE_SEGMENT_NAME);
    fs::write(&active, "{\"v\":1}\n")?;
    let out = agy_multi(home.path(), &gemini)
        .args(["telemetry", "prune", "--all", "--json"])
        .output_busy_retry()?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(report["readErrors"], 1);
    assert_eq!(fs::read_to_string(active)?, "{\"v\":1}\n");
    Ok(())
}

#[test]
fn summary_retains_unreadable_source_without_polluting_totals() -> TestResult {
    let home = tempfile::tempdir()?;
    let primary = home.path().join(".gemini/cache/agy-fast/telemetry");
    let bad_gemini = home.path().join("bad-gemini");
    let bad_store = bad_gemini.join("cache/agy-fast/telemetry");
    fs::create_dir_all(&primary)?;
    fs::create_dir_all(&bad_store)?;

    fs::write(
        primary.join(ACTIVE_SEGMENT_NAME),
        format!(
            "{}\n{}\n",
            v3_event(10, "batch_search", true),
            v3_event(11, "read_slices", false)
        ),
    )?;
    fs::write(
        bad_store.join(ACTIVE_SEGMENT_NAME),
        format!("{}\n", v3_event(12, "run_checks", true)),
    )?;
    // A directory matching a rotated segment name causes read_errors == 1 on bad_store.
    fs::create_dir(bad_store.join("events.older.jsonl"))?;

    let out = agy_multi(home.path(), &bad_gemini)
        .args(["telemetry", "summary", "--json"])
        .output_busy_retry()?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let payload: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(payload["readErrors"], 1);
    assert_eq!(payload["summary"]["calls"], 2);
    assert_eq!(payload["summary"]["errors"], 1);

    let sources = payload["sources"].as_array().ok_or("missing sources")?;
    assert_eq!(sources.len(), 2);
    let bad_src = sources
        .iter()
        .find(|s| s["readErrors"] == 1)
        .ok_or("unreadable source missing from sources[]")?;
    assert_eq!(bad_src["calls"], 0);
    assert_eq!(bad_src["errors"], 0);
    assert_eq!(bad_src["mcpRarelyUsed"], false);

    let exported = agy_multi(home.path(), &bad_gemini)
        .args(["telemetry", "export"])
        .output_busy_retry()?;
    assert_eq!(exported.status.code(), Some(1), "{exported:?}");
    let lines: Vec<Value> = String::from_utf8(exported.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|row| row["tool"] != "run_checks"));
    Ok(())
}

#[test]
fn failed_hook_fields_decode_strictly_and_reject_spoofing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = dir.path();
    let sess = "0123456789abcdef";
    let req = "0123456789abcdef0123456789abcdef";
    let model = "gemini-4-carbon-medium";

    let mut valid_failed = v3_hook(100, "failed", false);
    valid_failed["failed_session_key"] = json!(sess);
    valid_failed["failed_model"] = json!(model);
    valid_failed["request_key"] = json!(req);

    let mut spoof_ok = v3_hook(101, "success", true);
    spoof_ok["failed_model"] = json!(model);

    let mut spoof_unknown = v3_hook(102, "unknown", false);
    spoof_unknown["failed_session_key"] = json!(sess);

    let mut spoof_both = v3_hook(103, "failed", false);
    spoof_both["session_key"] = json!(sess);
    spoof_both["failed_session_key"] = json!("fedcba9876543210");

    let mut spoof_model_collision = v3_hook(104, "failed", false);
    spoof_model_collision["model"] = json!(model);
    spoof_model_collision["failed_model"] = json!("other-model");

    fs::write(
        store.join(HOOK_ATTRIBUTION_SEGMENT_NAME),
        format!(
            "{valid_failed}\n{spoof_ok}\n{spoof_unknown}\n{spoof_both}\n{spoof_model_collision}\n"
        ),
    )?;

    let mut spoof_mcp = v3_event(105, "batch_search", true);
    spoof_mcp["failed_model"] = json!(model);
    spoof_mcp["failed_session_key"] = json!(sess);
    let legacy_with_failed = json!({
        "v": 2,
        "ts_ms": 106,
        "surface": "hook",
        "failed_model": model,
    });
    fs::write(
        store.join(ACTIVE_SEGMENT_NAME),
        format!("{spoof_mcp}\n{legacy_with_failed}\n"),
    )?;

    let read = read_events(&paths_for(store));
    assert_eq!(read.hook_attributions.len(), 1);
    assert_eq!(read.hook_attributions[0].session_key.as_deref(), Some(sess));
    assert_eq!(read.hook_attributions[0].model.as_deref(), Some(model));
    assert_eq!(read.hook_attributions[0].request_key.as_deref(), Some(req));
    assert_eq!(read.events.len(), 0);
    assert_eq!(read.corrupt_lines, 5);
    assert_eq!(read.unsupported_lines, 1);
    Ok(())
}

#[test]
fn prune_legacy_preserves_future_schema_records() -> TestResult {
    let home = tempfile::tempdir()?;
    let store = home.path().join("store");
    fs::create_dir_all(&store)?;
    let legacy = json!({"v": 1, "ts_ms": 1, "surface": "mcp", "tool": "batch_search", "ws": "w", "total_us": 5, "ok": true});
    let current = v3_event(2, "batch_search", true);
    let future = json!({"v": TELEMETRY_SCHEMA_VERSION + 1, "ts_ms": 3, "surface": "mcp", "tool": "batch_search", "ws": "w", "total_us": 5, "ok": true});
    fs::write(
        store.join(ACTIVE_SEGMENT_NAME),
        format!("{legacy}\n{current}\n{future}\n"),
    )?;

    let out = agy(home.path())
        .args(["telemetry", "prune", "--legacy", "--json"])
        .output_busy_retry()?;
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(report["removedLegacyLines"], 1);
    assert_eq!(report["compactedFiles"], 1);

    let read = read_events(&paths_for(store.as_path()));
    assert_eq!(read.events.len(), 1);
    assert_eq!(read.unsupported_lines, 1);
    assert_eq!(read.corrupt_lines, 0);
    Ok(())
}

#[test]
fn concurrent_prune_all_and_prune_legacy_never_resurrect_deleted_segments() -> TestResult {
    for _ in 0..15 {
        let dir = tempfile::tempdir()?;
        let store = dir.path();
        let paths = paths_for(store);
        let legacy = r#"{"v":1,"ts_ms":1,"tool":"old"}"#;
        let current = v3_event(2, "batch_search", true);
        let mut body = String::new();
        for _ in 0..200 {
            body.push_str(legacy);
            body.push('\n');
            body.push_str(&current.to_string());
            body.push('\n');
        }
        fs::write(store.join(ACTIVE_SEGMENT_NAME), body)?;

        let p1 = paths.clone();
        let p2 = paths.clone();
        let h1 = std::thread::spawn(move || prune_telemetry(&p1, None, true));
        let h2 = std::thread::spawn(move || prune_legacy_telemetry(&p2));
        let r1 = h1.join().map_err(|_| "prune_telemetry panicked")?;
        let r2 = h2.join().map_err(|_| "prune_legacy_telemetry panicked")?;
        assert_eq!(r1.read_errors, 0, "{r1:?}");
        assert_eq!(r2.read_errors, 0, "{r2:?}");
        let read = read_events(&paths);
        assert!(read.events.is_empty(), "{read:?}");
        assert_eq!(read.files_read, 0, "{read:?}");
    }
    Ok(())
}

#[test]
fn prune_legacy_preserves_rotated_segment_mtime_for_age_pruning() -> TestResult {
    use std::time::{Duration, SystemTime};

    let dir = tempfile::tempdir()?;
    let store = dir.path();
    let paths = paths_for(store);
    let rotated = store.join("events.1000.abcdef.jsonl");
    let legacy = r#"{"v":1,"ts_ms":1,"tool":"old"}"#;
    let current = v3_event(2, "batch_search", true);
    fs::write(&rotated, format!("{legacy}\n{current}\n"))?;
    let old_mtime = SystemTime::now() - Duration::from_secs(40 * 86_400);
    fs::File::options()
        .write(true)
        .open(&rotated)?
        .set_modified(old_mtime)?;

    let compacted = prune_legacy_telemetry(&paths);
    assert_eq!(compacted.compacted_files, 1, "{compacted:?}");
    assert_eq!(compacted.removed_legacy_lines, 1, "{compacted:?}");
    assert!(rotated.exists());
    let age = SystemTime::now().duration_since(fs::metadata(&rotated)?.modified()?)?;
    assert!(age > Duration::from_secs(39 * 86_400), "age={age:?}");
    assert_eq!(read_events(&paths).events.len(), 1);

    let aged = prune_telemetry(&paths, Some(30 * 86_400_000), false);
    assert_eq!(aged.removed_files, 1, "{aged:?}");
    assert_eq!(aged.remaining_files, 0, "{aged:?}");
    Ok(())
}

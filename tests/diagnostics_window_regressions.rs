//! End-to-end regression tests for telemetry window alignment across
//! `benchmark suggest`, `doctor --tune`, and CLI-scoped skeleton cache alerts.

#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use agy_fast::utils::telemetry::{ACTIVE_SEGMENT_NAME, TELEMETRY_SCHEMA_VERSION};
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

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

fn write_telemetry_events(telem_dir: &Path, events: &[Value]) -> TestResult {
    fs::create_dir_all(telem_dir)?;
    let mut body = String::new();
    for ev in events {
        let _ = writeln!(body, "{ev}");
    }
    fs::write(telem_dir.join(ACTIVE_SEGMENT_NAME), body)?;
    Ok(())
}

fn recommendation_ids(payload: &Value, key: &str) -> Result<Vec<String>, String> {
    let arr = payload
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("missing array `{key}` in {payload}"))?;
    Ok(arr
        .iter()
        .filter_map(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .collect())
}

#[test]
fn benchmark_suggest_reports_telemetry_coverage_with_matching_transcript() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let telem_dir = home.join("telemetry");
    fs::create_dir(&telem_dir)?;
    fs::write(
        home.join("transcript.jsonl"),
        json!({
            "step_index": 0, "type": "PLANNER_RESPONSE",
            "created_at": "2026-12-20T01:00:00.000Z", "tool_calls": []
        })
        .to_string(),
    )?;
    let suggest =
        |enabled: &str, dir: &Path| -> Result<(Value, String), Box<dyn std::error::Error>> {
            let mut cmd = clean_bin_cmd(&home);
            cmd.args([
                "benchmark",
                "suggest",
                "transcript.jsonl",
                "--since",
                "2026-12-19",
                "--until",
                "2026-12-21",
            ])
            .env("AGY_FAST_TELEMETRY", enabled)
            .env("AGY_FAST_TELEMETRY_DIR", dir);
            let md = cmd.output()?;
            let output = cmd.arg("--json").output()?;
            assert!(
                md.status.success() && output.status.success(),
                "{md:?} {output:?}"
            );
            let payload: Value = serde_json::from_slice(&output.stdout)?;
            assert_eq!(payload["sessionsAnalyzed"], 1, "{payload}");
            assert_eq!(payload["recommendations"], json!([]), "{payload}");
            Ok((payload, String::from_utf8(md.stdout)?))
        };

    // An empty telemetry store must report noCalls instead of claiming healthy telemetry.
    let (payload, md) = suggest("1", &telem_dir)?;
    assert!(!md.contains("looks healthy"), "{md} {payload}");
    assert!(md.contains("Telemetry checks unavailable"), "{md}");
    assert_eq!(payload["telemetryCoverage"]["status"], "noCalls");

    let mut event = json!({"v": TELEMETRY_SCHEMA_VERSION, "ts_ms": 1_600_000_000_000_u64, "surface": "mcp", "tool": "apply_edits",
        "ws": "ws:old", "total_us": 800_000, "batch_size": 2, "ok": true});
    write_telemetry_events(&telem_dir, std::slice::from_ref(&event))?;
    let (payload, md) = suggest("1", &telem_dir)?;
    assert_eq!(payload["telemetryCoverage"]["status"], "noCalls");
    assert!(md.contains("No calls matched"), "{md}");

    event["ts_ms"] = json!(1_797_724_800_000_u64);
    write_telemetry_events(&telem_dir, std::slice::from_ref(&event))?;
    let (payload, md) = suggest("1", &telem_dir)?;
    assert_eq!(
        payload["telemetryCoverage"],
        json!({"status": "analyzed", "calls": 1})
    );
    assert!(
        md.contains("Telemetry calls analyzed in the selected window: 1."),
        "{md}"
    );
    assert!(!md.contains("looks healthy"), "{md}");

    let (payload, md) = suggest("0", &telem_dir)?;
    assert_eq!(payload["telemetryCoverage"]["status"], "disabled");
    assert!(md.contains("disabled"), "{md}");

    let active = telem_dir.join(ACTIVE_SEGMENT_NAME);
    fs::write(&active, format!("invalid\n{event}\n"))?;
    let (payload, md) = suggest("1", &telem_dir)?;
    assert_eq!(
        payload["telemetryCoverage"],
        json!({"status": "partial", "calls": 1})
    );
    assert!(md.contains("Partial telemetry coverage"), "{md}");

    fs::write(&active, "invalid\n")?;
    let (payload, md) = suggest("1", &telem_dir)?;
    assert_eq!(
        payload["telemetryCoverage"],
        json!({"status": "partial", "calls": 0})
    );
    assert!(
        md.contains("Partial telemetry coverage") && md.contains("No calls matched"),
        "{md}"
    );

    event["ts_ms"] = json!(1_600_000_000_000_u64);
    fs::write(&active, format!("invalid\n{event}\n"))?;
    let (payload, md) = suggest("1", &telem_dir)?;
    assert_eq!(
        payload["telemetryCoverage"],
        json!({"status": "partial", "calls": 0})
    );
    assert!(
        md.contains("Partial telemetry coverage") && md.contains("No calls matched"),
        "{md}"
    );

    fs::write(&active, "{\"v\":1}\n")?;
    let (payload, md) = suggest("1", &telem_dir)?;
    assert_eq!(
        payload["telemetryCoverage"],
        json!({"status":"unavailable","unsupportedLines":1})
    );
    assert!(md.contains("unsupported schema"), "{md}");

    let (payload, md) = suggest("1", &home.join("transcript.jsonl"))?;
    assert_eq!(payload["telemetryCoverage"]["status"], "readError");
    assert!(md.contains("could not read"), "{md}");
    Ok(())
}

#[test]
fn benchmark_suggest_applies_days_window_to_telemetry_recommendations() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let telem_dir = home.join("telemetry");
    let now = now_ms();
    let old_ts = now.saturating_sub(5 * 24 * 3_600_000);
    let recent_ts = now.saturating_sub(60 * 60 * 1_000);

    // 5 days ago: 100 healthy apply_edits calls (diluting 7d miss rate to 2/110 = 1.8% < 10%)
    // plus 12 cold --cli quick_outline misses (triggering skeleton alert only outside 1d).
    let mut events = Vec::new();
    for i in 0..100u64 {
        events.push(json!({
            "v": TELEMETRY_SCHEMA_VERSION, "ts_ms": old_ts + i, "surface": "mcp", "tool": "apply_edits",
            "ws": "ws:old", "total_us": 1000, "batch_size": 2, "ok": true
        }));
    }
    for i in 0..12u64 {
        events.push(json!({
            "v": TELEMETRY_SCHEMA_VERSION, "ts_ms": old_ts + 200 + i, "surface": "cli", "tool": "quick_outline",
            "ws": "ws:old", "total_us": 5000, "batch_size": 1, "skeleton_misses": 1, "ok": true
        }));
    }
    // Last 24h: 10 apply_edits calls with 2 hunk_miss failures (20% >= 10%) and 12 healthy MCP
    // single-pass quick_outline lookups (must NOT trigger cold --cli skeleton alert).
    for i in 0..10u64 {
        let is_err = i < 2;
        events.push(json!({
            "v": TELEMETRY_SCHEMA_VERSION, "ts_ms": recent_ts + i, "surface": "mcp", "tool": "apply_edits",
            "ws": "ws:recent", "total_us": 1000, "batch_size": 2,
            "ok": !is_err, "error_code": is_err.then_some("hunk_miss")
        }));
    }
    for i in 0..12u64 {
        events.push(json!({
            "v": TELEMETRY_SCHEMA_VERSION, "ts_ms": recent_ts + 50 + i, "surface": "mcp", "tool": "quick_outline",
            "ws": "ws:recent", "total_us": 5000, "batch_size": 1, "skeleton_misses": 1, "ok": true
        }));
    }
    write_telemetry_events(&telem_dir, &events)?;

    // --days 1 must include the 24h apply_edits miss-rate alert and exclude the 5-day-old cold
    // CLI skeleton alert.
    let out_1d = clean_bin_cmd(&home)
        .args(["benchmark", "suggest", "--local", "--days", "1", "--json"])
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_TELEMETRY_DIR", &telem_dir)
        .output()?;
    assert!(out_1d.status.success(), "suggest 1d failed: {out_1d:?}");
    let json_1d: Value = serde_json::from_slice(&out_1d.stdout)?;
    assert_eq!(
        json_1d["telemetryCoverage"],
        json!({"status": "analyzed", "calls": 22})
    );
    let ids_1d = recommendation_ids(&json_1d, "recommendations")?;
    assert!(
        ids_1d
            .iter()
            .any(|id| id == "telemetry-apply-edits-miss-rate"),
        "expected 1d apply_edits miss-rate warning, got: {json_1d}"
    );
    assert!(
        !ids_1d
            .iter()
            .any(|id| id == "telemetry-low-skeleton-cache-hit-rate"),
        "5-day-old CLI skeleton misses and 24h MCP misses must not alert in --days 1: {json_1d}"
    );

    // --days 7 includes the 5-day-old events: apply_edits miss rate is diluted (2/110 < 10%)
    // and cold CLI quick_outline misses are 12/24 (50% >= 50%), so the skeleton alert appears.
    let out_7d = clean_bin_cmd(&home)
        .args(["benchmark", "suggest", "--local", "--days", "7", "--json"])
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_TELEMETRY_DIR", &telem_dir)
        .output()?;
    assert!(out_7d.status.success(), "suggest 7d failed: {out_7d:?}");
    let json_7d: Value = serde_json::from_slice(&out_7d.stdout)?;
    let ids_7d = recommendation_ids(&json_7d, "recommendations")?;
    assert!(
        !ids_7d
            .iter()
            .any(|id| id == "telemetry-apply-edits-miss-rate"),
        "7d diluted apply_edits miss rate should not alert, got: {json_7d}"
    );
    assert!(
        ids_7d
            .iter()
            .any(|id| id == "telemetry-low-skeleton-cache-hit-rate"),
        "7d cold CLI skeleton misses should alert, got: {json_7d}"
    );
    Ok(())
}

#[test]
fn doctor_tune_uses_24h_telemetry_window_consistently() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let target = home.join("plugin");
    let telem_dir = home.join("telemetry");

    let install = clean_bin_cmd(&home)
        .args([
            "install",
            "--target",
            &target.to_string_lossy(),
            "--no-acp",
            "--no-enable",
            "--swarm-rules",
            "off",
        ])
        .env("AGY_FAST_TELEMETRY", "0")
        .output()?;
    assert!(install.status.success(), "install failed: {install:?}");

    let now = now_ms();
    let old_ts = now.saturating_sub(3 * 24 * 3_600_000);
    let recent_ts = now.saturating_sub(30 * 60 * 1_000);

    // 3 days ago: 10 cold CLI skeleton misses + 3 timeout errors (outside doctor's 24h window).
    // Last 24h: 1 healthy MCP call.
    let mut events = Vec::new();
    for i in 0..10u64 {
        events.push(json!({
            "v": TELEMETRY_SCHEMA_VERSION, "ts_ms": old_ts + i, "surface": "cli", "tool": "quick_outline",
            "ws": "ws:old", "total_us": 5000, "batch_size": 1, "skeleton_misses": 1, "ok": true
        }));
    }
    for i in 0..3u64 {
        events.push(json!({
            "v": TELEMETRY_SCHEMA_VERSION, "ts_ms": old_ts + 50 + i, "surface": "mcp", "tool": "batch_search",
            "ws": "ws:old", "total_us": 5000, "batch_size": 1,
            "ok": false, "error_code": "timeout"
        }));
    }
    events.push(json!({
        "v": TELEMETRY_SCHEMA_VERSION, "ts_ms": recent_ts, "surface": "mcp", "tool": "batch_search",
        "ws": "ws:recent", "total_us": 1000, "batch_size": 2, "ok": true
    }));
    write_telemetry_events(&telem_dir, &events)?;

    let out = clean_bin_cmd(&home)
        .args([
            "doctor",
            "--target",
            &target.to_string_lossy(),
            "--tune",
            "--json",
        ])
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_TELEMETRY_DIR", &telem_dir)
        .output()?;
    assert!(out.status.success(), "doctor --tune failed: {out:?}");
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(
        report
            .pointer("/telemetry/windowHours")
            .and_then(Value::as_u64),
        Some(24)
    );
    let ids = recommendation_ids(&report, "tuningRecommendations")?;
    assert!(
        !ids.iter().any(|id| id == "telemetry-timeout-spike"),
        "3-day-old timeouts must not leak into 24h doctor --tune: {report}"
    );
    assert!(
        !ids.iter()
            .any(|id| id == "telemetry-low-skeleton-cache-hit-rate"),
        "3-day-old CLI skeleton misses must not leak into 24h doctor --tune: {report}"
    );

    // A record of an older version needs a prune, not another version.
    events.push(json!({"v": 1, "ts_ms": recent_ts, "surface": "mcp", "tool": "batch_search"}));
    write_telemetry_events(&telem_dir, &events)?;
    let out = clean_bin_cmd(&home)
        .args(["doctor", "--target", &target.to_string_lossy(), "--json"])
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_TELEMETRY_DIR", &telem_dir)
        .output()?;
    let report: Value = serde_json::from_slice(&out.stdout)?;
    let warnings = report["warnings"].to_string();
    assert!(warnings.contains("telemetry prune --legacy"), "{warnings}");
    assert!(
        !warnings.contains("Check the installed version"),
        "{warnings}"
    );
    Ok(())
}

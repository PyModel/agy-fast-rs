//! Regression tests for `--cli` telemetry accuracy, camelCase CLI flag aliases,
//! hook `wire_clamped` isolation, `apply_edits` advisor rationale, ACP host surface
//! detection, and stale-`PATH` shadowing in `resolve_swarm_cli_command`.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use agy_fast::phase2::telemetry::{
    TelemetryFilter, aggregate_events, evaluate_telemetry_decisions,
};
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use agy_fast::utils::host_compat::{HostSignals, HostSurface, resolve_host_compat};
use agy_fast::utils::telemetry::{
    ReadEventsResult, TelemetryEvent, TelemetrySurface, hash_workspace,
};
use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

fn cli_cmd(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", if cfg!(windows) { "" } else { "/usr/bin:/bin" })
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY", "1");
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_CACHE_DIR",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_INVOKED_AS",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn read_telemetry_lines(home: &Path) -> Vec<Value> {
    let path = home
        .join(".gemini")
        .join("cache")
        .join("agy-fast")
        .join("telemetry")
        .join("events.jsonl");
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

#[test]
fn a1_and_a2_cli_telemetry_records_batch_size_cwd_errors_and_camel_case_aliases() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let shell_dir = home.join("shell-dir");
    let target_ws = home.join("target-repo");
    fs::create_dir_all(&shell_dir)?;
    fs::create_dir_all(target_ws.join("src"))?;
    fs::write(
        target_ws.join("src/lib.rs"),
        "pub fn alpha() -> i32 { 1 }\npub fn beta() -> i32 { 2 }\n",
    )?;

    // 1. Multi-query --cli search with --cwd and camelCase MCP aliases succeeds and logs batch=2 + target_ws hash.
    let out = cli_cmd(&home, &shell_dir)
        .args([
            "--cli",
            "search",
            "--cwd",
            &target_ws.to_string_lossy(),
            "--text",
            "alpha",
            "--text",
            "beta",
            "--contextLines",
            "1",
            "--maxResults",
            "5",
            "--outputMode",
            "content",
            "--sortBy",
            "path",
            "--maxChars",
            "4000",
        ])
        .output_busy_retry()?;
    assert!(
        out.status.success(),
        "camelCase --cli search failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("alpha") && stdout.contains("beta"),
        "{stdout}"
    );

    // 2. --cli search --help must NOT record a fake batch_search telemetry event.
    let help_out = cli_cmd(&home, &shell_dir)
        .args(["--cli", "search", "--help"])
        .output_busy_retry()?;
    assert!(help_out.status.success());

    // 3. Invalid --cli flag records protocol_error with the actual diagnostic instead of "exit code 1".
    let err_out = cli_cmd(&home, &shell_dir)
        .args(["--cli", "search", "--notARealFlag", "1"])
        .output_busy_retry()?;
    assert!(!err_out.status.success());

    // 4. Multi-file sync --cli outline records batch_size=2 and effective --cwd.
    fs::write(target_ws.join("src/extra.rs"), "pub struct Extra;\n")?;
    let outline_out = cli_cmd(&home, &shell_dir)
        .args([
            "--cli",
            "outline",
            "--cwd",
            &target_ws.to_string_lossy(),
            "--skeleton",
            "src/lib.rs",
            "src/extra.rs",
        ])
        .output_busy_retry()?;
    assert!(
        outline_out.status.success(),
        "outline failed: {}",
        String::from_utf8_lossy(&outline_out.stderr)
    );

    let events = read_telemetry_lines(&home);
    assert_eq!(
        events.len(),
        3,
        "expected exactly 3 events (help omitted): {events:#?}"
    );

    let expected_ws = hash_workspace(&target_ws);
    let ev_search = events.first().ok_or("missing search event")?;
    assert_eq!(ev_search["surface"], "cli");
    assert_eq!(ev_search["tool"], "batch_search");
    assert_eq!(ev_search["batch_size"], 2);
    assert_eq!(ev_search["round_trips_saved"], 1);
    assert_eq!(ev_search["ws"], expected_ws);
    assert_eq!(ev_search["ok"], true);

    let ev_err = events.get(1).ok_or("missing error event")?;
    assert_eq!(ev_err["surface"], "cli");
    assert_eq!(ev_err["tool"], "batch_search");
    assert_eq!(ev_err["ok"], false);
    assert_eq!(ev_err["error_code"], "protocol_error");
    let summary = ev_err["error_summary"].as_str().unwrap_or("");
    assert!(
        summary.contains("Unknown option '--notARealFlag'"),
        "expected diagnostic summary instead of exit code: {summary:?}"
    );

    let ev_outline = events.get(2).ok_or("missing outline event")?;
    assert_eq!(ev_outline["surface"], "cli");
    assert_eq!(ev_outline["tool"], "quick_outline");
    assert_eq!(ev_outline["batch_size"], 2);
    assert_eq!(ev_outline["round_trips_saved"], 1);
    assert_eq!(ev_outline["ws"], expected_ws);
    Ok(())
}

#[test]
fn a3_hook_wire_clamped_does_not_inflate_wire_clamped_total_or_spill_advice() {
    let hook_events: Vec<TelemetryEvent> = (0..4)
        .map(|i| TelemetryEvent {
            v: 1,
            ts_ms: 1_797_800_000_000 + i * 1000,
            surface: TelemetrySurface::Hook,
            tool: "session_start".to_owned(),
            ws: "ws:111111111111".to_owned(),
            total_us: 25_000,
            verify_us: 0,
            batch_size: 1,
            round_trips_saved: 0,
            input_bytes: 0,
            raw_bytes: 1_500,
            emitted_bytes: 1_500,
            spilled_bytes: 0,
            tokens_in: 0,
            tokens_out: 375,
            tokens_saved: 0,
            file_index_hits: 0,
            file_index_misses: 0,
            trigram_hits: 0,
            trigram_misses: 0,
            skeleton_hits: 0,
            skeleton_misses: 0,
            concurrency_saved_us: 0,
            wire_clamped: true,
            drift_recovered: 0,
            rollback_triggered: false,
            ok: true,
            error_code: None,
            error_summary: None,
            dropped: 0,
        })
        .collect();
    let read = ReadEventsResult {
        events: hook_events,
        ..ReadEventsResult::default()
    };
    let summary = aggregate_events(&read, &TelemetryFilter::default());
    assert_eq!(summary.wire_clamped_total, 0);
    let recs = evaluate_telemetry_decisions(&summary, Some(false), "");
    assert!(
        !recs.iter().any(|r| r.id == "telemetry-wire-clamp-no-spill"),
        "hook snapshot truncations must not trigger MCP spill advice: {recs:?}"
    );
}

#[test]
fn a4_slow_apply_edits_uses_edit_specific_rationale() -> TestResult {
    let events: Vec<TelemetryEvent> = (0..6)
        .map(|i| TelemetryEvent {
            v: 1,
            ts_ms: 1_797_800_000_000 + i * 1000,
            surface: TelemetrySurface::Mcp,
            tool: "apply_edits".to_owned(),
            ws: "ws:222222222222".to_owned(),
            total_us: 900_000,
            verify_us: 100_000,
            batch_size: 2,
            round_trips_saved: 1,
            input_bytes: 400,
            raw_bytes: 400,
            emitted_bytes: 200,
            spilled_bytes: 0,
            tokens_in: 100,
            tokens_out: 50,
            tokens_saved: 50,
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
            ok: true,
            error_code: None,
            error_summary: None,
            dropped: 0,
        })
        .collect();
    let summary = aggregate_events(
        &ReadEventsResult {
            events,
            ..ReadEventsResult::default()
        },
        &TelemetryFilter::default(),
    );
    let recs = evaluate_telemetry_decisions(&summary, Some(true), "");
    let alert = recs
        .iter()
        .find(|r| r.id == "telemetry-slow-apply_edits")
        .ok_or("expected telemetry-slow-apply_edits recommendation")?;
    assert!(
        !alert.rationale.contains("search walks"),
        "apply_edits rationale must not mention search walks: {}",
        alert.rationale
    );
    assert!(
        alert.rationale.contains("verify") || alert.rationale.contains("edit"),
        "expected edit-specific rationale: {}",
        alert.rationale
    );
    Ok(())
}

#[test]
fn a5_acp_surface_not_misclassified_as_cli_1_6() {
    let env = HashMap::from([
        (
            "ANTIGRAVITY_APP_DATA_DIR".to_owned(),
            "/Users/example/.t3/userdata/providers/antigravity/abc123/antigravity-acp".to_owned(),
        ),
        ("ANTIGRAVITY_LS_VERSION".to_owned(), "cli-1.6.1".to_owned()),
    ]);
    for transcript_path in [
        Some(
            "/Users/example/.t3/userdata/providers/antigravity/abc123/antigravity-acp/brain/sess/transcript.jsonl".to_owned(),
        ),
        None,
    ] {
        let compat = resolve_host_compat(&HostSignals {
            transcript_path,
            env: Some(env.clone()),
            ..HostSignals::default()
        });
        assert_eq!(compat.identity.surface, HostSurface::Acp);
        assert_eq!(compat.identity.version.as_deref(), Some("1.6.1"));
        assert!(
            !compat
                .matched_rule_ids
                .iter()
                .any(|id| id == "agy-cli-1.6-mcp-tools-disabled"),
            "ACP host must not trigger CLI-only MCP-disabled compat rule: {:?}",
            compat.matched_rule_ids
        );
    }
}

#[cfg(unix)]
#[test]
fn a5_resolve_swarm_cli_command_prefers_plugin_binary_over_stale_path_shadow() -> TestResult {
    use agy_fast::utils::swarm_rules::resolve_swarm_cli_command;
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let root = fs::canonicalize(tmp.path())?;
    let plugin_dir = root.join("plugin");
    let plugin_bin = plugin_dir.join("bin").join("agy-fast-mcp");
    let brew_dir = root.join("brew-bin");
    let brew_bin = brew_dir.join("agy-fast-mcp");
    let shim_dir = root.join("shim-bin");
    let shim_bin = shim_dir.join("agy-fast-mcp");

    fs::create_dir_all(plugin_bin.parent().ok_or("plugin bin parent")?)?;
    fs::create_dir_all(&brew_dir)?;
    fs::create_dir_all(&shim_dir)?;
    fs::write(&plugin_bin, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&plugin_bin, fs::Permissions::from_mode(0o755))?;
    fs::write(&brew_bin, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&brew_bin, fs::Permissions::from_mode(0o755))?;
    std::os::unix::fs::symlink(&plugin_bin, &shim_bin)?;

    // Different binary on PATH (e.g. stale Homebrew) -> must emit absolute plugin binary path.
    let stale_env = HashMap::from([("PATH".to_owned(), brew_dir.to_string_lossy().into_owned())]);
    let cmd_stale = resolve_swarm_cli_command(&plugin_dir, Some(&stale_env));
    assert!(
        cmd_stale.contains(&plugin_bin.to_string_lossy().into_owned()),
        "stale PATH shadow must fall back to plugin binary: {cmd_stale}"
    );

    // Symlink shim on PATH pointing to plugin binary -> short bare command is safe.
    let shim_env = HashMap::from([("PATH".to_owned(), shim_dir.to_string_lossy().into_owned())]);
    let cmd_shim = resolve_swarm_cli_command(&plugin_dir, Some(&shim_env));
    assert_eq!(cmd_shim, "agy-fast-mcp --cli");
    Ok(())
}

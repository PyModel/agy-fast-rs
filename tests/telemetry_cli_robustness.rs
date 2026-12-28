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
use agy_fast::utils::host_compat::{
    HostSignals, HostSurface, ResolvedEditsFormat, resolve_host_compat,
};
use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, ReadEventsResult, TELEMETRY_SCHEMA_VERSION, TelemetryEvent,
    TelemetrySurface, classify_error, hash_workspace,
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
        .join(ACTIVE_SEGMENT_NAME);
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

    // 3. Invalid --cli flag records protocol_error with a structured, caller-value-free summary.
    let err_out = cli_cmd(&home, &shell_dir)
        .args(["--cli", "search", "--notARealFlag=callerSecretValue", "1"])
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
        summary.contains("Unknown option for 'batch_search'"),
        "expected structured diagnostic summary instead of exit code: {summary:?}"
    );
    assert!(
        !summary.contains("callerSecretValue") && !summary.contains("--notARealFlag"),
        "telemetry error summary must not persist rejected caller arguments verbatim: {summary:?}"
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
            v: TELEMETRY_SCHEMA_VERSION,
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
            checks_failed: 0,
            ok: true,
            error_code: None,
            error_summary: None,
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
            v: TELEMETRY_SCHEMA_VERSION,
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
            checks_failed: 0,
            ok: true,
            error_code: None,
            error_summary: None,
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

    // Non-executable plugin binary (0644) must NOT override a working PATH binary.
    fs::set_permissions(&plugin_bin, fs::Permissions::from_mode(0o644))?;
    let cmd_non_exec = resolve_swarm_cli_command(&plugin_dir, Some(&stale_env));
    assert_eq!(
        cmd_non_exec, "agy-fast-mcp --cli",
        "unexecutable plugin binary must not replace a working PATH command"
    );
    Ok(())
}

#[test]
fn r1_and_r5_cli_option_errors_classify_as_protocol_error_and_preserve_cwd() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let shell_dir = home.join("shell-dir");
    let target_ws = home.join("target-repo");
    fs::create_dir_all(&shell_dir)?;
    fs::create_dir_all(&target_ws)?;

    // Unknown options on check/edit include `--timeout` / `--verify-timeout` in usage hints;
    // they must still classify as protocol_error, never timeout or cancelled.
    for args in [
        vec!["--cli", "check", "--bogus"],
        vec!["--cli", "edit", "--bogus"],
        vec!["--cli", "search", "--timeout"],
        vec!["--cli", "search", "--cancelled"],
        vec!["--cli", "check", "--timeoutSec", "abc"],
    ] {
        let out = cli_cmd(&home, &shell_dir).args(&args).output_busy_retry()?;
        assert!(!out.status.success(), "expected failure for {args:?}");
    }

    // Pre-execution JSON parse error with validated --cwd preserves target_ws hash in telemetry.
    let bad_json = cli_cmd(&home, &shell_dir)
        .args([
            "--cli",
            "outline",
            "--cwd",
            &target_ws.to_string_lossy(),
            "--json",
            "{bad",
        ])
        .output_busy_retry()?;
    assert!(!bad_json.status.success());

    let events = read_telemetry_lines(&home);
    assert_eq!(events.len(), 6, "expected 6 error events: {events:#?}");
    for (idx, ev) in events.iter().enumerate() {
        assert_eq!(ev["ok"], false, "event {idx}: {ev:?}");
        assert_eq!(
            ev["error_code"], "protocol_error",
            "event {idx} must classify as protocol_error: {ev:?}"
        );
    }
    let last = events.last().ok_or("missing bad_json event")?;
    assert_eq!(last["ws"], hash_workspace(&target_ws));

    // Real execution failures/timeouts from run_checks keep their execution classifications.
    let (code_nz, _) = classify_error(
        "run_checks",
        "Checks: 0/1 passed, 1 failed\n1. FAIL (exit 2): unknown option --bogus",
        true,
        false,
        false,
    );
    assert_eq!(code_nz.as_deref(), Some("non_zero_exit"));

    let (code_to, _) = classify_error(
        "run_checks",
        "Checks: 0/1 passed, 1 failed\n1. TIMEOUT: timed out after 5s",
        true,
        false,
        false,
    );
    assert_eq!(code_to.as_deref(), Some("timeout"));
    Ok(())
}

#[test]
fn r2_cli_boolean_aliases_support_inline_values_without_consuming_positionals() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("ws");
    fs::create_dir_all(ws.join("src"))?;
    let file = ws.join("src/lib.rs");
    fs::write(&file, "let alpha = 1;\nlet alpha_two = alpha;\n")?;

    // --dryRun=true must succeed without modifying disk.
    let dry = cli_cmd(&home, &ws)
        .args([
            "--cli",
            "edit",
            "--path",
            "src/lib.rs",
            "--old",
            "alpha",
            "--new",
            "beta",
            "--replaceAll=true",
            "--dryRun=true",
            "--bestEffort=false",
        ])
        .output_busy_retry()?;
    assert!(
        dry.status.success(),
        "dryRun=true failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert_eq!(
        fs::read_to_string(&file)?,
        "let alpha = 1;\nlet alpha_two = alpha;\n"
    );

    // --dryRun=false applies the edit with --replaceAll=true.
    let apply = cli_cmd(&home, &ws)
        .args([
            "--cli",
            "edit",
            "--path",
            "src/lib.rs",
            "--old",
            "alpha",
            "--new",
            "beta",
            "--replaceAll=true",
            "--dryRun=false",
        ])
        .output_busy_retry()?;
    assert!(
        apply.status.success(),
        "dryRun=false failed: {}",
        String::from_utf8_lossy(&apply.stderr)
    );
    assert_eq!(
        fs::read_to_string(&file)?,
        "let beta = 1;\nlet beta_two = beta;\n"
    );

    // Invalid inline boolean value fails with protocol_error.
    let bad_bool = cli_cmd(&home, &ws)
        .args([
            "--cli",
            "edit",
            "--path",
            "src/lib.rs",
            "--old",
            "beta",
            "--new",
            "gamma",
            "--dryRun=maybe",
        ])
        .output_busy_retry()?;
    assert!(!bad_bool.status.success());

    // --ignoreCase=true matches uppercase query against lowercase text; --ignoreCase=false does not.
    let ic_true = cli_cmd(&home, &ws)
        .args(["--cli", "search", "--ignoreCase=true", "--text", "BETA"])
        .output_busy_retry()?;
    assert!(ic_true.status.success());
    assert!(String::from_utf8_lossy(&ic_true.stdout).contains("beta_two"));

    let ic_false = cli_cmd(&home, &ws)
        .args(["--cli", "search", "--ignoreCase=false", "--text", "BETA"])
        .output_busy_retry()?;
    assert!(ic_false.status.success());
    assert!(!String::from_utf8_lossy(&ic_false.stdout).contains("beta_two"));

    // Bare --ignoreCase must not consume the following positional pattern.
    let ic_bare = cli_cmd(&home, &ws)
        .args(["--cli", "search", "--ignoreCase", "BETA"])
        .output_busy_retry()?;
    assert!(
        ic_bare.status.success(),
        "bare --ignoreCase failed: {}",
        String::from_utf8_lossy(&ic_bare.stderr)
    );
    assert!(String::from_utf8_lossy(&ic_bare.stdout).contains("beta_two"));
    Ok(())
}

#[test]
fn r3_host_compat_ancestor_path_acp_1_5_and_doctor_override() -> TestResult {
    // Unrelated ancestor directory named `antigravity-acp` must not override `.gemini/antigravity-cli`.
    let cli_compat = resolve_host_compat(&HostSignals {
        transcript_path: Some(
            "/home/antigravity-acp/.gemini/antigravity-cli/brain/s/transcript.jsonl".to_owned(),
        ),
        env: Some(HashMap::from([(
            "ANTIGRAVITY_LS_VERSION".to_owned(),
            "cli-1.5.4".to_owned(),
        )])),
        ..HostSignals::default()
    });
    assert_eq!(cli_compat.identity.surface, HostSurface::Cli);
    assert_eq!(cli_compat.edits_format, ResolvedEditsFormat::String);

    // ACP 1.5.5 keeps string edits compat without matching CLI-only 1.6 rules.
    let acp_1_5 = resolve_host_compat(&HostSignals {
        env: Some(HashMap::from([
            (
                "ANTIGRAVITY_APP_DATA_DIR".to_owned(),
                "/Users/example/.t3/userdata/providers/antigravity/abc123/antigravity-acp"
                    .to_owned(),
            ),
            ("ANTIGRAVITY_LS_VERSION".to_owned(), "cli-1.5.5".to_owned()),
        ])),
        ..HostSignals::default()
    });
    assert_eq!(acp_1_5.identity.surface, HostSurface::Acp);
    assert_eq!(acp_1_5.identity.version.as_deref(), Some("1.5.5"));
    assert_eq!(acp_1_5.edits_format, ResolvedEditsFormat::String);

    // MCP initialize `google-antigravity-cli` inside an ACP app-data dir stays HostSurface::Acp.
    let acp_mcp = resolve_host_compat(&HostSignals {
        client_name: Some("google-antigravity-cli".to_owned()),
        client_version: Some("1.6.1".to_owned()),
        env: Some(HashMap::from([(
            "ANTIGRAVITY_APP_DATA_DIR".to_owned(),
            "/Users/example/.t3/userdata/providers/antigravity/abc123/antigravity-acp".to_owned(),
        )])),
        ..HostSignals::default()
    });
    assert_eq!(acp_mcp.identity.surface, HostSurface::Acp);
    assert_eq!(acp_mcp.identity.version.as_deref(), Some("1.6.1"));
    assert!(
        !acp_mcp
            .matched_rule_ids
            .iter()
            .any(|id| id == "agy-cli-1.6-mcp-tools-disabled")
    );

    // `doctor` accepts `AGY_FAST_HOST=acp@1.6.1` instead of dropping it to "auto"
    // and marks `acpEagerUnsafe=true` for ACP 1.6.1.
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let plugin_dir = home.join(".gemini/config/plugins/agy-fast");
    fs::create_dir_all(&plugin_dir)?;
    fs::write(
        plugin_dir.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.8.1"}"#,
    )?;
    let out = cli_cmd(&home, &home)
        .env("AGY_FAST_HOST", "acp@1.6.1")
        .args(["doctor", "--json", "--no-acp"])
        .output_busy_retry()?;
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(
        report.pointer("/hostCompat/host").and_then(Value::as_str),
        Some("acp@1.6.1"),
        "doctor must accept AGY_FAST_HOST=acp@1.6.1: {report}"
    );
    assert_eq!(
        report
            .pointer("/toolLoading/acpEagerUnsafe")
            .and_then(Value::as_bool),
        Some(true),
        "doctor must recognize acp@1.6.1 for acpEagerUnsafe: {report}"
    );
    Ok(())
}

#[cfg(windows)]
#[test]
fn r4_windows_swarm_cli_command_powershell_and_managed_cmd_shim() -> TestResult {
    use agy_fast::phase2::installer::shims::render_windows_cmd_shim;
    use agy_fast::utils::swarm_rules::resolve_swarm_cli_command;

    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let plugin_dir = root.join("plugin");
    let plugin_bin = plugin_dir.join("bin").join("agy-fast-mcp.exe");
    let stale_dir = root.join("stale-bin");
    let stale_bin = stale_dir.join("agy-fast-mcp.exe");
    let shim_dir = root.join("shim-bin");
    let shim_cmd = shim_dir.join("agy-fast-mcp.cmd");
    let mixed_dir = root.join("mixed-bin");

    fs::create_dir_all(plugin_bin.parent().ok_or("plugin bin parent")?)?;
    fs::create_dir_all(&stale_dir)?;
    fs::create_dir_all(&shim_dir)?;
    fs::create_dir_all(&mixed_dir)?;
    fs::write(&plugin_bin, b"plugin")?;
    fs::write(&stale_bin, b"stale")?;
    let cmd_body = render_windows_cmd_shim(&plugin_bin, false)?;
    fs::write(&shim_cmd, &cmd_body)?;
    fs::write(mixed_dir.join("agy-fast-mcp.exe"), b"stale")?;
    fs::write(mixed_dir.join("agy-fast-mcp.cmd"), &cmd_body)?;

    // Stale PATH binary -> PowerShell-runnable explicit call `& "..." --cli`.
    let stale_env = HashMap::from([("PATH".to_owned(), stale_dir.to_string_lossy().into_owned())]);
    let cmd_stale = resolve_swarm_cli_command(&plugin_dir, Some(&stale_env));
    assert!(
        cmd_stale.starts_with("& \"") && cmd_stale.ends_with("\" --cli"),
        "Windows explicit invocation must use PowerShell call operator: {cmd_stale}"
    );

    // Managed `.cmd` bin-shim targeting plugin_bin -> bare `agy-fast-mcp --cli`.
    let shim_env = HashMap::from([("PATH".to_owned(), shim_dir.to_string_lossy().into_owned())]);
    let cmd_shim = resolve_swarm_cli_command(&plugin_dir, Some(&shim_env));
    assert_eq!(cmd_shim, "agy-fast-mcp --cli");

    // In default PATHEXT order (.EXE before .CMD), stale .exe shadows managed .cmd -> explicit call.
    let mixed_env = HashMap::from([("PATH".to_owned(), mixed_dir.to_string_lossy().into_owned())]);
    let cmd_mixed = resolve_swarm_cli_command(&plugin_dir, Some(&mixed_env));
    assert!(
        cmd_mixed.starts_with("& \""),
        "stale .exe must beat .cmd per PATHEXT: {cmd_mixed}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn r1_agy_cli_skips_unexecutable_0610_and_falls_back_to_local_bin() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let root = fs::canonicalize(tmp.path())?;
    let home = root.join("home");
    let bad_dir = root.join("bad-bin");
    let good_dir = root.join("good-bin");
    let local_bin_dir = home.join(".local").join("bin");
    fs::create_dir_all(&bad_dir)?;
    fs::create_dir_all(&good_dir)?;
    fs::create_dir_all(&local_bin_dir)?;

    // 0610 is not executable by its owner despite having the group-execute bit set.
    let bad_agy = bad_dir.join("agy");
    fs::write(&bad_agy, b"#!/bin/sh\necho 'agy 0.0.1'\n")?;
    fs::set_permissions(&bad_agy, fs::Permissions::from_mode(0o610))?;

    let good_agy = good_dir.join("agy");
    fs::write(&good_agy, b"#!/bin/sh\necho 'agy 1.6.1'\n")?;
    fs::set_permissions(&good_agy, fs::Permissions::from_mode(0o755))?;

    let local_agy = local_bin_dir.join("agy");
    fs::write(&local_agy, b"#!/bin/sh\necho 'agy 1.6.2'\n")?;
    fs::set_permissions(&local_agy, fs::Permissions::from_mode(0o755))?;

    // 1. Native PATH search skips 0610 candidate and runs later 0755 `agy`.
    let out_skip = cli_cmd(&home, &home)
        .env(
            "PATH",
            format!("{}:{}:/usr/bin:/bin", bad_dir.display(), good_dir.display()),
        )
        .args(["doctor", "--json", "--no-acp"])
        .output_busy_retry()?;
    let rep_skip: Value = serde_json::from_slice(&out_skip.stdout)?;
    assert_eq!(
        rep_skip.pointer("/agyCli").and_then(Value::as_bool),
        Some(true),
        "0610 candidate must not block later executable agy: {rep_skip}"
    );
    assert_eq!(
        rep_skip.pointer("/agyCliVersion").and_then(Value::as_str),
        Some("1.6.1")
    );

    // 2. Non-login PATH without `agy` falls back to $HOME/.local/bin/agy.
    let out_local = cli_cmd(&home, &home)
        .env("PATH", "/usr/bin:/bin")
        .args(["doctor", "--json", "--no-acp"])
        .output_busy_retry()?;
    let rep_local: Value = serde_json::from_slice(&out_local.stdout)?;
    assert_eq!(
        rep_local.pointer("/agyCli").and_then(Value::as_bool),
        Some(true),
        "non-login PATH must fall back to ~/.local/bin/agy: {rep_local}"
    );
    assert_eq!(
        rep_local.pointer("/agyCliVersion").and_then(Value::as_str),
        Some("1.6.2")
    );

    // 3. Explicit empty PATH="" disables agy deterministically across doctor and installer.
    let out_empty = cli_cmd(&home, &home)
        .env("PATH", "")
        .args(["doctor", "--json", "--no-acp"])
        .output_busy_retry()?;
    let rep_empty: Value = serde_json::from_slice(&out_empty.stdout)?;
    assert_eq!(
        rep_empty.pointer("/agyCli").and_then(Value::as_bool),
        Some(false),
        "empty PATH must keep agy unavailable: {rep_empty}"
    );

    // 4. Relative HOME="." must NOT execute `./.local/bin/agy` from the current working directory.
    let out_rel_home = cli_cmd(&home, &home)
        .env("HOME", ".")
        .env("USERPROFILE", ".")
        .env("PATH", "/usr/bin:/bin")
        .args(["doctor", "--json", "--no-acp"])
        .output_busy_retry()?;
    let rep_rel: Value = serde_json::from_slice(&out_rel_home.stdout)?;
    assert_eq!(
        rep_rel.pointer("/agyCli").and_then(Value::as_bool),
        Some(false),
        "relative HOME must not trigger ./.local/bin/agy fallback: {rep_rel}"
    );
    Ok(())
}

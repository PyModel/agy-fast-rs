//! Integration tests for Wave 2 (`--cli` runner, `session-start`) and Phase 2
//! (`updater`, `benchmark`, `installer`). All tests run offline inside temp dirs.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use agy_fast::phase2::benchmark::{
    AnalyzeOptions, ParseTimeFilterOptions, analyze_paths, parse_time_filter,
    parse_transcript_jsonl,
};
use agy_fast::phase2::installer::rules::{
    apply_rules_profile_to_copied_plugin_dir, render_swarm_brief, restore_local_rule_files,
    snapshot_local_rule_files,
};
use agy_fast::phase2::installer::{parse_args, tool_profile_tools, validate_command_options};
use agy_fast::phase2::updater::{
    EnvMap, HttpClient, HttpResponse, UpdateChannel, UpdateState, compare_semver,
    detect_tag_hijack, fetch_latest_remote_version, parse_archive_checksums, parse_semver,
    resolve_updater_settings, skip_update_version, validate_redirect_url,
};
use agy_fast::utils::rules_profile::COMPACT_RULES_MARKER;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn run_bin(
    args: &[&str],
    cwd: &Path,
    home: &Path,
    stdin_bytes: Option<&[u8]>,
) -> Result<Output, Box<dyn std::error::Error>> {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn()?;
    if let Some(bytes) = stdin_bytes
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin.write_all(bytes)?;
    }
    Ok(child.wait_with_output()?)
}

#[test]
fn cli_runner_end_to_end_subcommands_and_exit_codes() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let work = tmp.path().join("work");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(work.join("src"))?;
    fs::write(
        work.join("src/demo.ts"),
        "export function alpha(n: number) {\n  return n + 1;\n}\nexport const MARKER = 99;\n",
    )?;

    let help = run_bin(&["--cli", "--help"], &work, &home, None)?;
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("search"));

    let empty = run_bin(&["--cli", ""], &work, &home, None)?;
    assert!(empty.status.success());

    let search = run_bin(&["--cli", "search", "--text", "MARKER"], &work, &home, None)?;
    assert!(search.status.success());
    assert!(String::from_utf8_lossy(&search.stdout).contains("src/demo.ts"));

    let outline = run_bin(&["--cli", "outline", "src/demo.ts"], &work, &home, None)?;
    assert!(outline.status.success());
    assert!(String::from_utf8_lossy(&outline.stdout).contains("alpha"));

    let missing_outline = run_bin(&["--cli", "outline", "src/nope.ts"], &work, &home, None)?;
    assert!(
        !missing_outline.status.success(),
        "all-missing outline must exit non-zero"
    );

    let slice = run_bin(&["--cli", "slice", "src/demo.ts:1-2"], &work, &home, None)?;
    assert!(slice.status.success());
    assert!(String::from_utf8_lossy(&slice.stdout).contains("export function alpha"));

    let edit = run_bin(
        &[
            "--cli",
            "edit",
            "--path",
            "src/demo.ts",
            "--old",
            "MARKER = 99",
            "--new",
            "MARKER = 100",
        ],
        &work,
        &home,
        None,
    )?;
    assert!(edit.status.success());
    assert!(fs::read_to_string(work.join("src/demo.ts"))?.contains("MARKER = 100"));

    let check_ok = run_bin(&["--cli", "check", "echo OK_CHECK"], &work, &home, None)?;
    assert!(check_ok.status.success());
    assert!(String::from_utf8_lossy(&check_ok.stdout).contains("OK_CHECK"));

    let check_fail = run_bin(&["--cli", "check", "exit 3"], &work, &home, None)?;
    assert!(!check_fail.status.success());
    Ok(())
}

#[test]
fn session_start_outputs_valid_json_snapshot() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let work = tmp.path().join("work");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&work)?;
    fs::write(work.join("package.json"), "{\"name\":\"demo\"}\n")?;

    let payload = json!({ "cwd": work.to_string_lossy() }).to_string();
    let out = run_bin(&["session-start"], &work, &home, Some(payload.as_bytes()))?;
    assert!(out.status.success());
    let parsed: Value = serde_json::from_slice(&out.stdout)?;
    let obj = parsed
        .as_object()
        .ok_or("session-start must emit a JSON object")?;
    assert!(
        !obj.is_empty(),
        "session-start must not fall back to empty {{}} on a valid workspace"
    );
    Ok(())
}

struct MockHttp {
    responses: BTreeMap<String, HttpResponse>,
}

impl HttpClient for MockHttp {
    fn get(
        &self,
        url: &str,
        _headers: &[(&str, &str)],
        _timeout_ms: u64,
    ) -> Result<HttpResponse, String> {
        self.responses
            .get(url)
            .cloned()
            .ok_or_else(|| format!("unexpected URL in offline mock: {url}"))
    }
}

#[test]
fn updater_semver_checksums_skip_and_mock_http() -> TestResult {
    assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3)));
    assert!(compare_semver("0.4.0", "0.3.9").is_gt());

    let mut known = BTreeMap::new();
    known.insert(
        "v0.4.0".to_owned(),
        "1111111111111111111111111111111111111111".to_owned(),
    );
    let prev = UpdateState {
        known_tag_commits: Some(known),
        ..UpdateState::default()
    };
    assert!(
        detect_tag_hijack(
            &prev,
            "v0.4.0",
            Some("2222222222222222222222222222222222222222"),
            None
        )
        .is_some()
    );
    assert!(
        detect_tag_hijack(
            &prev,
            "v0.4.0",
            Some("1111111111111111111111111111111111111111"),
            None
        )
        .is_none()
    );

    let sha = "a".repeat(64);
    let sums =
        parse_archive_checksums(&format!("{sha}  agy-fast-rs-aarch64-apple-darwin.tar.gz\n"))?;
    assert_eq!(
        sums.get("agy-fast-rs-aarch64-apple-darwin.tar.gz")
            .map(String::as_str),
        Some(sha.as_str())
    );
    assert!(parse_archive_checksums(&format!("{sha}  ../escape.tar.gz\n")).is_err());

    // Redirect host allowlist rejects untrusted hosts and non-HTTPS URLs.
    let allowed = ["github.com", "objects.githubusercontent.com"];
    assert!(
        validate_redirect_url(
            "https://objects.githubusercontent.com/releases/v0.4.0/agy-fast-rs.tar.gz",
            &allowed
        )
        .is_ok()
    );
    assert!(validate_redirect_url("https://evil.example/agy-fast-rs.tar.gz", &allowed).is_err());
    assert!(validate_redirect_url("http://github.com/example/agy-fast", &allowed).is_err());

    let tmp = tempfile::tempdir()?;
    let mut env: EnvMap = BTreeMap::new();
    env.insert("HOME".to_owned(), tmp.path().to_string_lossy().into_owned());
    env.insert("AGY_FAST_AUTO_UPDATE".to_owned(), "notify".to_owned());
    let settings = resolve_updater_settings(&env);
    assert_eq!(settings.channel, UpdateChannel::Release);

    let skipped = skip_update_version("v0.5.0", &env, None)?;
    assert_eq!(skipped.version, "0.5.0");

    // Mock HTTP: GitHub Releases API latest version discovery resolves tag commit SHA.
    let api_url = "https://api.github.com/repos/example/agy-fast/releases/latest";
    let ref_url = "https://api.github.com/repos/example/agy-fast/git/ref/tags/v0.4.0";
    let main_url = "https://api.github.com/repos/example/agy-fast/commits/main";
    let tag_sha = "3333333333333333333333333333333333333333";
    let main_sha = "4444444444444444444444444444444444444444";
    let mut responses = BTreeMap::new();
    responses.insert(
        api_url.to_owned(),
        HttpResponse {
            status: 200,
            body: json!({
                "tag_name": "v0.4.0",
                "html_url": "https://github.com/example/agy-fast/releases/tag/v0.4.0"
            })
            .to_string(),
        },
    );
    responses.insert(
        ref_url.to_owned(),
        HttpResponse {
            status: 200,
            body: json!({ "object": { "type": "commit", "sha": tag_sha } }).to_string(),
        },
    );
    responses.insert(
        main_url.to_owned(),
        HttpResponse {
            status: 200,
            body: json!({ "sha": main_sha, "html_url": "https://github.com/example/agy-fast/commit/4444" }).to_string(),
        },
    );
    let client = MockHttp { responses };
    let remote = fetch_latest_remote_version(
        "https://github.com/example/agy-fast",
        UpdateChannel::Release,
        5000,
        &env,
        Some(&client),
    )?;
    assert_eq!(remote.git_ref, "v0.4.0");
    assert_eq!(remote.version.as_deref(), Some("0.4.0"));
    assert_eq!(remote.commit_sha.as_deref(), Some(tag_sha));
    assert!(detect_tag_hijack(&prev, "v0.4.0", None, None).is_some());

    let main_remote = fetch_latest_remote_version(
        "https://github.com/example/agy-fast",
        UpdateChannel::Main,
        5000,
        &env,
        Some(&client),
    )?;
    assert_eq!(main_remote.git_ref, "main");
    assert_eq!(main_remote.commit_sha.as_deref(), Some(main_sha));

    // Per-field config parsing preserves valid preferences when one field is malformed.
    let cfg_path = tmp.path().join(".gemini/cache/agy-fast/config.json");
    if let Some(p) = cfg_path.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(
        &cfg_path,
        r#"{"autoUpdate":false,"toolProfile":"readonly","checkIntervalHours":"bad"}"#,
    )?;
    let parsed_cfg = agy_fast::phase2::updater::read_updater_config(&env);
    assert_eq!(parsed_cfg.auto_update, Some(Value::Bool(false)));
    assert_eq!(parsed_cfg.tool_profile.as_deref(), Some("readonly"));
    assert_eq!(parsed_cfg.check_interval_hours, None);

    // Updater CLI rejects missing --skip-version with JSON error and preserves JSON on --clear-skip.
    let bad_skip = run_bin(
        &["updater", "--json", "--skip-version"],
        tmp.path(),
        tmp.path(),
        None,
    )?;
    assert!(!bad_skip.status.success());
    let bad_json: Value = serde_json::from_slice(&bad_skip.stdout)?;
    assert_eq!(bad_json["status"], "error");
    let clear_ok = run_bin(
        &["updater", "--json", "--clear-skip"],
        tmp.path(),
        tmp.path(),
        None,
    )?;
    assert!(clear_ok.status.success());
    let clear_json: Value = serde_json::from_slice(&clear_ok.stdout)?;
    assert_eq!(clear_json["cleared"], Value::Bool(true));
    Ok(())
}

#[test]
fn benchmark_offline_transcript_analysis_and_cli() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    fs::create_dir_all(&home)?;
    let logs_dir = tmp.path().join("conv-1");
    fs::create_dir_all(&logs_dir)?;
    let transcript = logs_dir.join("transcript.jsonl");
    let raw = [
        r#"{"step_index":0,"type":"USER_INPUT","content":"hi","created_at":"2026-11-19T10:00:00.000Z"}"#,
        "not-json",
        r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-11-19T10:00:01.000Z","input_tokens":100,"output_tokens":20}"#,
    ]
    .join("\n");
    fs::write(&transcript, &raw)?;

    let steps = parse_transcript_jsonl(&raw);
    assert_eq!(steps.len(), 2);

    assert!(parse_time_filter("7d", ParseTimeFilterOptions::default()).is_some());
    assert!(
        parse_time_filter(
            "2026-01-01",
            ParseTimeFilterOptions {
                end_of_day_if_date_only: true,
                now_ms: None,
            }
        )
        .is_some()
    );

    let mut opts = AnalyzeOptions::default();
    let metrics = analyze_paths(&[logs_dir.to_string_lossy().into_owned()], &mut opts)?;
    assert_eq!(metrics.sessions, 1);

    let help = run_bin(&["benchmark", "--help"], tmp.path(), &home, None)?;
    assert!(help.status.success());

    let analyze = run_bin(
        &["benchmark", "analyze", &logs_dir.to_string_lossy()],
        tmp.path(),
        &home,
        None,
    )?;
    assert!(analyze.status.success());
    let analyze_stdout = String::from_utf8_lossy(&analyze.stdout);
    assert!(
        !analyze_stdout.trim().is_empty() && analyze_stdout.contains('1'),
        "expected benchmark analyze output with session count, got: {analyze_stdout}"
    );
    Ok(())
}

#[test]
fn installer_args_rules_preservation_and_status_doctor_cli() -> TestResult {
    let parsed = parse_args(&[
        "install".to_owned(),
        "--profile".to_owned(),
        "readonly".to_owned(),
    ])?;
    validate_command_options(&parsed)?;
    assert!(tool_profile_tools("full").is_some());

    let brief = render_swarm_brief(None, "/opt/agy-fast/mcp-server");
    assert!(brief.contains("agy-fast"));

    // Preserve AGENTS.local.md across snapshot/restore and apply compact rules profile.
    let tmp = tempfile::tempdir()?;
    let plugin = tmp.path().join("plugin");
    fs::create_dir_all(plugin.join("rules"))?;
    fs::write(plugin.join("plugin.json"), "{\"name\":\"agy-fast\"}\n")?;
    fs::write(plugin.join("rules/AGENTS.md"), "# default rules\n")?;
    let local_body = "---\ntrigger: always_on\n---\n# keep me\n";
    fs::write(plugin.join("rules/AGENTS.local.md"), local_body)?;

    let (preserved, skipped) = snapshot_local_rule_files(&plugin);
    assert!(!preserved.is_empty());
    assert!(skipped.is_empty());

    fs::remove_file(plugin.join("rules/AGENTS.local.md"))?;
    let (restored, _) = restore_local_rule_files(&plugin, &preserved)?;
    assert_eq!(restored.len(), 1);
    assert_eq!(
        fs::read_to_string(plugin.join("rules/AGENTS.local.md"))?,
        local_body
    );

    let (changed, skip_reason) =
        apply_rules_profile_to_copied_plugin_dir(&plugin, "compact", None)?;
    assert!(changed);
    assert!(skip_reason.is_none());
    assert!(fs::read_to_string(plugin.join("rules/AGENTS.md"))?.contains(COMPACT_RULES_MARKER));

    // CLI status / doctor / swarm-brief against isolated HOME.
    let home = tmp.path().join("home");
    fs::create_dir_all(&home)?;
    let swarm = run_bin(&["swarm-brief"], tmp.path(), &home, None)?;
    assert!(swarm.status.success());
    let status = run_bin(&["status", "--json"], tmp.path(), &home, None)?;
    let status_json: Value = serde_json::from_slice(&status.stdout)?;
    assert!(
        status_json.as_object().is_some_and(|m| !m.is_empty()),
        "status --json must emit a non-empty JSON object, got: {status_json}"
    );
    let doctor = run_bin(&["doctor", "--json"], tmp.path(), &home, None)?;
    let doctor_json: Value = serde_json::from_slice(&doctor.stdout)?;
    assert!(
        doctor_json.as_object().is_some_and(|m| !m.is_empty()),
        "doctor --json must emit a non-empty JSON object, got: {doctor_json}"
    );
    Ok(())
}

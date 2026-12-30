//! Integration tests for Wave 2 (`--cli` runner, `session-start`) and Phase 2
//! (`updater`, `benchmark`, `installer`). All tests run offline inside temp dirs.

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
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
use agy_fast::phase2::installer::shims::{extract_legacy_ps1_shim_target, is_legacy_owned_ps1};
use agy_fast::phase2::installer::{parse_args, tool_profile_tools, validate_command_options};
use agy_fast::phase2::updater::{
    AutoUpdateMode, EnvMap, HttpClient, HttpResponse, UpdateChannel, UpdateState, compare_semver,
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
    let mut child = cmd.spawn_busy_retry()?;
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
    let home_str = tmp.path().to_string_lossy().into_owned();
    env.insert("HOME".to_owned(), home_str.clone());
    env.insert("USERPROFILE".to_owned(), home_str);
    let default_settings = resolve_updater_settings(&env);
    assert_eq!(default_settings.mode, AutoUpdateMode::Auto);
    assert_eq!(default_settings.channel, UpdateChannel::Release);

    env.insert("AGY_FAST_AUTO_UPDATE".to_owned(), "notify".to_owned());
    let settings = resolve_updater_settings(&env);
    assert_eq!(settings.mode, AutoUpdateMode::Notify);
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

#[cfg(unix)]
#[test]
fn coderabbit_regressions_skip_reason_no_enable_and_untrusted_path_shim() -> TestResult {
    use agy_fast::phase2::installer::config::copied_plugin_skip_reason;
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    // Missing directory returns Some("missing"), never None.
    assert_eq!(
        copied_plugin_skip_reason(&tmp.path().join("absent-plugin")),
        Some("missing")
    );

    // Untrusted workspace-local PATH executable must NOT be executed during doctor.
    let home = tmp.path().join("home");
    let gemini = home.join(".gemini");
    let ws = tmp.path().join("workspace");
    let ws_bin = ws.join("tools");
    let canary = tmp.path().join("canary-ran");
    let mock_bin = tmp.path().join("mock-bin");
    let mock_log = tmp.path().join("agy-no-enable.log");
    for d in [&home, &ws_bin, &mock_bin] {
        fs::create_dir_all(d)?;
    }
    for name in ["agy-fast-mcp", "agy-fast"] {
        let p = ws_bin.join(name);
        fs::write(
            &p,
            format!(
                "#!/bin/sh\necho ran > '{}'\necho agy-fast\n",
                canary.display()
            ),
        )?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
    }
    let mock_agy = mock_bin.join("agy");
    fs::write(
        &mock_agy,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$1\" in --version) echo '1.6.1';; esac\nexit 0\n",
            mock_log.display()
        ),
    )?;
    fs::set_permissions(&mock_agy, fs::Permissions::from_mode(0o755))?;
    let path_env = format!("{}:{}:/usr/bin:/bin", mock_bin.display(), ws_bin.display());

    // Global install --no-enable must stay on filesystem path and never call `agy plugin install`.
    let inst = Command::new(BIN)
        .args(["install", "--no-enable", "--no-acp"])
        .current_dir(&ws)
        .env("HOME", &home)
        .env("GEMINI_HOME", &gemini)
        .env("PATH", &path_env)
        .env("AGY_FAST_PLUGIN_SOURCE", "embedded")
        .output_busy_retry()?;
    assert!(
        inst.status.success(),
        "install --no-enable failed: {}",
        String::from_utf8_lossy(&inst.stderr)
    );
    let agy_log = fs::read_to_string(&mock_log).unwrap_or_default();
    assert!(
        !agy_log.contains("plugin install"),
        "--no-enable must not delegate to agy plugin install, log:\n{agy_log}"
    );

    // Doctor must refuse to probe workspace-local PATH binaries.
    let doc = Command::new(BIN)
        .args(["doctor", "--json", "--no-acp"])
        .current_dir(&ws)
        .env("HOME", &home)
        .env("GEMINI_HOME", &gemini)
        .env("PATH", &path_env)
        .output_busy_retry()?;
    assert!(doc.status.success());
    assert!(
        !canary.exists(),
        "doctor executed untrusted workspace PATH binary!"
    );
    let doc_json: Value = serde_json::from_slice(&doc.stdout)?;
    let shims = doc_json["binShims"].as_array().ok_or("binShims array")?;
    assert!(
        shims.iter().all(|s| s["status"] == "unmanaged"),
        "untrusted workspace PATH binary must be unmanaged: {shims:?}"
    );

    // Nested cwd inside a repo with `ws/.git` must still refuse `ws/tools` on PATH.
    fs::create_dir_all(ws.join(".git"))?;
    let nested = ws.join("a/b/nested");
    fs::create_dir_all(&nested)?;
    let doc_nested = Command::new(BIN)
        .args(["doctor", "--json", "--no-acp"])
        .current_dir(&nested)
        .env("HOME", &home)
        .env("GEMINI_HOME", &gemini)
        .env("PATH", &path_env)
        .output_busy_retry()?;
    assert!(doc_nested.status.success());
    assert!(
        !canary.exists(),
        "doctor executed untrusted repo-level PATH binary from nested cwd!"
    );
    let nested_json: Value = serde_json::from_slice(&doc_nested.stdout)?;
    let nested_shims = nested_json["binShims"].as_array().ok_or("binShims array")?;
    assert!(
        nested_shims.iter().all(|s| s["status"] == "unmanaged"),
        "nested cwd must still report repo PATH binary as unmanaged: {nested_shims:?}"
    );

    // Nested repo under an allowlisted root (`~/.cargo/bin/repo/tools`) must NOT be executed.
    let cargo_bin = home.join(".cargo/bin");
    let cargo_repo = cargo_bin.join("repo");
    let cargo_repo_tools = cargo_repo.join("tools");
    let cargo_repo_sub = cargo_repo.join("sub");
    let nested_cargo_canary = tmp.path().join("nested-cargo-canary");
    for d in [&cargo_repo.join(".git"), &cargo_repo_tools, &cargo_repo_sub] {
        fs::create_dir_all(d)?;
    }
    for name in ["agy-fast-mcp", "agy-fast"] {
        let p = cargo_repo_tools.join(name);
        fs::write(
            &p,
            format!(
                "#!/bin/sh\necho ran > '{}'\necho agy-fast\n",
                nested_cargo_canary.display()
            ),
        )?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
    }
    let cargo_repo_path = format!(
        "{}:{}:/usr/bin:/bin",
        mock_bin.display(),
        cargo_repo_tools.display()
    );
    let doc_cargo_repo = Command::new(BIN)
        .args(["doctor", "--json", "--no-acp"])
        .current_dir(&cargo_repo_sub)
        .env("HOME", &home)
        .env("GEMINI_HOME", &gemini)
        .env("PATH", &cargo_repo_path)
        .output_busy_retry()?;
    assert!(doc_cargo_repo.status.success());
    assert!(
        !nested_cargo_canary.exists(),
        "doctor executed untrusted repo binary nested inside ~/.cargo/bin!"
    );
    let cargo_repo_json: Value = serde_json::from_slice(&doc_cargo_repo.stdout)?;
    let cargo_repo_shims = cargo_repo_json["binShims"]
        .as_array()
        .ok_or("binShims array")?;
    assert!(
        cargo_repo_shims.iter().all(|s| s["status"] == "unmanaged"),
        "repo binary nested under ~/.cargo/bin must be unmanaged: {cargo_repo_shims:?}"
    );

    // Trusted `$HOME/.cargo/bin` executable must be accepted as external even when cwd == $HOME.
    for name in ["agy-fast-mcp", "agy-fast"] {
        let p = cargo_bin.join(name);
        fs::write(&p, "#!/bin/sh\necho agy-fast\n")?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
    }
    let cargo_path = format!(
        "{}:{}:/usr/bin:/bin",
        mock_bin.display(),
        cargo_bin.display()
    );
    let doc_cargo = Command::new(BIN)
        .args(["doctor", "--json", "--no-acp"])
        .current_dir(&home)
        .env("HOME", &home)
        .env("GEMINI_HOME", &gemini)
        .env("PATH", &cargo_path)
        .output_busy_retry()?;
    assert!(doc_cargo.status.success());
    let cargo_json: Value = serde_json::from_slice(&doc_cargo.stdout)?;
    let cargo_shims = cargo_json["binShims"].as_array().ok_or("binShims array")?;
    assert!(
        cargo_shims.iter().all(|s| s["status"] == "external"),
        "trusted ~/.cargo/bin shims must be external even when cwd == HOME: {cargo_shims:?}"
    );
    Ok(())
}

#[test]
fn updater_cli_rejects_control_chars_before_trimming() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    fs::create_dir_all(&home)?;
    for args in [
        vec!["updater", "--plugin-dir", "\n/tmp/plugin", "--json"],
        vec!["updater", "--plugin-dir=\r/tmp/plugin", "--json"],
        vec!["updater", "--plugin-dir", "\t/tmp/plugin", "--json"],
        vec!["updater", "--plugin-dir=/tmp/plugin\t", "--json"],
        vec!["updater", "--skip-version", "\n1.2.3", "--json"],
        vec!["updater", "--skip-version=1.2.3\r", "--json"],
        vec!["updater", "--skip-version", "\t1.2.3", "--json"],
        vec!["updater", "--skip-version=1.2.3\t", "--json"],
    ] {
        let out = run_bin(&args, tmp.path(), &home, None)?;
        assert!(
            !out.status.success(),
            "expected failure for {args:?}, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            combined.contains("Invalid or missing value for"),
            "unexpected output for {args:?}: {combined}"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn sync_staged_dir_rejects_destination_symlink_before_mutating() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let stage = tmp.path().join("stage");
    let dst = tmp.path().join("dst");
    let ext = tmp.path().join("external.json");
    fs::create_dir_all(&stage)?;
    fs::create_dir_all(&dst)?;
    fs::write(stage.join("hooks.json"), "{\"new\":true}\n")?;
    fs::write(stage.join("plugin.json"), "{\"name\":\"agy-fast\"}\n")?;
    fs::write(dst.join("hooks.json"), "{\"sentinel\":true}\n")?;
    fs::write(&ext, "{\"external\":true}\n")?;
    std::os::unix::fs::symlink(&ext, dst.join("plugin.json"))?;

    let Err(err) = agy_fast::phase2::installer::bundle::sync_staged_dir_in_place_atomically(
        &stage,
        &dst,
        None,
        &["hooks.json", "plugin.json"],
    ) else {
        return Err("must reject destination symlink".into());
    };
    assert!(
        err.to_string()
            .contains("Refusing to overwrite non-regular file"),
        "unexpected error: {err}"
    );
    assert_eq!(
        fs::read_to_string(dst.join("hooks.json"))?,
        "{\"sentinel\":true}\n"
    );
    assert!(
        fs::symlink_metadata(dst.join("plugin.json"))?
            .file_type()
            .is_symlink()
    );
    Ok(())
}

#[test]
fn legacy_ps1_shim_parses_unicode_json_target_and_rejects_sibling_prefix() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let plugin_dir = tmp.path().join("José-日本語").join("agy-fast");
    let expected_bin = plugin_dir.join("bin").join("agy-fast-mcp");
    let sibling_bin = tmp
        .path()
        .join("José-日本語")
        .join("agy-fast-2")
        .join("bin")
        .join("agy-fast-mcp");
    let shim_dir = tmp.path().join("shims");
    fs::create_dir_all(&shim_dir)?;

    let owned_json = serde_json::to_string(&expected_bin.to_string_lossy().into_owned())?;
    let sibling_json = serde_json::to_string(&sibling_bin.to_string_lossy().into_owned())?;

    let owned_txt = format!("# agy-fast-managed-shim\r\n# agy-fast-target: {owned_json}\r\n");
    assert_eq!(
        extract_legacy_ps1_shim_target(&owned_txt),
        Some(expected_bin.clone())
    );
    let owned_path = shim_dir.join("owned.ps1");
    fs::write(&owned_path, &owned_txt)?;
    assert!(is_legacy_owned_ps1(&owned_path, &expected_bin, &plugin_dir));

    let sibling_path = shim_dir.join("sibling.ps1");
    fs::write(
        &sibling_path,
        format!("# agy-fast-managed-shim\r\n# agy-fast-target: {sibling_json}\r\n"),
    )?;
    assert!(!is_legacy_owned_ps1(
        &sibling_path,
        &expected_bin,
        &plugin_dir
    ));

    let unmarked_path = shim_dir.join("unmarked.ps1");
    fs::write(
        &unmarked_path,
        format!("# agy-fast-target: {owned_json}\r\n"),
    )?;
    assert_eq!(
        extract_legacy_ps1_shim_target(&fs::read_to_string(&unmarked_path)?),
        None
    );
    assert!(!is_legacy_owned_ps1(
        &unmarked_path,
        &expected_bin,
        &plugin_dir
    ));

    let substring_only = shim_dir.join("substring.ps1");
    fs::write(
        &substring_only,
        format!(
            "# agy-fast-managed-shim\r\nWrite-Output \"{}\"\r\n",
            expected_bin.display()
        ),
    )?;
    assert!(!is_legacy_owned_ps1(
        &substring_only,
        &expected_bin,
        &plugin_dir
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn default_shim_dir_recognizes_external_binary_without_owning_it() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let local_bin = home.join(".local/bin");
    fs::create_dir_all(&local_bin)?;
    let path_env = format!("{}:/usr/bin:/bin", local_bin.display());

    let inst = Command::new(BIN)
        .args(["install", "--no-enable", "--no-acp"])
        .current_dir(tmp.path())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("PATH", &path_env)
        .env("AGY_FAST_PLUGIN_SOURCE", "embedded")
        .env_remove("GEMINI_HOME")
        .output_busy_retry()?;
    assert!(
        inst.status.success(),
        "{}",
        String::from_utf8_lossy(&inst.stderr)
    );

    for name in ["agy-fast-mcp", "agy-fast"] {
        let p = local_bin.join(name);
        fs::copy(BIN, &p)?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
    }

    let doc = Command::new(BIN)
        .args(["doctor", "--json", "--no-acp"])
        .current_dir(tmp.path())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("PATH", &path_env)
        .env_remove("GEMINI_HOME")
        .output_busy_retry()?;
    assert!(
        doc.status.success(),
        "{}",
        String::from_utf8_lossy(&doc.stderr)
    );
    let report: Value = serde_json::from_slice(&doc.stdout)?;
    let shims = report["binShims"].as_array().ok_or("missing binShims")?;
    assert!(
        shims.iter().all(|s| s["status"] == "external"),
        "expected external status for regular binaries in default shim dir: {shims:?}"
    );

    let uninst = Command::new(BIN)
        .args(["uninstall", "--no-acp"])
        .current_dir(tmp.path())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("PATH", &path_env)
        .env_remove("GEMINI_HOME")
        .output_busy_retry()?;
    assert!(
        uninst.status.success(),
        "{}",
        String::from_utf8_lossy(&uninst.stderr)
    );
    assert!(local_bin.join("agy-fast-mcp").is_file());
    assert!(local_bin.join("agy-fast").is_file());
    Ok(())
}

#[cfg(unix)]
#[test]
fn agy_delegation_verifies_rules_isolates_gemini_home_and_guards_uninstall() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let mock_bin = tmp.path().join("mock-bin");
    let iso_gemini = tmp.path().join("iso-gemini");
    let iso_rules = iso_gemini.join("config/plugins/agy-fast/rules");
    let unmanaged = tmp.path().join("unmanaged-dir");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&mock_bin)?;
    fs::create_dir_all(&iso_rules)?;
    fs::create_dir_all(&unmanaged)?;
    fs::write(iso_rules.join("AGENTS.local.md"), "keep-iso-rule\n")?;
    fs::write(unmanaged.join("keep.txt"), "do-not-delete\n")?;

    let mock_agy = mock_bin.join("agy");
    let script = format!(
        concat!(
            "#!/bin/sh\n",
            "DST=\"${{GEMINI_HOME:-$HOME/.gemini}}/config/plugins/agy-fast\"\n",
            "case \"$1\" in\n",
            "  --version) echo '1.6.1'; exit 0 ;;\n",
            "  plugin) case \"$2\" in\n",
            "    install)\n",
            "      rm -rf \"$DST\" && mkdir -p \"$(dirname \"$DST\")\" && cp -Rp \"$3\" \"$DST\"\n",
            "      printf '# stale\\n' > \"$DST/$MOCK_STALE_FILE\"\n",
            "      exit 0 ;;\n",
            "    uninstall) [ \"${{MOCK_UNINST_FAIL:-0}}\" = \"1\" ] && exit 1; rm -rf \"$DST\"; exit 0 ;;\n",
            "    enable|disable) exit 0 ;;\n",
            "    list)\n",
            "      if [ \"${{MOCK_LIST_FAIL:-0}}\" = \"1\" ]; then exit 1; fi\n",
            "      if [ \"${{MOCK_LIST_UNMANAGED:-0}}\" = \"1\" ]; then echo '[{{\"name\":\"agy-fast\",\"enabled\":true,\"path\":\"{}\"}}]'; exit 0; fi\n",
            "      if [ -f \"$DST/plugin.json\" ]; then echo '[{{\"name\":\"agy-fast\",\"enabled\":true,\"source\":\"antigravity\"}}]'; else echo '[]'; fi; exit 0 ;;\n",
            "    validate) echo '{{\"findings\":[]}}'; exit 0 ;;\n",
            "  esac ;;\n",
            "esac\nexit 0\n"
        ),
        unmanaged.display()
    );
    fs::write(&mock_agy, script)?;
    fs::set_permissions(&mock_agy, fs::Permissions::from_mode(0o755))?;
    let path_env = format!("{}:/usr/bin:/bin", mock_bin.display());

    // A same-version agy install can leave one file stale despite reporting success.
    for stale in ["rules/AGENTS.md", "README.md"] {
        let inst = Command::new(BIN)
            .args(["install", "--rules-profile", "compact", "--no-acp"])
            .current_dir(tmp.path())
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("GEMINI_HOME", &iso_gemini)
            .env("PATH", &path_env)
            .env("MOCK_STALE_FILE", stale)
            .env("AGY_FAST_PLUGIN_SOURCE", "embedded")
            .output_busy_retry()?;
        let stderr = String::from_utf8_lossy(&inst.stderr);
        assert!(inst.status.success(), "{stderr}");
        assert!(
            stderr.contains("filesystem fallback"),
            "expected fallback warning when agy left {stale} stale, got: {stderr}"
        );
        assert_eq!(
            fs::read(home.join(".gemini/config/plugins/agy-fast/README.md"))?,
            include_bytes!("../assets/plugin-readme.md")
        );
    }

    // GEMINI_HOME is stripped before invoking agy, preserving isolated local rules.
    assert!(
        fs::read_to_string(iso_rules.join("AGENTS.local.md"))?.contains("keep-iso-rule"),
        "agy must not clobber isolated GEMINI_HOME local rule"
    );

    // Remove primary bundle so uninstall exercises registry-only paths.
    fs::remove_dir_all(home.join(".gemini/config/plugins/agy-fast"))?;

    let guarded = Command::new(BIN)
        .args(["uninstall", "--no-acp"])
        .current_dir(tmp.path())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("PATH", &path_env)
        .env("MOCK_LIST_UNMANAGED", "1")
        .env_remove("GEMINI_HOME")
        .output_busy_retry()?;
    assert!(
        !guarded.status.success(),
        "must refuse unmanaged registry path"
    );
    assert!(unmanaged.join("keep.txt").is_file());

    let unconfirmed = Command::new(BIN)
        .args(["uninstall", "--no-acp"])
        .current_dir(tmp.path())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("PATH", &path_env)
        .env("MOCK_LIST_FAIL", "1")
        .env("MOCK_UNINST_FAIL", "1")
        .env_remove("GEMINI_HOME")
        .output_busy_retry()?;
    assert!(
        !unconfirmed.status.success(),
        "must fail instead of claiming Nothing to remove when list and uninstall fail"
    );
    Ok(())
}

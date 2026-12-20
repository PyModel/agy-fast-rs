use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::apply::{acquire_update_lock, run_plugin_update};
use super::checksum::{
    compare_semver, detect_tag_hijack, is_checksums_required, parse_sha256_sums,
    verify_staged_checksums,
};
use super::http::{
    HttpClient, HttpResponse, fetch_release_checksums_asset, response_body_cap_for_url,
    validate_redirect_url,
};
use super::now_iso;
use super::remote::{sync_runtime_files_atomically, validate_repo_url};
use super::state::{
    apply_node_command_to_hooks_config, apply_tool_loading_to_mcp_config, clear_skipped_version,
    is_agy_fast_native_binary, parse_iso_ms, parse_update_channel, resolve_node_command_for_plugin,
    skip_update_version,
};
use super::types::{
    ALLOWED_GITHUB_ASSET_HOSTS, ChecksumsAssetResult, DEFAULT_REPO_URL, EnvMap,
    MAX_CHECKSUMS_BYTES, MAX_GITHUB_API_BYTES, ToolLoadingMode, ToolProfile, UPDATER_RUNTIME_FILES,
    UpdateChannel, UpdateRunOptions, UpdateRunStatus, UpdateState, redact_url_userinfo,
};

struct MockHttpClient {
    responses: BTreeMap<String, Result<HttpResponse, String>>,
}

impl HttpClient for MockHttpClient {
    fn get(
        &self,
        url: &str,
        _headers: &[(&str, &str)],
        _timeout_ms: u64,
    ) -> Result<HttpResponse, String> {
        self.responses
            .get(url)
            .cloned()
            .unwrap_or_else(|| Err(format!("unexpected mock URL: {url}")))
    }
}

#[test]
fn channel_and_repo_validation() {
    assert_eq!(parse_update_channel("release"), Some("release"));
    assert_eq!(parse_update_channel("STABLE"), Some("release"));
    assert_eq!(parse_update_channel("nightly"), Some("main"));
    assert_eq!(parse_update_channel("edge"), Some("main"));
    assert_eq!(parse_update_channel("beta"), None);

    assert!(validate_repo_url("https://github.com/PyModel/agy-fast-rs.git").is_ok());
    assert!(validate_repo_url("git@github.com:PyModel/agy-fast-rs.git").is_ok());
    assert!(validate_repo_url("--upload-pack=evil").is_err());
    assert!(validate_repo_url("https://example.com/a\nb").is_err());
}

#[test]
fn semver_ordering_and_tag_hijack() {
    assert_eq!(compare_semver("v0.3.2", "0.3.10"), Ordering::Less);
    assert_eq!(compare_semver("1.0.0", "v1.0.0"), Ordering::Equal);
    assert_eq!(compare_semver("2.0.0", "1.9.9"), Ordering::Greater);

    let sha_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let sha_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let mut known = BTreeMap::new();
    known.insert("v0.4.0".to_string(), sha_a.to_string());
    let state = UpdateState {
        known_tag_commits: Some(known),
        ..UpdateState::default()
    };
    assert!(detect_tag_hijack(&state, "v0.4.0", Some(sha_a), None).is_none());
    assert!(detect_tag_hijack(&state, "v0.4.0", Some(sha_b), None).is_some());
}

#[test]
fn skip_and_clear_version_roundtrip() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut env = EnvMap::new();
    env.insert(
        "AGY_FAST_CACHE_DIR".to_string(),
        dir.path().to_string_lossy().into_owned(),
    );
    let skipped = skip_update_version("v0.4.1", &env, None)?;
    assert_eq!(skipped.version, "0.4.1");
    assert_eq!(skipped.state.skipped_version.as_deref(), Some("0.4.1"));

    let cleared = clear_skipped_version(&env, None)?;
    assert!(cleared.skipped_version.is_none());
    assert!(skip_update_version("not-a-semver", &env, None).is_err());
    Ok(())
}

#[test]
fn checksums_asset_rejects_untrusted_host() {
    let mut responses = BTreeMap::new();
    responses.insert(
            "https://api.github.com/repos/PyModel/agy-fast-rs/releases/tags/v0.4.0".to_string(),
            Ok(HttpResponse {
                status: 200,
                body: r#"{"assets":[{"name":"SHA256SUMS.txt","browser_download_url":"https://evil.example/SHA256SUMS.txt"}]}"#.to_string(),
            }),
        );
    let client = MockHttpClient { responses };
    let res = fetch_release_checksums_asset(DEFAULT_REPO_URL, "v0.4.0", 1_000, &client);
    assert!(matches!(
        res,
        ChecksumsAssetResult::Error { fatal: true, .. }
    ));
}

#[test]
fn now_iso_matches_millisecond_utc_rfc3339() {
    let iso = now_iso();
    assert_eq!(iso.len(), 24, "unexpected now_iso format: {iso}");
    assert!(iso.ends_with('Z'), "expected trailing Z: {iso}");
    assert_eq!(iso.as_bytes().get(4), Some(&b'-'));
    assert_eq!(iso.as_bytes().get(7), Some(&b'-'));
    assert_eq!(iso.as_bytes().get(10), Some(&b'T'));
    assert_eq!(iso.as_bytes().get(13), Some(&b':'));
    assert_eq!(iso.as_bytes().get(16), Some(&b':'));
    assert_eq!(iso.as_bytes().get(19), Some(&b'.'));
    assert!(parse_iso_ms(Some(&iso)).is_some());
}

#[test]
fn resolve_node_ignores_native_agy_fast_binary_and_redacts_url() {
    assert!(is_agy_fast_native_binary(Path::new(
        "/usr/local/bin/agy-fast-mcp"
    )));
    assert!(is_agy_fast_native_binary(Path::new(
        "C:\\bin\\agy-fast.exe"
    )));
    assert!(!is_agy_fast_native_binary(Path::new("/usr/local/bin/node")));
    let env = EnvMap::new();
    assert_eq!(
        resolve_node_command_for_plugin("auto", &env, Some("/Users/x/.gemini/bin/agy-fast-mcp")),
        "node"
    );
    assert_eq!(
        redact_url_userinfo("https://user:ghp_secret@github.com/org/repo"),
        "https://<redacted>@github.com/org/repo"
    );
    assert_eq!(
        redact_url_userinfo("https://github.com/org/repo"),
        "https://github.com/org/repo"
    );
}

#[test]
fn redirect_url_validation_hardening() {
    assert!(
        validate_redirect_url(
            "https://objects.githubusercontent.com/bucket/SHA256SUMS.txt",
            ALLOWED_GITHUB_ASSET_HOSTS,
        )
        .is_ok()
    );
    assert!(
        validate_redirect_url(
            "https://api.github.com:443/repos/PyModel/agy-fast-rs",
            ALLOWED_GITHUB_ASSET_HOSTS,
        )
        .is_ok()
    );
    for bad in [
        "",
        "http://github.com/PyModel/agy-fast-rs",
        "https://github.com:8443/PyModel/agy-fast-rs",
        "https://evil.example/SHA256SUMS.txt",
        "https://user:pass@github.com/PyModel/agy-fast-rs",
        "https://127.0.0.1/SHA256SUMS.txt",
        "https://[::1]/SHA256SUMS.txt",
        "https://localhost/SHA256SUMS.txt",
        "https://github.com/foo\r\nX-Injected: 1",
        "https://github.com/foo\n",
        "/relative/path",
        "//evil.example/foo",
    ] {
        assert!(
            validate_redirect_url(bad, ALLOWED_GITHUB_ASSET_HOSTS).is_err(),
            "expected rejection for: {bad:?}"
        );
    }
    assert_eq!(
        response_body_cap_for_url("https://api.github.com/repos/PyModel/agy-fast-rs/releases"),
        MAX_GITHUB_API_BYTES
    );
    assert_eq!(
        response_body_cap_for_url("https://objects.githubusercontent.com/abc"),
        MAX_CHECKSUMS_BYTES
    );
    assert_eq!(
        response_body_cap_for_url(
            "https://github.com/PyModel/agy-fast-rs/releases/download/v1.0.0/SHA256SUMS.txt"
        ),
        MAX_CHECKSUMS_BYTES
    );
}

#[test]
fn checksum_parser_rejects_drive_letters_and_verify_checks_optional_files() -> Result<(), String> {
    let sha = "a".repeat(64);
    assert!(parse_sha256_sums(&format!("{sha}  C:/Windows/System32/cmd.exe\n")).is_err());
    assert!(parse_sha256_sums(&format!("{sha}  d:relative.txt\n")).is_err());

    let staging = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut sums = String::new();
    for &rel in UPDATER_RUNTIME_FILES {
        let p = staging.path().join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let data = format!("content-{rel}");
        fs::write(&p, data.as_bytes()).map_err(|e| e.to_string())?;
        let digest = hex::encode(Sha256::digest(data.as_bytes()));
        let _ = std::fmt::Write::write_fmt(&mut sums, format_args!("{digest}  {rel}\n"));
    }
    let ok_res = verify_staged_checksums(staging.path(), &sums, None, None);
    assert!(ok_res.ok, "expected valid checksums: {:?}", ok_res.reason);

    // Adding an unchecksummed optional file must fail closed.
    let opt_path = staging.path().join("CHANGELOG.md");
    fs::write(&opt_path, b"unverified").map_err(|e| e.to_string())?;
    let bad_res = verify_staged_checksums(staging.path(), &sums, None, None);
    assert!(!bad_res.ok);

    #[cfg(unix)]
    {
        let _ = fs::remove_file(&opt_path);
        let license_path = staging.path().join("LICENSE");
        let outside = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
        let _ = fs::remove_file(&license_path);
        std::os::unix::fs::symlink(outside.path(), &license_path).map_err(|e| e.to_string())?;
        let sym_res = verify_staged_checksums(staging.path(), &sums, None, None);
        assert!(!sym_res.ok);
    }
    Ok(())
}

#[test]
fn sync_rolls_back_on_missing_staged_file() -> Result<(), String> {
    let src = tempfile::tempdir().map_err(|e| e.to_string())?;
    let dst = tempfile::tempdir().map_err(|e| e.to_string())?;
    fs::write(dst.path().join("mcp_config.json"), b"{\"old\":true}").map_err(|e| e.to_string())?;
    // Provide the first two runtime files (replacing one, creating one), then omit the third.
    fs::write(src.path().join("mcp_config.json"), b"{\"new\":true}").map_err(|e| e.to_string())?;
    fs::write(src.path().join("hooks.json"), b"{}").map_err(|e| e.to_string())?;

    assert!(sync_runtime_files_atomically(src.path(), dst.path()).is_err());
    let after = fs::read(dst.path().join("mcp_config.json")).map_err(|e| e.to_string())?;
    assert_eq!(after, b"{\"old\":true}");
    assert!(!dst.path().join("hooks.json").exists());
    Ok(())
}

#[test]
fn native_install_preserves_mcp_and_hooks_and_lock_is_exclusive() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let bin_dir = dir.path().join("bin");
    fs::create_dir_all(&bin_dir).map_err(|e| e.to_string())?;
    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let bin_path = bin_dir.join(bin_name);
    fs::write(&bin_path, b"bin").map_err(|e| e.to_string())?;
    let mcp_json = serde_json::json!({
        "mcpServers": {
            "fast": {
                "command": bin_path.to_string_lossy(),
                "args": []
            }
        }
    });
    fs::write(dir.path().join("mcp_config.json"), mcp_json.to_string())
        .map_err(|e| e.to_string())?;
    let hooks_json = serde_json::json!({
        "agy-fast-snapshot": {
            "SessionStart": [{ "command": "agy-fast-mcp session-start" }]
        }
    });
    fs::write(dir.path().join("hooks.json"), hooks_json.to_string()).map_err(|e| e.to_string())?;

    apply_tool_loading_to_mcp_config(
        dir.path(),
        ToolLoadingMode::Lazy,
        ToolProfile::Full,
        Some("node"),
    )?;
    let updated_mcp: Value = serde_json::from_str(
        &fs::read_to_string(dir.path().join("mcp_config.json")).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(
        updated_mcp
            .pointer("/mcpServers/fast/command")
            .and_then(Value::as_str),
        Some(bin_path.to_string_lossy().as_ref())
    );
    assert!(!apply_node_command_to_hooks_config(dir.path(), "node")?);

    let lock_path = dir.path().join("update.lock");
    let guard = acquire_update_lock(&lock_path).ok_or("expected initial lock")?;
    assert!(acquire_update_lock(&lock_path).is_none());
    drop(guard);
    assert!(acquire_update_lock(&lock_path).is_some());
    Ok(())
}

#[test]
fn checksums_required_fails_closed_by_default_and_honors_explicit_opt_out() {
    let empty = EnvMap::new();
    assert!(is_checksums_required(&empty), "default must fail closed");

    for val in ["1", "true", "yes", "on", "invalid", ""] {
        let mut env = EnvMap::new();
        env.insert("AGY_FAST_REQUIRE_CHECKSUMS".to_string(), val.to_string());
        assert!(
            is_checksums_required(&env),
            "expected fail-closed for AGY_FAST_REQUIRE_CHECKSUMS={val:?}"
        );
    }
    for val in ["0", "false", "no", "off", " FALSE "] {
        let mut env = EnvMap::new();
        env.insert("AGY_FAST_REQUIRE_CHECKSUMS".to_string(), val.to_string());
        assert!(
            !is_checksums_required(&env),
            "expected opt-out for AGY_FAST_REQUIRE_CHECKSUMS={val:?}"
        );
    }
}

#[test]
fn s1_non_native_update_fails_closed_when_checksums_missing_or_error()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    // Create a minimal local bare/non-bare git repo with tag v0.9.9 so git clone succeeds offline.
    let origin = tmp.path().join("origin");
    fs::create_dir_all(origin.join("rules"))?;
    fs::create_dir_all(origin.join("assets"))?;
    fs::write(
        origin.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.9.9"}"#,
    )?;
    fs::write(
        origin.join("mcp_config.json"),
        r#"{"mcpServers":{"fast":{"command":"node","args":["mcp-server.mjs"]}}}"#,
    )?;
    fs::write(
        origin.join("hooks.json"),
        r#"{"agy-fast-snapshot":{"SessionStart":[{"type":"command","command":"node hook.mjs"}]}}"#,
    )?;
    fs::write(
        origin.join("rules/AGENTS.md"),
        "# rules
",
    )?;
    fs::write(origin.join("assets/logo.svg"), "<svg/>")?;
    fs::write(
        origin.join("LICENSE"),
        "MIT
",
    )?;
    fs::write(
        origin.join("README.md"),
        "# readme
",
    )?;
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
        &["add", "."][..],
        &["commit", "-m", "v0.9.9"][..],
        &["tag", "v0.9.9"][..],
    ] {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&origin)
            .output()?;
        assert!(out.status.success(), "git {args:?} failed");
    }

    // Seed a legacy non-native Copied install at v0.1.0.
    let plugin_dir = tmp.path().join("plugin");
    fs::create_dir_all(plugin_dir.join("rules"))?;
    fs::write(
        plugin_dir.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.1.0"}"#,
    )?;
    fs::write(
        plugin_dir.join("mcp_config.json"),
        r#"{"mcpServers":{"fast":{"command":"node","args":["mcp-server.mjs"]}}}"#,
    )?;
    fs::write(
        plugin_dir.join("hooks.json"),
        r#"{"agy-fast-snapshot":{"SessionStart":[{"type":"command","command":"node hook.mjs"}]}}"#,
    )?;

    let mut env = EnvMap::new();
    env.insert(
        "AGY_FAST_CACHE_DIR".to_string(),
        tmp.path().join("cache").to_string_lossy().into_owned(),
    );
    env.insert(
        "HOME".to_string(),
        tmp.path().to_string_lossy().into_owned(),
    );
    let client = MockHttpClient {
        responses: BTreeMap::new(),
    };

    // Without AGY_FAST_REQUIRE_CHECKSUMS=0, a non-GitHub / unchecksummed source must fail closed.
    let res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin_dir.clone(),
        check_only: false,
        force: true,
        background: false,
        channel: Some(UpdateChannel::Release),
        repo_url: Some(origin.to_string_lossy().into_owned()),
        timeout_ms: Some(15_000),
        env: Some(&env),
        http_client: Some(&client),
        checksums_text: None,
    });
    assert_eq!(
        res.status,
        UpdateRunStatus::Error,
        "expected fail-closed: {res:?}"
    );
    assert!(
        res.message.contains("SHA256SUMS.txt verification required")
            || res
                .error
                .as_deref()
                .is_some_and(|e| e.contains("SHA256SUMS.txt verification required")),
        "unexpected error message: {res:?}"
    );
    // Live install must stay untouched at v0.1.0.
    assert!(fs::read_to_string(plugin_dir.join("plugin.json"))?.contains("\"0.1.0\""));
    Ok(())
}

//! Offline integration tests for parity gap closures G1–G4:
//! - G1: Native pure-Rust self-update (SHA-256 verification, live smoke check, atomic swap, rollback)
//! - G2: Windows `.cmd` bin shims rendering, escaping, and round-trip safety
//! - G3: `doctor` read-only local Antigravity storage health (`conversations/` + `brain/`)
//! - G4: `doctor` host context hygiene (`24,000 B` workspace/global rules + disabled-plugin MCP schema residue)

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use agy_fast::phase2::installer::{bundle, hygiene, shims};
use agy_fast::phase2::native_update::{
    candidate_release_archive_names, parse_archive_checksums, select_archive_and_digest,
    validate_tar_verbose_listing_budget,
};
use agy_fast::phase2::updater::{
    EnvMap, HttpBytesResponse, HttpClient, HttpResponse, InstallKind, UpdateChannel,
    UpdateRunOptions, UpdateRunResult, UpdateRunStatus, UpdateState, UpdateStatePatch,
    consume_snapshot_update_notice, read_update_state, run_plugin_update, skip_update_version,
    write_update_state,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

struct MockReleaseHttpClient {
    text_routes: BTreeMap<String, HttpResponse>,
    byte_routes: BTreeMap<String, HttpBytesResponse>,
}

impl HttpClient for MockReleaseHttpClient {
    fn get(
        &self,
        url: &str,
        _headers: &[(&str, &str)],
        _timeout_ms: u64,
    ) -> Result<HttpResponse, String> {
        Ok(self.text_routes.get(url).cloned().unwrap_or(HttpResponse {
            status: 404,
            body: String::from("not found"),
        }))
    }

    fn get_bytes(
        &self,
        url: &str,
        _headers: &[(&str, &str)],
        _timeout_ms: u64,
        _max_bytes: usize,
    ) -> Result<HttpBytesResponse, String> {
        Ok(self
            .byte_routes
            .get(url)
            .cloned()
            .unwrap_or(HttpBytesResponse {
                status: 404,
                body: Vec::new(),
            }))
    }
}

/// The user skips a release while the updater still downloads an earlier one.
struct SkipDuringDownload<'a> {
    inner: MockReleaseHttpClient,
    env: &'a EnvMap,
    plugin_dir: &'a Path,
    version: &'a str,
}

impl HttpClient for SkipDuringDownload<'_> {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout_ms: u64,
    ) -> Result<HttpResponse, String> {
        self.inner.get(url, headers, timeout_ms)
    }

    fn get_bytes(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout_ms: u64,
        max_bytes: usize,
    ) -> Result<HttpBytesResponse, String> {
        skip_update_version(self.version, self.env, Some(self.plugin_dir))?;
        self.inner.get_bytes(url, headers, timeout_ms, max_bytes)
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

const RELEASE_OVERVIEW: &str = "# Overview from the new release\n";
const RELEASE_RULES: &str = "---\ntrigger: always_on\n---\n# Updated Rules v0.9.9\n";
const RELEASE_LOGO: &str = "<svg><title>Release logo</title></svg>";
const RELEASE_ASSETS: &[(&str, &str)] = &[
    ("plugin-readme.md", RELEASE_OVERVIEW),
    ("AGENTS.md", RELEASE_RULES),
    ("logo.svg", RELEASE_LOGO),
];

fn build_test_release_archive(
    tmp: &Path,
    archive_name: &str,
    new_version: &str,
    assets: &[(&str, &str)],
) -> Vec<u8> {
    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let payload_dir = tmp.join("archive_payload").join("agy-fast-rs-pkg");
    let create_res = fs::create_dir_all(&payload_dir);
    assert!(create_res.is_ok(), "create payload dir failed");

    let current_exe = PathBuf::from(env!("CARGO_BIN_EXE_agy-fast-mcp"));
    let copy_bin = fs::copy(&current_exe, payload_dir.join(bin_name));
    assert!(copy_bin.is_ok(), "copy test binary failed");

    let plugin_json =
        format!(r#"{{"name":"agy-fast","version":"{new_version}","description":"test release"}}"#);
    assert!(fs::write(payload_dir.join("plugin.json"), plugin_json).is_ok());
    assert!(fs::write(payload_dir.join("README.md"), r#"<img src="banner.png">"#).is_ok());
    for (name, body) in assets {
        assert!(fs::write(payload_dir.join(name), body).is_ok());
    }

    let archive_path = tmp.join(archive_name);
    if Path::new(archive_name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
    {
        let src_ps = payload_dir.to_string_lossy().replace('\'', "''");
        let dst_ps = archive_path.to_string_lossy().replace('\'', "''");
        let cmd_str = format!(
            "$ProgressPreference = 'SilentlyContinue'; Compress-Archive -Path '{src_ps}' -DestinationPath '{dst_ps}' -CompressionLevel Fastest -Force"
        );
        let status = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &cmd_str])
            .status_busy_retry();
        assert!(
            status.is_ok_and(|s| s.success()),
            "Compress-Archive failed to build test zip"
        );
    } else {
        let parent = tmp.join("archive_payload");
        let status = Command::new("tar")
            .args([
                "-czf",
                &archive_path.to_string_lossy(),
                "-C",
                &parent.to_string_lossy(),
                "agy-fast-rs-pkg",
            ])
            .status_busy_retry();
        assert!(
            status.is_ok_and(|s| s.success()),
            "tar failed to build test tar.gz"
        );
    }

    fs::read(&archive_path).unwrap_or_default()
}

fn seed_native_plugin_install(plugin_dir: &Path, version: &str) {
    let mat = bundle::materialize_runtime_files(&bundle::PluginSource::Embedded, plugin_dir);
    assert!(mat.is_ok(), "materialize embedded bundle failed: {mat:?}");
    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let bin_path = plugin_dir.join("bin").join(bin_name);
    assert!(fs::copy(env!("CARGO_BIN_EXE_agy-fast-mcp"), &bin_path).is_ok());
    let plugin_json =
        format!(r#"{{"name":"agy-fast","version":"{version}","description":"seeded"}}"#);
    assert!(fs::write(plugin_dir.join("plugin.json"), plugin_json).is_ok());
    assert!(
        fs::write(
            plugin_dir.join("rules").join("AGENTS.local.md"),
            "---\ntrigger: always_on\n---\n# User Custom Local Rule\n"
        )
        .is_ok()
    );
    let native_ok = bundle::apply_native_install_paths(plugin_dir, plugin_dir, None);
    assert!(native_ok.is_ok(), "apply_native_install_paths failed");
}

fn isolated_updater_env(tmp: &Path) -> EnvMap {
    let mut env = EnvMap::new();
    for key in [
        "PATH",
        "Path",
        "SystemRoot",
        "WINDIR",
        "TEMP",
        "TMP",
        "COMSPEC",
    ] {
        if let Ok(val) = std::env::var(key) {
            env.insert(key.to_string(), val);
        }
    }
    let home = tmp.join("home");
    let cache = tmp.join("cache");
    let _ = fs::create_dir_all(&home);
    let _ = fs::create_dir_all(&cache);
    env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
    env.insert(
        "USERPROFILE".to_string(),
        home.to_string_lossy().into_owned(),
    );
    env.insert(
        "AGY_FAST_CACHE_DIR".to_string(),
        cache.to_string_lossy().into_owned(),
    );
    env.insert(
        "GEMINI_HOME".to_string(),
        home.join(".gemini").to_string_lossy().into_owned(),
    );
    // Force GitHub API lookup instead of shelling out to real git ls-remote.
    env.insert(
        "GIT_EXEC_PATH".to_string(),
        tmp.join("no-git").to_string_lossy().into_owned(),
    );
    env
}

const LATEST_URL: &str = "https://api.github.com/repos/PyModel/agy-fast-rs/releases/latest";
const LATEST_BODY: &str = r#"{"tag_name":"v0.9.9","html_url":"https://github.com/PyModel/agy-fast-rs/releases/tag/v0.9.9","published_at":"2026-12-18T00:00:00Z"}"#;

/// The updater must use the mock only, also for `git`.
fn offline_updater_env(tmp: &Path) -> EnvMap {
    let mut env = isolated_updater_env(tmp);
    for key in ["GIT_HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        env.insert(key.to_string(), "http://127.0.0.1:1".to_string());
    }
    env
}

fn mock_release(tmp: &Path, assets: &[(&str, &str)]) -> MockReleaseHttpClient {
    let candidates = candidate_release_archive_names();
    assert!(
        !candidates.is_empty(),
        "expected supported host archive candidate"
    );
    let archive_name = candidates[0];

    let archive_bytes = build_test_release_archive(tmp, archive_name, "0.9.9", assets);
    assert_ne!(archive_bytes.len(), 0);
    let digest = sha256_hex(&archive_bytes);
    let download = "https://github.com/PyModel/agy-fast-rs/releases/download/v0.9.9";
    let ok = |body: String| HttpResponse { status: 200, body };
    MockReleaseHttpClient {
        text_routes: BTreeMap::from([
            (LATEST_URL.to_string(), ok(LATEST_BODY.to_string())),
            (
                format!("{download}/sha256.sum"),
                ok(format!("{digest}  {archive_name}\n")),
            ),
        ]),
        byte_routes: BTreeMap::from([(
            format!("{download}/{archive_name}"),
            HttpBytesResponse {
                status: 200,
                body: archive_bytes,
            },
        )]),
    }
}

/// Updates v0.1.0 to v0.9.9 while the user skips `skip`.
fn update_while_the_user_skips(
    tmp: &Path,
    skip: &str,
    background: bool,
) -> (UpdateRunResult, UpdateState, PathBuf) {
    let plugin_dir = tmp.join("plugin");
    seed_native_plugin_install(&plugin_dir, "0.1.0");
    let inner = mock_release(tmp, RELEASE_ASSETS);
    let mut env = offline_updater_env(tmp);
    env.insert("AGY_FAST_AUTO_UPDATE".to_string(), "auto".to_string());
    let client = SkipDuringDownload {
        inner,
        env: &env,
        plugin_dir: &plugin_dir,
        version: skip,
    };
    let res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin_dir.clone(),
        check_only: false,
        force: !background,
        background,
        is_custom_target: false,
        is_project: false,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs.git".to_string()),
        timeout_ms: Some(15_000),
        env: Some(&env),
        http_client: Some(&client),
        checksums_text: None,
    });
    let state = read_update_state(&env, Some(&plugin_dir));
    (res, state, plugin_dir)
}

#[test]
fn g1_native_self_update_downloads_verifies_sha256_smokes_and_swaps_atomically()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let (res, state, plugin_dir) = update_while_the_user_skips(tmp.path(), "1.0.0", false);
    assert_eq!(
        res.status,
        UpdateRunStatus::Updated,
        "unexpected result: {res:?}"
    );
    assert_eq!(res.checksum_verified, Some(true));
    assert_eq!(res.current_version, "0.9.9");
    assert_eq!(
        fs::read_to_string(plugin_dir.join("README.md"))?,
        RELEASE_OVERVIEW
    );
    assert_eq!(
        fs::read_to_string(plugin_dir.join("assets/logo.svg"))?,
        RELEASE_LOGO
    );
    assert_eq!(
        fs::read_to_string(plugin_dir.join("rules/AGENTS.md"))?,
        RELEASE_RULES
    );

    let updated_manifest = fs::read_to_string(plugin_dir.join("plugin.json")).unwrap_or_default();
    assert!(
        updated_manifest.contains("\"0.9.9\""),
        "plugin.json not updated: {updated_manifest}"
    );

    // User's AGENTS.local.md must survive untouched.
    let local_rule =
        fs::read_to_string(plugin_dir.join("rules").join("AGENTS.local.md")).unwrap_or_default();
    assert!(local_rule.contains("User Custom Local Rule"));

    // Update state must record applied version.
    assert_eq!(state.last_applied_version.as_deref(), Some("0.9.9"));
    // The user skipped it during the update, and it is later than the applied release.
    assert_eq!(state.skipped_version.as_deref(), Some("1.0.0"));
    Ok(())
}

fn force_same_version_update(
    tmp: &Path,
    assets: &[(&str, &str)],
    profile: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let plugin_dir = tmp.join("plugin");
    seed_native_plugin_install(&plugin_dir, "0.9.9");
    for rel in ["README.md", "rules/AGENTS.md", "assets/logo.svg"] {
        fs::write(plugin_dir.join(rel), "stale asset")?;
    }
    let mut env = offline_updater_env(tmp);
    env.insert("AGY_FAST_RULES_PROFILE".into(), profile.into());
    let client = mock_release(tmp, assets);
    let res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin_dir.clone(),
        force: true,
        channel: Some(UpdateChannel::Release),
        env: Some(&env),
        http_client: Some(&client),
        ..UpdateRunOptions::default()
    });
    assert_eq!(res.status, UpdateRunStatus::Updated, "{res:?}");
    Ok(plugin_dir)
}

#[test]
fn forced_same_version_update_uses_embedded_assets_when_archive_has_only_root_readme()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let plugin = force_same_version_update(tmp.path(), &[], "default")?;
    assert_eq!(
        fs::read(plugin.join("README.md"))?,
        include_bytes!("../assets/plugin-readme.md")
    );
    assert_eq!(
        fs::read(plugin.join("rules/AGENTS.md"))?,
        include_bytes!("../rules/AGENTS.md")
    );
    assert_eq!(
        fs::read(plugin.join("assets/logo.svg"))?,
        include_bytes!("../assets/logo.svg")
    );
    Ok(())
}

#[test]
fn compact_update_keeps_release_rules_for_restoring_the_default_profile()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let plugin = force_same_version_update(tmp.path(), RELEASE_ASSETS, "compact")?;
    assert_eq!(
        fs::read_to_string(plugin.join("rules/AGENTS.md"))?,
        agy_fast::utils::rules_profile::render_compact_plugin_rules()
    );
    assert_eq!(
        fs::read_to_string(plugin.join("scripts/.rules-default.md"))?,
        RELEASE_RULES
    );
    agy_fast::phase2::installer::rules::apply_rules_profile_to_copied_plugin_dir(
        &plugin, "default", None,
    )?;
    assert_eq!(
        fs::read_to_string(plugin.join("rules/AGENTS.md"))?,
        RELEASE_RULES
    );
    Ok(())
}

#[test]
fn a_background_update_does_not_install_what_the_user_skips_during_the_download() {
    let tmp = TempDir::new();
    assert!(tmp.is_ok(), "tempdir");
    let Ok(tmp) = tmp else {
        return;
    };
    let (res, state, plugin_dir) = update_while_the_user_skips(tmp.path(), "0.9.9", true);
    assert_eq!(res.status, UpdateRunStatus::Available, "{res:?}");
    let manifest = fs::read_to_string(plugin_dir.join("plugin.json")).unwrap_or_default();
    assert!(manifest.contains("\"0.1.0\""), "installed: {manifest}");
    assert_eq!(state.skipped_version.as_deref(), Some("0.9.9"));
    assert_eq!(state.last_applied_version, None);
}

#[derive(Clone, Copy, PartialEq)]
enum UpdateKind {
    Background,
    Asked,
    CheckOnly,
}

/// Runs an update of v0.1.0 to v0.9.9, `hours` after the last update.
fn update_after(
    tmp: &Path,
    hours: i64,
    kind: UpdateKind,
    assets: &[(&str, &str)],
) -> Result<(UpdateRunResult, String), Box<dyn std::error::Error>> {
    let plugin_dir = tmp.join("plugin");
    let mut env = offline_updater_env(tmp);
    env.insert("AGY_FAST_AUTO_UPDATE".to_string(), "auto".to_string());
    if !plugin_dir.exists() {
        seed_native_plugin_install(&plugin_dir, "0.1.0");
    }
    let at = jiff::Timestamp::now().as_millisecond() - hours * 3_600_000;
    write_update_state(
        UpdateStatePatch {
            last_applied_at: Some(Some(jiff::Timestamp::from_millisecond(at)?.to_string())),
            ..UpdateStatePatch::default()
        },
        &env,
        Some(&plugin_dir),
    )?;
    let mut client = mock_release(tmp, assets);
    if assets.is_empty() {
        client.byte_routes.clear();
    }
    let res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin_dir.clone(),
        background: kind == UpdateKind::Background,
        check_only: kind == UpdateKind::CheckOnly,
        channel: Some(UpdateChannel::Release),
        env: Some(&env),
        http_client: Some(&client),
        ..UpdateRunOptions::default()
    });
    let manifest = fs::read_to_string(plugin_dir.join("plugin.json"))?;
    Ok((res, manifest))
}

/// Changed rules or tools make every open session send its whole context again.
#[test]
fn a_background_update_that_changes_the_prompt_waits_a_day_after_the_last_one()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let (res, manifest) = update_after(tmp.path(), 1, UpdateKind::Background, RELEASE_ASSETS)?;
    assert_eq!(res.status, UpdateRunStatus::Available, "{res:?}");
    assert!(res.message.contains("prompt cache"), "{}", res.message);
    assert!(manifest.contains("\"0.1.0\""), "installed: {manifest}");

    // The release cannot be downloaded here, so these checks must know that it has to wait.
    for kind in [UpdateKind::CheckOnly, UpdateKind::Background] {
        let (res, _) = update_after(tmp.path(), 2, kind, &[])?;
        assert_eq!(res.status, UpdateRunStatus::Available, "{res:?}");
        assert!(res.message.contains("prompt cache"), "{}", res.message);
    }

    let (res, manifest) = update_after(tmp.path(), 25, UpdateKind::Background, RELEASE_ASSETS)?;
    assert_eq!(res.status, UpdateRunStatus::Updated, "{res:?}");
    assert!(manifest.contains("\"0.9.9\""), "installed: {manifest}");
    Ok(())
}

#[test]
fn an_update_that_the_user_asks_for_does_not_wait() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let (res, _) = update_after(tmp.path(), 1, UpdateKind::Asked, RELEASE_ASSETS)?;
    assert_eq!(res.status, UpdateRunStatus::Updated, "{res:?}");
    Ok(())
}

#[test]
fn a_background_update_with_the_same_prompt_does_not_wait() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = TempDir::new()?;
    let same_prompt = &[("plugin-readme.md", RELEASE_OVERVIEW)];
    let (res, _) = update_after(tmp.path(), 1, UpdateKind::Background, same_prompt)?;
    assert_eq!(res.status, UpdateRunStatus::Updated, "{res:?}");
    Ok(())
}

#[test]
fn a_check_removes_only_a_skip_that_has_no_more_use() {
    // Installed version, skipped version, and whether the skip stays when v0.9.9 is the latest.
    for (installed, skipped, stays) in [
        ("0.9.9", "1.0.0", true),
        ("0.9.9", "0.9.9", false),
        ("0.1.0", "1.0.0", true),
        ("0.1.0", "0.9.9", true),
        ("0.1.0", "0.5.0", false),
    ] {
        let tmp = TempDir::new();
        assert!(tmp.is_ok(), "tempdir");
        let Ok(tmp) = tmp else {
            return;
        };
        let env = offline_updater_env(tmp.path());
        let plugin_dir = tmp.path().join("plugin");
        assert!(fs::create_dir_all(&plugin_dir).is_ok());
        let manifest = format!(r#"{{"name":"agy-fast","version":"{installed}"}}"#);
        assert!(fs::write(plugin_dir.join("plugin.json"), manifest).is_ok());
        assert!(skip_update_version(skipped, &env, Some(&plugin_dir)).is_ok());
        let latest = HttpResponse {
            status: 200,
            body: LATEST_BODY.to_string(),
        };
        let client = MockReleaseHttpClient {
            text_routes: BTreeMap::from([(LATEST_URL.to_string(), latest)]),
            byte_routes: BTreeMap::new(),
        };
        let res = run_plugin_update(&UpdateRunOptions {
            plugin_dir: plugin_dir.clone(),
            check_only: true,
            env: Some(&env),
            http_client: Some(&client),
            ..UpdateRunOptions::default()
        });
        assert_ne!(res.status, UpdateRunStatus::Error, "{res:?}");
        let left = read_update_state(&env, Some(&plugin_dir)).skipped_version;
        let expect = stays.then_some(skipped);
        assert_eq!(left.as_deref(), expect, "{installed} skips {skipped}");
    }
}

#[test]
fn g1_native_self_update_rejects_tampered_checksum_without_mutating_install() {
    let tmp = TempDir::new();
    assert!(tmp.is_ok(), "tempdir");
    let Ok(tmp) = tmp else {
        return;
    };
    let candidates = candidate_release_archive_names();
    let archive_name = candidates[0];

    let plugin_dir = tmp.path().join("plugin");
    seed_native_plugin_install(&plugin_dir, "0.1.0");

    let archive_bytes =
        build_test_release_archive(tmp.path(), archive_name, "0.9.9", RELEASE_ASSETS);
    let bad_digest = "0".repeat(64);
    let sums_text = format!("{bad_digest}  {archive_name}\n");

    let mut text_routes = BTreeMap::new();
    text_routes.insert(
        "https://api.github.com/repos/PyModel/agy-fast-rs/releases/latest".to_string(),
        HttpResponse {
            status: 200,
            body: r#"{"tag_name":"v0.9.9"}"#.to_string(),
        },
    );
    text_routes.insert(
        "https://github.com/PyModel/agy-fast-rs/releases/download/v0.9.9/sha256.sum".to_string(),
        HttpResponse {
            status: 200,
            body: sums_text,
        },
    );
    let mut byte_routes = BTreeMap::new();
    byte_routes.insert(
        format!("https://github.com/PyModel/agy-fast-rs/releases/download/v0.9.9/{archive_name}"),
        HttpBytesResponse {
            status: 200,
            body: archive_bytes,
        },
    );
    let client = MockReleaseHttpClient {
        text_routes,
        byte_routes,
    };
    let mut env = isolated_updater_env(tmp.path());
    env.insert(
        "GIT_HTTP_PROXY".to_string(),
        "http://127.0.0.1:1".to_string(),
    );
    env.insert("HTTPS_PROXY".to_string(), "http://127.0.0.1:1".to_string());
    env.insert("ALL_PROXY".to_string(), "http://127.0.0.1:1".to_string());

    let res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin_dir.clone(),
        check_only: false,
        force: true,
        background: false,
        is_custom_target: false,
        is_project: false,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs.git".to_string()),
        timeout_ms: Some(15_000),
        env: Some(&env),
        http_client: Some(&client),
        checksums_text: None,
    });

    assert_eq!(res.status, UpdateRunStatus::Error);
    assert!(
        res.message.contains("SHA-256 mismatch")
            || res
                .error
                .as_deref()
                .is_some_and(|e| e.contains("SHA-256 mismatch")),
        "expected SHA-256 mismatch error, got: {res:?}"
    );
    // Live install must stay at 0.1.0 untouched.
    let manifest = fs::read_to_string(plugin_dir.join("plugin.json")).unwrap_or_default();
    assert!(manifest.contains("\"0.1.0\""));
}

#[test]
fn g1_checksum_parser_and_candidate_selection_guards() {
    let parsed = parse_archive_checksums(&format!(
        "# comment\n{}  ./agy-fast-rs-x86_64-unknown-linux-musl.tar.gz\n{} *agy-fast-rs-x86_64-unknown-linux-gnu.tar.gz\n",
        "a".repeat(64),
        "b".repeat(64)
    ));
    assert!(parsed.is_ok());
    if let Ok(map) = parsed {
        let sel = select_archive_and_digest(
            &map,
            &[
                "agy-fast-rs-x86_64-unknown-linux-musl.tar.gz",
                "agy-fast-rs-x86_64-unknown-linux-gnu.tar.gz",
            ],
        );
        assert_eq!(
            sel,
            Some((
                "agy-fast-rs-x86_64-unknown-linux-musl.tar.gz".to_string(),
                "a".repeat(64)
            ))
        );
    }

    assert!(parse_archive_checksums(&format!("{}  ../escape.tar.gz\n", "a".repeat(64))).is_err());
    assert!(parse_archive_checksums("not-hex  file.tar.gz\n").is_err());
}

#[test]
fn g2_windows_cmd_shim_rendering_escaping_and_rejection() {
    let ascii_target = Path::new(r"C:\Users\Alice's\100%App\agy-fast\bin\agy-fast-mcp.exe");
    let rendered_installer = shims::render_windows_cmd_shim(ascii_target, true);
    assert!(rendered_installer.is_ok());
    if let Ok(txt) = rendered_installer {
        assert!(txt.contains(shims::WINDOWS_SHIM_MARKER));
        assert!(txt.contains("set \"AGY_FAST_INVOKED_AS=agy-fast\""));
        assert!(txt.contains("100%%App"));
        let extracted = shims::extract_windows_shim_target(&txt);
        assert_eq!(extracted.as_deref(), Some(ascii_target));
    }

    let cjk_target = Path::new("C:\\Users\\测试用户\\agy-fast\\bin\\agy-fast-mcp.exe");
    let rendered_mcp = shims::render_windows_cmd_shim(cjk_target, false);
    assert!(rendered_mcp.is_ok());
    if let Ok(txt) = rendered_mcp {
        assert!(!txt.contains("AGY_FAST_INVOKED_AS"));
        let extracted = shims::extract_windows_shim_target(&txt);
        assert_eq!(extracted.as_deref(), Some(cjk_target));
    }

    // Foreign unmarked .cmd file must never be treated as managed.
    assert!(shims::extract_windows_shim_target("@echo off\r\necho hi\r\n").is_none());

    // Paths containing control characters or quotes must fail closed.
    assert!(shims::render_windows_cmd_shim(Path::new("C:\\bad\"path\\bin.exe"), false).is_err());
    assert!(shims::render_windows_cmd_shim(Path::new("C:\\bad\npath\\bin.exe"), false).is_err());
}

#[test]
fn g3_and_g4_doctor_local_storage_and_host_context_hygiene() {
    let tmp = TempDir::new();
    assert!(tmp.is_ok(), "tempdir");
    let Ok(tmp) = tmp else {
        return;
    };
    let home = tmp.path().join("home");
    let gemini = home.join(".gemini");
    let workspace = tmp.path().join("workspace");

    // Seed G3 local storage: conversations DB + brain session transcript.
    let conv_dir = gemini.join("antigravity").join("conversations");
    let log_dir = gemini
        .join("antigravity")
        .join("brain")
        .join("session-1")
        .join(".system_generated")
        .join("logs");
    assert!(fs::create_dir_all(&conv_dir).is_ok());
    assert!(fs::create_dir_all(&log_dir).is_ok());
    assert!(fs::write(conv_dir.join("conv1.pb"), vec![b'x'; 2048]).is_ok());
    assert!(fs::write(log_dir.join("transcript.jsonl"), vec![b'y'; 4096]).is_ok());

    let now_far_future_ms = 9_000_000_000_000u64;
    let stg = hygiene::inspect_local_antigravity_storage(&home, None, None, now_far_future_ms);
    assert_eq!(
        stg.get("conversationDbFiles").and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        stg.get("conversationDbBytes").and_then(Value::as_u64),
        Some(2048)
    );
    assert_eq!(stg.get("brainSessionDirs").and_then(Value::as_u64), Some(1));
    assert_eq!(
        stg.get("transcriptBytes").and_then(Value::as_u64),
        Some(4096)
    );
    assert_eq!(
        stg.get("totalTrackedBytes").and_then(Value::as_u64),
        Some(6144)
    );
    assert_eq!(stg.get("staleSessions60d").and_then(Value::as_u64), Some(1));
    assert_eq!(stg.get("partial").and_then(Value::as_bool), Some(false));

    // Seed G4 host context hygiene: >24,000 B workspace rule + disabled plugin MCP schema residue.
    assert!(fs::create_dir_all(&workspace).is_ok());
    assert!(fs::write(workspace.join("AGENTS.md"), "a".repeat(25_500)).is_ok());
    let cfg_dir = gemini.join("config");
    assert!(fs::create_dir_all(&cfg_dir).is_ok());
    assert!(
        fs::write(
            cfg_dir.join("config.json"),
            r#"{"plugins":{"legacy-plug":{"enabled":false},"active-plug":{"enabled":true}}}"#
        )
        .is_ok()
    );
    let stale_mcp_dir = gemini
        .join("antigravity")
        .join("mcp")
        .join("legacy-plug_srv");
    let active_mcp_dir = gemini
        .join("antigravity")
        .join("mcp")
        .join("active-plug_srv");
    assert!(fs::create_dir_all(&stale_mcp_dir).is_ok());
    assert!(fs::create_dir_all(&active_mcp_dir).is_ok());
    assert!(fs::write(stale_mcp_dir.join("schema.json"), vec![b'z'; 1500]).is_ok());
    assert!(fs::write(active_mcp_dir.join("schema.json"), vec![b'w'; 500]).is_ok());

    let hyg = hygiene::inspect_host_context_hygiene(Some(&workspace), &home, None);
    let oversized = hyg
        .get("oversizedRules")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert_eq!(oversized.len(), 1);
    assert_eq!(
        oversized[0].get("label").and_then(Value::as_str),
        Some("AGENTS.md")
    );
    assert_eq!(
        oversized[0].get("truncatedBytes").and_then(Value::as_u64),
        Some(1500)
    );

    let stale_mcp = hyg
        .get("staleDisabledMcp")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert_eq!(stale_mcp.len(), 1);
    assert_eq!(
        stale_mcp[0].get("serverDir").and_then(Value::as_str),
        Some("legacy-plug_srv")
    );
    assert_eq!(
        stale_mcp[0].get("bytes").and_then(Value::as_u64),
        Some(1500)
    );
}

#[test]
fn review_regressions_tar_budget_hygiene_partial_and_native_git_notice() {
    // 1. GNU & BSD tar verbose listing budget checks.
    let gnu_ok = "-rwxr-xr-x runner/runner 7400000 2026-12-18 22:25 agy-fast-rs/agy-fast-mcp\n\
                  drwxr-xr-x runner/runner       0 2026-12-18 22:25 agy-fast-rs/\n";
    let parsed_gnu = validate_tar_verbose_listing_budget(gnu_ok);
    assert_eq!(parsed_gnu, Ok((2, 7_400_000)));

    let bsd_ok = "-rwxr-xr-x  0 panda  wheel   7400000 Dec 18 18:15 agy-fast-rs/agy-fast-mcp\n";
    let parsed_bsd = validate_tar_verbose_listing_budget(bsd_ok);
    assert_eq!(parsed_bsd, Ok((1, 7_400_000)));

    // Reject oversized (>256 MiB), too many entries (>256), symlink, and path traversal.
    let oversized = "-rw-r--r-- runner/runner 300000000 2026-12-18 22:25 big.bin\n";
    assert!(validate_tar_verbose_listing_budget(oversized).is_err());

    let symlink_line = "lrwxr-xr-x runner/runner 0 2026-12-18 22:25 bad -> /etc/passwd\n";
    assert!(validate_tar_verbose_listing_budget(symlink_line).is_err());

    let traversal = "-rw-r--r-- runner/runner 10 2026-12-18 22:25 ../escape.txt\n";
    assert!(validate_tar_verbose_listing_budget(traversal).is_err());

    let mut many = String::new();
    for i in 0..260 {
        let _ = std::fmt::Write::write_fmt(
            &mut many,
            format_args!("-rw-r--r-- runner/runner 1 2026-12-18 22:25 f{i}.txt\n"),
        );
    }
    assert!(validate_tar_verbose_listing_budget(&many).is_err());

    // 2. Host hygiene reports partial=true when rule count cap (>16) truncates candidates.
    let tmp = TempDir::new();
    assert!(tmp.is_ok());
    let Ok(tmp) = tmp else { return };
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("ws");
    let rules_dir = workspace.join(".agent").join("rules");
    assert!(fs::create_dir_all(&home).is_ok());
    assert!(fs::create_dir_all(&rules_dir).is_ok());
    for i in 1..=18 {
        assert!(fs::write(rules_dir.join(format!("{i:02}.md")), "# rule\n").is_ok());
    }
    let hyg = hygiene::inspect_host_context_hygiene(Some(&workspace), &home, None);
    assert_eq!(hyg.get("partial").and_then(Value::as_bool), Some(true));

    // 3. GitDirty/DevSource installs get accurate manual guidance (never `install --force`);
    //    clean GitClone and native Copied installs get `--prompt`.
    let mut env = EnvMap::new();
    env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
    env.insert(
        "USERPROFILE".to_string(),
        home.to_string_lossy().into_owned(),
    );
    let plugin = home
        .join(".gemini")
        .join("config")
        .join("plugins")
        .join("agy-fast");
    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    assert!(fs::create_dir_all(plugin.join("bin")).is_ok());
    assert!(fs::write(plugin.join("bin").join(bin_name), b"bin").is_ok());
    for manual_kind in [InstallKind::GitDirty, InstallKind::DevSource] {
        assert!(
            write_update_state(
                UpdateStatePatch {
                    available_version: Some(Some("9.9.9".to_string())),
                    available_install_kind: Some(Some(manual_kind)),
                    notified_available_version: Some(None),
                    ..UpdateStatePatch::default()
                },
                &env,
                Some(&plugin),
            )
            .is_ok()
        );
        let manual_notice =
            consume_snapshot_update_notice(&plugin, "0.2.0", &env).unwrap_or_default();
        assert!(
            manual_notice.contains("GitHub Releases")
                && manual_notice.contains("agy plugin uninstall agy-fast")
                && !manual_notice.contains("agy-fast update --prompt")
                && !manual_notice.contains("agy-fast-mcp install --force"),
            "expected safe manual notice for {manual_kind:?}, got: {manual_notice}"
        );
    }

    for managed_kind in [InstallKind::GitClone, InstallKind::Copied] {
        assert!(
            write_update_state(
                UpdateStatePatch {
                    available_version: Some(Some("9.9.9".to_string())),
                    available_install_kind: Some(Some(managed_kind)),
                    notified_available_version: Some(None),
                    ..UpdateStatePatch::default()
                },
                &env,
                Some(&plugin),
            )
            .is_ok()
        );
        let managed_notice =
            consume_snapshot_update_notice(&plugin, "0.2.0", &env).unwrap_or_default();
        assert!(
            managed_notice.contains("agy-fast update --prompt"),
            "expected self-update notice for {managed_kind:?}, got: {managed_notice}"
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_cmd_shim_executes_and_reports_missing_target() {
    let tmp = TempDir::new();
    assert!(tmp.is_ok());
    let Ok(tmp) = tmp else { return };

    let current_exe = PathBuf::from(env!("CARGO_BIN_EXE_agy-fast-mcp"));
    let ok_shim = tmp.path().join("agy-fast-mcp.cmd");
    let rendered = shims::render_windows_cmd_shim(&current_exe, false);
    assert!(rendered.is_ok());
    let Ok(rendered) = rendered else { return };
    assert!(fs::write(&ok_shim, rendered).is_ok());

    let ver_out = Command::new("cmd.exe")
        .args(["/d", "/c", &ok_shim.to_string_lossy(), "--version"])
        .output_busy_retry();
    assert!(ver_out.is_ok());
    if let Ok(out) = ver_out {
        assert!(
            out.status.success(),
            "cmd --version failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains(env!("CARGO_PKG_VERSION")));
    }

    let missing_target = tmp.path().join("missing-agy-fast-mcp.exe");
    let bad_shim = tmp.path().join("missing.cmd");
    let bad_rendered = shims::render_windows_cmd_shim(&missing_target, false);
    assert!(bad_rendered.is_ok());
    let Ok(bad_rendered) = bad_rendered else {
        return;
    };
    assert!(fs::write(&bad_shim, bad_rendered).is_ok());
    let missing_out = Command::new("cmd.exe")
        .args(["/d", "/c", &bad_shim.to_string_lossy()])
        .output_busy_retry();
    assert!(missing_out.is_ok());
    if let Ok(out) = missing_out {
        assert!(!out.status.success());
    }
}

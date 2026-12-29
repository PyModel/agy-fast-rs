//! Offline regression tests for:
//! - Default `autoUpdate = "auto"` across updater, config, CLI help, and install summary
//! - Authoritative clean `GitClone` vs `GitDirty` vs `DevSource` detection
//! - Same-version and upgrade `GitClone` -> native `Copied` bundle conversion with `rules/*.local.md`
//!   preservation, oversized local rule refusal, TOCTOU dirty-during-download guard, and one-shot
//!   applied notices
//! - Global `install` replacing clean `GitClone` while refusing dirty clones, custom `--target`
//!   clones, and keeping `uninstall` refusing source copies

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agy_fast::phase2::installer::config::resolve_effective_config;
use agy_fast::phase2::native_update::candidate_release_archive_names;
use agy_fast::phase2::updater::{
    AutoUpdateMode, EnvMap, HttpBytesResponse, HttpClient, HttpResponse, InstallKind,
    UpdateChannel, UpdateRunOptions, UpdateRunStatus, UpdateStatePatch,
    consume_snapshot_update_notice, detect_install_kind, is_clean_plugin_git_clone,
    read_update_state, resolve_updater_settings, run_plugin_update, write_update_state,
};
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn run_git(cwd: &Path, args: &[&str]) -> TestResult {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(cwd);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        cmd.env_remove(key);
    }
    let out = cmd.output_busy_retry()?;
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        cwd.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn write_files(root: &Path, files: &[(&str, &str)]) -> TestResult {
    for (rel, body) in files {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(p, body)?;
    }
    Ok(())
}

fn init_commit_repo(dir: &Path, msg: &str) -> TestResult {
    run_git(dir, &["init", "-b", "main"])?;
    run_git(dir, &["config", "user.email", "test@example.com"])?;
    run_git(dir, &["config", "user.name", "Test"])?;
    run_git(dir, &["add", "."])?;
    run_git(dir, &["commit", "-m", msg])
}

/// Builds a bare local git repository containing the source files that `agy plugin install` clones.
fn create_source_bare_repo(
    root: &Path,
    version: &str,
    tag: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let src = root.join(format!("seed-src-{version}"));
    let cargo_toml = format!("[package]\nname = \"agy-fast-rs\"\nversion = \"{version}\"\n");
    let manifest = format!(r#"{{"name":"agy-fast","version":"{version}","description":"cloned"}}"#);
    write_files(
        &src,
        &[
            ("Cargo.toml", &cargo_toml),
            ("src/main.rs", "fn main() {}\n"),
            ("plugin.json", &manifest),
            (
                "mcp_config.json",
                r#"{"mcpServers":{"fast":{"command":"agy-fast-mcp","args":[]}}}"#,
            ),
            ("hooks.json", "{}\n"),
            ("rules/AGENTS.md", "# Cloned Rules\n"),
            ("skills/token-dashboard/SKILL.md", "# Skill\n"),
            ("assets/logo.svg", "<svg/>"),
            ("LICENSE", "MIT\n"),
            ("README.md", "# Repo README\n"),
            (".gitignore", "target/\nrules/*.local.md\n"),
        ],
    )?;
    init_commit_repo(&src, "initial")?;
    run_git(&src, &["tag", "-a", tag, "-m", tag])?;

    let bare = root.join(format!("origin-{version}.git"));
    run_git(
        root,
        &[
            "clone",
            "--bare",
            &src.to_string_lossy(),
            &bare.to_string_lossy(),
        ],
    )?;
    Ok(bare)
}

fn clone_into(root: &Path, bare: &Path, dst: &Path, extra_args: &[&str]) -> TestResult {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut args = vec!["clone"];
    args.extend_from_slice(extra_args);
    let bare_s = bare.to_string_lossy().into_owned();
    let dst_s = dst.to_string_lossy().into_owned();
    args.push(&bare_s);
    args.push(&dst_s);
    run_git(root, &args)?;
    // Configure local identity for tests that create commits or stashes in the clone.
    run_git(dst, &["config", "user.email", "test@example.com"])?;
    run_git(dst, &["config", "user.name", "Test"])?;
    Ok(())
}

fn offline_env(root: &Path) -> EnvMap {
    let mut env = EnvMap::new();
    for key in [
        "PATH",
        "Path",
        "SystemRoot",
        "WINDIR",
        "TEMP",
        "TMP",
        "COMSPEC",
        "PATHEXT",
    ] {
        if let Ok(val) = std::env::var(key) {
            env.insert(key.to_owned(), val);
        }
    }
    let home = root.join("home");
    let cache = root.join("cache");
    let _ = fs::create_dir_all(&home);
    let _ = fs::create_dir_all(&cache);
    let home_s = home.to_string_lossy().into_owned();
    env.insert("HOME".to_owned(), home_s.clone());
    env.insert("USERPROFILE".to_owned(), home_s);
    env.insert(
        "AGY_FAST_CACHE_DIR".to_owned(),
        cache.to_string_lossy().into_owned(),
    );
    env.insert(
        "GEMINI_HOME".to_owned(),
        home.join(".gemini").to_string_lossy().into_owned(),
    );
    for proxy in ["GIT_HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        env.insert(proxy.to_owned(), "http://127.0.0.1:1".to_owned());
    }
    env
}

fn cli_command(home: &Path, work: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if ["AGY_", "GEMINI_", "PLUGIN_", "ANTIGRAVITY_", "GIT_"]
            .iter()
            .any(|p| name.starts_with(p))
        {
            cmd.env_remove(&key);
        }
    }
    cmd.args(args)
        .current_dir(work)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("LOCALAPPDATA", home.join("AppData/Local"))
        .env("AGY_FAST_PLUGIN_SOURCE", "embedded");
    cmd
}

fn out_text(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn native_bin_name() -> &'static str {
    if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn build_release_archive(
    tmp: &Path,
    archive_name: &str,
    version: &str,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let payload_dir = tmp
        .join(format!("archive_payload_{version}"))
        .join("agy-fast-rs-pkg");
    let manifest =
        format!(r#"{{"name":"agy-fast","version":"{version}","description":"release"}}"#);
    let rules = format!("---\ntrigger: always_on\n---\n# Release Rules v{version}\n");
    write_files(
        &payload_dir,
        &[
            ("plugin.json", &manifest),
            ("plugin-readme.md", "# Release Overview\n"),
            ("AGENTS.md", &rules),
            ("logo.svg", "<svg><title>logo</title></svg>"),
            ("logo-light.svg", "<svg><title>light</title></svg>"),
            ("logo-dark.svg", "<svg><title>dark</title></svg>"),
            (
                "skills/token-dashboard/SKILL.md",
                "---\nname: token-dashboard\ndescription: Local token usage dashboard\n---\n# Token Dashboard Skill\n",
            ),
            ("LICENSE", "MIT Release License\n"),
        ],
    )?;
    fs::copy(BIN, payload_dir.join(native_bin_name()))?;

    let archive_path = tmp.join(format!("{version}-{archive_name}"));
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
            .status_busy_retry()?;
        assert!(status.success(), "Compress-Archive failed");
    } else {
        let parent = tmp.join(format!("archive_payload_{version}"));
        let status = Command::new("tar")
            .args([
                "-czf",
                &archive_path.to_string_lossy(),
                "-C",
                &parent.to_string_lossy(),
                "agy-fast-rs-pkg",
            ])
            .status_busy_retry()?;
        assert!(status.success(), "tar failed");
    }
    Ok(fs::read(&archive_path)?)
}

struct MockReleaseHttp {
    text_routes: BTreeMap<String, HttpResponse>,
    byte_routes: BTreeMap<String, HttpBytesResponse>,
}

impl HttpClient for MockReleaseHttp {
    fn get(
        &self,
        url: &str,
        _headers: &[(&str, &str)],
        _timeout_ms: u64,
    ) -> Result<HttpResponse, String> {
        Ok(self.text_routes.get(url).cloned().unwrap_or(HttpResponse {
            status: 404,
            body: "not found".into(),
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

fn mock_release_http(
    tmp: &Path,
    version: &str,
) -> Result<MockReleaseHttp, Box<dyn std::error::Error>> {
    let candidates = candidate_release_archive_names();
    assert!(!candidates.is_empty(), "host archive candidate required");
    let archive_name = candidates[0];
    let archive_bytes = build_release_archive(tmp, archive_name, version)?;
    let digest = sha256_hex(&archive_bytes);
    let tag = format!("v{version}");
    let latest_url = "https://api.github.com/repos/PyModel/agy-fast-rs/releases/latest";
    let download = format!("https://github.com/PyModel/agy-fast-rs/releases/download/{tag}");
    let ok = |body: String| HttpResponse { status: 200, body };
    Ok(MockReleaseHttp {
        text_routes: BTreeMap::from([
            (
                latest_url.to_owned(),
                ok(format!(
                    r#"{{"tag_name":"{tag}","html_url":"https://github.com/PyModel/agy-fast-rs/releases/tag/{tag}","published_at":"2026-12-29T00:00:00Z"}}"#
                )),
            ),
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
    })
}

struct DirtyDuringDownload {
    inner: MockReleaseHttp,
    dirty_target: PathBuf,
}

impl HttpClient for DirtyDuringDownload {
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
        fs::write(
            &self.dirty_target,
            "fn main() { /* user edit mid-download */ }\n",
        )
        .map_err(|e| e.to_string())?;
        self.inner.get_bytes(url, headers, timeout_ms, max_bytes)
    }
}

fn assert_no_leftovers(plugin: &Path) -> TestResult {
    let parent = plugin.parent().ok_or("no plugin parent")?;
    let leftovers: Vec<String> = fs::read_dir(parent)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('.'))
        .collect();
    assert!(leftovers.is_empty(), "unexpected leftovers: {leftovers:?}");
    Ok(())
}

fn run_release_update(
    plugin: &Path,
    env: &EnvMap,
    client: &dyn HttpClient,
    check_only: bool,
    background: bool,
    force: bool,
) -> agy_fast::phase2::updater::UpdateRunResult {
    run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin.to_path_buf(),
        check_only,
        force,
        background,
        channel: Some(UpdateChannel::Release),
        env: Some(env),
        http_client: Some(client),
        ..UpdateRunOptions::default()
    })
}

#[test]
fn default_auto_update_mode_is_auto_across_updater_config_help_and_install() -> TestResult {
    let tmp = TempDir::new()?;
    let env = offline_env(tmp.path());
    assert_eq!(resolve_updater_settings(&env).mode, AutoUpdateMode::Auto);

    let eff = resolve_effective_config(&Map::new()).effective;
    assert_eq!(eff.get("autoUpdate").and_then(Value::as_str), Some("auto"));

    let home = tmp.path().join("home");
    let work = tmp.path().join("work");
    fs::create_dir_all(&work)?;

    let help = cli_command(&home, &work, &["install", "--help"]).output_busy_retry()?;
    assert!(help.status.success(), "{}", out_text(&help));
    let help_txt = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_txt.contains("--auto-update auto|notify|off Background update mode (default auto)"),
        "help text should default to auto: {help_txt}"
    );

    // Default install prints auto-update summary.
    let inst =
        cli_command(&home, &work, &["install", "--no-enable", "--no-acp"]).output_busy_retry()?;
    assert!(inst.status.success(), "{}", out_text(&inst));
    let inst_out = String::from_utf8_lossy(&inst.stdout);
    assert!(
        inst_out.contains("Updates (auto)"),
        "expected default auto-update summary, got:\n{inst_out}"
    );

    // Explicit notify mode still overrides and prints manual/notify summary.
    let inst_notify = cli_command(
        &home,
        &work,
        &[
            "install",
            "--no-enable",
            "--no-acp",
            "--auto-update",
            "notify",
        ],
    )
    .output_busy_retry()?;
    assert!(inst_notify.status.success(), "{}", out_text(&inst_notify));
    let notify_out = String::from_utf8_lossy(&inst_notify.stdout);
    assert!(
        notify_out.contains("Updates (manual/notify)"),
        "expected notify summary when opted in, got:\n{notify_out}"
    );
    Ok(())
}

#[test]
fn detect_install_kind_distinguishes_clean_clones_dirty_clones_and_dev_source() -> TestResult {
    let tmp = TempDir::new()?;
    let env = offline_env(tmp.path());
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let kind = |p: &Path| detect_install_kind(p, &env);
    let pdir = |tag: &str| tmp.path().join(format!("{tag}/plugins/agy-fast"));

    // 1. Clean normal clone (+ optional untracked rules/*.local.md stays GitClone).
    let normal = pdir("c1");
    clone_into(tmp.path(), &bare, &normal, &[])?;
    assert_eq!(kind(&normal), InstallKind::GitClone);
    assert!(is_clean_plugin_git_clone(&normal));
    fs::write(normal.join("rules/AGENTS.local.md"), "# custom\n")?;
    fs::write(normal.join("rules/team.local.md"), "# team\n")?;
    assert_eq!(kind(&normal), InstallKind::GitClone);

    // Missing git on PATH fails closed to GitDirty.
    let mut no_git_env = env.clone();
    no_git_env.retain(|k, _| !k.eq_ignore_ascii_case("PATH"));
    no_git_env.insert(
        "PATH".to_owned(),
        tmp.path().join("empty-path").to_string_lossy().into_owned(),
    );
    assert_eq!(
        detect_install_kind(&normal, &no_git_env),
        InstallKind::GitDirty
    );

    // 2. Clean shallow branch clone (`--depth 1`).
    let shallow_main = pdir("c2");
    clone_into(tmp.path(), &bare, &shallow_main, &["--depth", "1"])?;
    assert_eq!(kind(&shallow_main), InstallKind::GitClone);

    // 3. Clean shallow tag-only clone (`--depth 1 --branch v0.14.0`) with no refs/remotes/.
    let shallow_tag = pdir("c3");
    clone_into(
        tmp.path(),
        &bare,
        &shallow_tag,
        &["--depth", "1", "--branch", "v0.14.0"],
    )?;
    assert_eq!(kind(&shallow_tag), InstallKind::GitClone);
    // Adding a local commit on detached HEAD in a shallow tag clone becomes GitDirty.
    fs::write(shallow_tag.join("README.md"), "local change\n")?;
    run_git(&shallow_tag, &["add", "README.md"])?;
    run_git(&shallow_tag, &["commit", "-m", "detached local"])?;
    assert_eq!(kind(&shallow_tag), InstallKind::GitDirty);

    // 4. Modified tracked file -> GitDirty.
    let mod_clone = pdir("c4");
    clone_into(tmp.path(), &bare, &mod_clone, &[])?;
    fs::write(
        mod_clone.join("src/main.rs"),
        "fn main() { println!(\"hi\"); }\n",
    )?;
    assert_eq!(kind(&mod_clone), InstallKind::GitDirty);

    // 5. Untracked non-local-rule file -> GitDirty (and nested/hidden .local.md -> GitDirty).
    for bad_rel in [
        "notes.txt",
        "rules/extra.md",
        "rules/.hidden.local.md",
        "rules/nested/sub.local.md",
    ] {
        let dir = pdir(&format!("untracked-{}", bad_rel.replace(['/', '.'], "_")));
        clone_into(tmp.path(), &bare, &dir, &[])?;
        write_files(&dir, &[(bad_rel, "untracked\n")])?;
        assert_eq!(kind(&dir), InstallKind::GitDirty, "{bad_rel}");
    }

    // 6. Staged rules/*.local.md -> GitDirty (only untracked is allowed).
    let staged_rule = pdir("c6");
    clone_into(tmp.path(), &bare, &staged_rule, &[])?;
    fs::write(staged_rule.join("rules/AGENTS.local.md"), "# staged\n")?;
    run_git(&staged_rule, &["add", "-f", "rules/AGENTS.local.md"])?;
    assert_eq!(kind(&staged_rule), InstallKind::GitDirty);

    // 7. Non-empty stash -> GitDirty.
    let stashed = pdir("c7");
    clone_into(tmp.path(), &bare, &stashed, &[])?;
    fs::write(stashed.join("README.md"), "stash me\n")?;
    run_git(&stashed, &["stash", "push", "-m", "wip"])?;
    assert_eq!(kind(&stashed), InstallKind::GitDirty);

    // 8. Local unpushed commit -> GitDirty.
    let unpushed = pdir("c8");
    clone_into(tmp.path(), &bare, &unpushed, &[])?;
    fs::write(unpushed.join("README.md"), "unpushed\n")?;
    run_git(&unpushed, &["add", "README.md"])?;
    run_git(&unpushed, &["commit", "-m", "local commit"])?;
    assert_eq!(kind(&unpushed), InstallKind::GitDirty);

    // 9. Local-only `git init` repo with no remote -> GitDirty.
    let local_init = pdir("c9");
    write_files(
        &local_init,
        &[("plugin.json", r#"{"name":"agy-fast","version":"0.14.0"}"#)],
    )?;
    init_commit_repo(&local_init, "local only")?;
    assert_eq!(kind(&local_init), InstallKind::GitDirty);

    // 10. Linked worktree (`.git` file) -> GitDirty, and parent repo with active worktree -> GitDirty.
    let (wt_parent, wt_child) = (pdir("c10-parent"), pdir("c10-child"));
    clone_into(tmp.path(), &bare, &wt_parent, &[])?;
    if let Some(p) = wt_child.parent() {
        fs::create_dir_all(p)?;
    }
    run_git(
        &wt_parent,
        &["worktree", "add", "--detach", &wt_child.to_string_lossy()],
    )?;
    assert_eq!(kind(&wt_child), InstallKind::GitDirty);
    assert_eq!(kind(&wt_parent), InstallKind::GitDirty);

    // 11. Symlinked `.git` -> GitDirty (Unix).
    #[cfg(unix)]
    {
        let sym_git = pdir("c11");
        clone_into(tmp.path(), &bare, &sym_git, &[])?;
        let external_git = tmp.path().join("c11-dot-git");
        fs::rename(sym_git.join(".git"), &external_git)?;
        std::os::unix::fs::symlink(&external_git, sym_git.join(".git"))?;
        assert_eq!(kind(&sym_git), InstallKind::GitDirty);
    }

    // 12. Clean clone whose plugin.json names another plugin -> GitDirty.
    let other_src = tmp.path().join("other-plugin-src");
    write_files(
        &other_src,
        &[(
            "plugin.json",
            r#"{"name":"other-plugin","version":"0.14.0"}"#,
        )],
    )?;
    init_commit_repo(&other_src, "other")?;
    let other_bare = tmp.path().join("other-plugin.git");
    run_git(
        tmp.path(),
        &[
            "clone",
            "--bare",
            &other_src.to_string_lossy(),
            &other_bare.to_string_lossy(),
        ],
    )?;
    let wrong_name = pdir("c12");
    clone_into(tmp.path(), &other_bare, &wrong_name, &[])?;
    assert_eq!(kind(&wrong_name), InstallKind::GitDirty);

    // 13. Non-git source copy (`Cargo.toml` + `src/` without `.git`) under `.../plugins/agy-fast`
    //     -> DevSource.
    let unzipped = pdir("c13");
    write_files(
        &unzipped,
        &[
            ("Cargo.toml", "[package]\n"),
            ("src/main.rs", "fn main() {}\n"),
        ],
    )?;
    assert_eq!(kind(&unzipped), InstallKind::DevSource);

    // 14. Clean clone outside `.../plugins/agy-fast` -> DevSource.
    let dev_checkout = tmp.path().join("projects/agy-fast-rs");
    clone_into(tmp.path(), &bare, &dev_checkout, &[])?;
    assert_eq!(kind(&dev_checkout), InstallKind::DevSource);
    Ok(())
}

#[test]
fn check_only_reports_available_conversion_and_never_downgrades_ahead_clone() -> TestResult {
    let tmp = TempDir::new()?;
    let env = offline_env(tmp.path());
    let bare_same = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let plugin = tmp.path().join("home/.gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare_same, &plugin, &[])?;
    let client = mock_release_http(tmp.path(), "0.14.0")?;

    let check = run_release_update(&plugin, &env, &client, true, false, false);
    assert_eq!(check.status, UpdateRunStatus::Available, "{check:?}");
    assert_eq!(check.install_kind, InstallKind::GitClone);
    assert!(check.message.contains("native bundle"), "{}", check.message);
    assert!(plugin.join(".git").is_dir(), "--check must not mutate");

    // Clone ahead of latest release must NEVER downgrade.
    let bare_ahead = create_source_bare_repo(tmp.path(), "0.99.0", "v0.99.0")?;
    let ahead_plugin = tmp.path().join("ahead/plugins/agy-fast");
    clone_into(tmp.path(), &bare_ahead, &ahead_plugin, &[])?;
    let ahead_res = run_release_update(&ahead_plugin, &env, &client, false, true, false);
    assert_eq!(ahead_res.status, UpdateRunStatus::UpToDate, "{ahead_res:?}");
    assert!(ahead_plugin.join(".git").is_dir());
    Ok(())
}

#[test]
fn background_auto_converts_same_version_git_clone_into_native_bundle_and_notifies_once()
-> TestResult {
    let tmp = TempDir::new()?;
    let env = offline_env(tmp.path());
    // Leave AGY_FAST_AUTO_UPDATE unset so default `auto` mode drives conversion.
    assert!(!env.contains_key("AGY_FAST_AUTO_UPDATE"));

    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let plugin = tmp.path().join("home/.gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &plugin, &[])?;
    let local_rule_body = "---\ntrigger: always_on\n---\n# Keep User Local Rule\n";
    fs::write(plugin.join("rules/AGENTS.local.md"), local_rule_body)?;
    let client = mock_release_http(tmp.path(), "0.14.0")?;

    let res = run_release_update(&plugin, &env, &client, false, true, false);
    assert_eq!(res.status, UpdateRunStatus::Updated, "{res:?}");
    assert_eq!(res.install_kind, InstallKind::Copied);
    assert_eq!(res.checksum_verified, Some(true));
    assert_eq!(detect_install_kind(&plugin, &env), InstallKind::Copied);

    for gone in [".git", "Cargo.toml", "src"] {
        assert!(!plugin.join(gone).exists(), "{gone} must be removed");
    }
    for present in [
        "LICENSE",
        "README.md",
        "plugin.json",
        "mcp_config.json",
        "hooks.json",
        "rules/AGENTS.md",
        "skills/token-dashboard/SKILL.md",
        "assets/logo.svg",
        "assets/logo-light.svg",
        "assets/logo-dark.svg",
    ] {
        assert!(plugin.join(present).is_file(), "{present} must exist");
    }
    assert!(plugin.join("bin").join(native_bin_name()).is_file());

    let mcp_json: Value =
        serde_json::from_str(&fs::read_to_string(plugin.join("mcp_config.json"))?)?;
    let mcp_cmd = mcp_json["mcpServers"]["fast"]["command"]
        .as_str()
        .ok_or("missing mcp command")?;
    assert!(
        mcp_cmd.ends_with(native_bin_name()) && mcp_cmd.contains("agy-fast"),
        "expected concrete native command, got: {mcp_cmd}"
    );
    let hooks_txt = fs::read_to_string(plugin.join("hooks.json"))?;
    assert!(hooks_txt.contains("session-start") && hooks_txt.contains("routing-hook"));
    assert_eq!(
        fs::read_to_string(plugin.join("rules/AGENTS.local.md"))?,
        local_rule_body
    );
    assert_no_leftovers(&plugin)?;

    // One-shot applied conversion notice must fire once, then stay silent.
    let state = read_update_state(&env, Some(&plugin));
    assert_eq!(state.last_applied_version.as_deref(), Some("0.14.0"));
    assert_eq!(state.last_applied_from.as_deref(), Some("git-clone"));
    let notice = consume_snapshot_update_notice(&plugin, "0.14.0", &env)
        .ok_or("expected one-shot conversion notice")?;
    assert!(
        notice.contains("Converted git clone to native bundle v0.14.0"),
        "{notice}"
    );
    assert!(consume_snapshot_update_notice(&plugin, "0.14.0", &env).is_none());

    // `agy-fast doctor` must pass on the converted bundle.
    let (home, work) = (tmp.path().join("home"), tmp.path().join("work"));
    fs::create_dir_all(&work)?;
    let doc = cli_command(&home, &work, &["doctor", "--json", "--no-acp"]).output_busy_retry()?;
    assert!(doc.status.success(), "doctor failed: {}", out_text(&doc));
    let report: Value = serde_json::from_slice(&doc.stdout)?;
    assert_eq!(report["ok"], Value::Bool(true), "{report}");
    Ok(())
}

#[test]
fn upgrade_converts_older_git_clone_and_emits_one_shot_notice() -> TestResult {
    let tmp = TempDir::new()?;
    let env = offline_env(tmp.path());
    let bare = create_source_bare_repo(tmp.path(), "0.13.0", "v0.13.0")?;
    let plugin = tmp.path().join("home/.gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &plugin, &[])?;
    fs::write(plugin.join("rules/team.local.md"), "# keep team rule\n")?;
    let client = mock_release_http(tmp.path(), "0.14.0")?;

    let res = run_release_update(&plugin, &env, &client, false, false, false);
    assert_eq!(res.status, UpdateRunStatus::Updated, "{res:?}");
    assert_eq!(res.current_version, "0.14.0");
    assert_eq!(res.install_kind, InstallKind::Copied);
    assert!(!plugin.join(".git").exists());
    assert_eq!(
        fs::read_to_string(plugin.join("rules/team.local.md"))?,
        "# keep team rule\n"
    );

    let notice = consume_snapshot_update_notice(&plugin, "0.14.0", &env)
        .ok_or("expected upgrade conversion notice")?;
    assert!(
        notice.contains("v0.13.0 -> v0.14.0") && notice.contains("git clone"),
        "{notice}"
    );
    assert!(consume_snapshot_update_notice(&plugin, "0.14.0", &env).is_none());
    Ok(())
}

#[test]
fn oversized_local_rule_refuses_git_clone_conversion_without_mutation() -> TestResult {
    let tmp = TempDir::new()?;
    let env = offline_env(tmp.path());
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let plugin = tmp.path().join("home/.gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &plugin, &[])?;
    let large = "x".repeat(300 * 1024);
    fs::write(plugin.join("rules/huge.local.md"), &large)?;
    let client = mock_release_http(tmp.path(), "0.14.0")?;

    let res = run_release_update(&plugin, &env, &client, false, false, false);
    assert_eq!(res.status, UpdateRunStatus::Error, "{res:?}");
    assert!(
        res.message.contains("rules/huge.local.md"),
        "{}",
        res.message
    );
    assert!(plugin.join(".git").is_dir());
    assert_eq!(
        fs::read_to_string(plugin.join("rules/huge.local.md"))?,
        large
    );
    Ok(())
}

#[test]
fn toctou_dirty_during_download_aborts_swap_fail_closed() -> TestResult {
    let tmp = TempDir::new()?;
    let env = offline_env(tmp.path());
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let plugin = tmp.path().join("home/.gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &plugin, &[])?;
    let client = DirtyDuringDownload {
        inner: mock_release_http(tmp.path(), "0.14.0")?,
        dirty_target: plugin.join("src/main.rs"),
    };

    let res = run_release_update(&plugin, &env, &client, false, false, false);
    assert_eq!(res.status, UpdateRunStatus::Error, "{res:?}");
    assert!(res.message.contains("no longer clean"), "{}", res.message);
    assert!(plugin.join(".git").is_dir());
    assert!(fs::read_to_string(plugin.join("src/main.rs"))?.contains("user edit mid-download"));
    assert_no_leftovers(&plugin)?;
    Ok(())
}

#[test]
fn dirty_clone_and_dev_source_never_mutate_and_never_recommend_install_force() -> TestResult {
    let tmp = TempDir::new()?;
    let env = offline_env(tmp.path());
    let bare = create_source_bare_repo(tmp.path(), "0.13.0", "v0.13.0")?;
    let client = mock_release_http(tmp.path(), "0.14.0")?;

    let dirty_plugin = tmp.path().join("home/.gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &dirty_plugin, &[])?;
    fs::write(
        dirty_plugin.join("src/main.rs"),
        "fn main() { /* dirty */ }\n",
    )?;

    let dev_plugin = tmp.path().join("dev/plugins/agy-fast");
    fs::create_dir_all(dev_plugin.join("src"))?;
    fs::write(dev_plugin.join("Cargo.toml"), "[package]\n")?;
    fs::write(dev_plugin.join("src/main.rs"), "fn main() {}\n")?;
    fs::write(
        dev_plugin.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.13.0"}"#,
    )?;

    let expected_script = if cfg!(windows) {
        "scripts/install.ps1"
    } else {
        "scripts/install.sh"
    };
    for (label, dir, expected_kind, expect_global_cmd) in [
        ("dirty", &dirty_plugin, InstallKind::GitDirty, true),
        ("dev", &dev_plugin, InstallKind::DevSource, false),
    ] {
        // Give each install its own isolated updater cache so notified_available_version is independent.
        let mut dir_env = env.clone();
        dir_env.insert(
            "AGY_FAST_CACHE_DIR".to_owned(),
            tmp.path()
                .join(format!("cache-{label}"))
                .to_string_lossy()
                .into_owned(),
        );
        let res = run_release_update(dir, &dir_env, &client, false, false, true);
        assert_eq!(res.status, UpdateRunStatus::Available, "{res:?}");
        assert_eq!(res.install_kind, expected_kind);
        assert_eq!(
            res.message.contains("agy plugin uninstall agy-fast"),
            expect_global_cmd,
            "{}",
            res.message
        );
        assert!(
            res.message.contains("Move ")
                && res.message.contains(expected_script)
                && !res.message.contains("agy-fast-mcp install --force"),
            "{}",
            res.message
        );
        assert!(dir.join("src/main.rs").is_file());

        let notice = consume_snapshot_update_notice(dir, "0.13.0", &dir_env)
            .ok_or("expected manual update notice")?;
        assert_eq!(
            notice.contains("agy plugin uninstall agy-fast"),
            expect_global_cmd,
            "{notice}"
        );
        assert!(
            notice.contains("Move ")
                && notice.contains(expected_script)
                && !notice.contains("agy-fast-mcp install --force"),
            "{notice}"
        );
    }

    write_update_state(
        UpdateStatePatch {
            available_version: Some(None),
            available_ref: Some(Some("main".into())),
            available_commit: Some(Some("1234567890abcdef1234567890abcdef12345678".into())),
            available_install_kind: Some(Some(InstallKind::GitDirty)),
            notified_available_commit: Some(None),
            ..UpdateStatePatch::default()
        },
        &env,
        Some(&dirty_plugin),
    )?;
    let commit_notice = consume_snapshot_update_notice(&dirty_plugin, "0.13.0", &env)
        .ok_or("expected commit notice")?;
    assert!(
        commit_notice.contains("agy plugin uninstall agy-fast")
            && !commit_notice.contains("agy-fast-mcp install --force"),
        "{commit_notice}"
    );
    Ok(())
}

#[test]
fn installer_replaces_clean_global_git_clone_but_refuses_dirty_custom_target_and_uninstall()
-> TestResult {
    let tmp = TempDir::new()?;
    let (home, work) = (tmp.path().join("home"), tmp.path().join("work"));
    fs::create_dir_all(&work)?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let global_plugin = home.join(".gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &global_plugin, &[])?;

    // 1. `uninstall` must STILL refuse a clean global GitClone.
    let uninst =
        cli_command(&home, &work, &["uninstall", "--no-enable", "--no-acp"]).output_busy_retry()?;
    assert!(!uninst.status.success(), "{}", out_text(&uninst));
    assert!(global_plugin.join(".git").is_dir());

    // 2. Custom `--target` must STILL refuse a clean GitClone (even pointing to the global path).
    let custom_refused = cli_command(
        &home,
        &work,
        &[
            "install",
            "--no-enable",
            "--no-acp",
            "--target",
            &global_plugin.to_string_lossy(),
        ],
    )
    .output_busy_retry()?;
    assert!(
        !custom_refused.status.success(),
        "{}",
        out_text(&custom_refused)
    );
    assert!(global_plugin.join(".git").is_dir());

    // 3. Global `install` MUST refuse a dirty GitClone and preserve user edits.
    fs::write(
        global_plugin.join("src/main.rs"),
        "fn main() { /* dirty */ }\n",
    )?;
    let dirty_refused = cli_command(
        &home,
        &work,
        &["install", "--force", "--no-enable", "--no-acp"],
    )
    .output_busy_retry()?;
    assert!(
        !dirty_refused.status.success(),
        "{}",
        out_text(&dirty_refused)
    );
    assert!(fs::read_to_string(global_plugin.join("src/main.rs"))?.contains("dirty"));

    // 4. Global `install` replaces a provably clean global GitClone, preserving rules/*.local.md.
    run_git(&global_plugin, &["checkout", "--", "src/main.rs"])?;
    let valid_local_rule = "---\ntrigger: always_on\n---\n# keep across global install\n";
    fs::write(
        global_plugin.join("rules/AGENTS.local.md"),
        valid_local_rule,
    )?;
    let replaced =
        cli_command(&home, &work, &["install", "--no-enable", "--no-acp"]).output_busy_retry()?;
    assert!(replaced.status.success(), "{}", out_text(&replaced));
    for gone in [".git", "Cargo.toml", "src"] {
        assert!(!global_plugin.join(gone).exists(), "{gone} must be removed");
    }
    assert!(global_plugin.join("bin").join(native_bin_name()).is_file());
    assert_eq!(
        fs::read_to_string(global_plugin.join("rules/AGENTS.local.md"))?,
        valid_local_rule
    );

    let doc = cli_command(&home, &work, &["doctor", "--json", "--no-acp"]).output_busy_retry()?;
    assert!(doc.status.success(), "{}", out_text(&doc));
    Ok(())
}

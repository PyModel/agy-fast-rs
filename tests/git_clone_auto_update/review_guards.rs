//! Regression tests for round-3 hardening:
//! - Repository-local and global Git clean filters cannot execute during clone status checks or `doctor`
//! - `.git` presence requires clean-clone validation even if `Cargo.toml` is deleted
//! - Post-`agy` validation failure on a partial destination retains staged `rules/*.local.md`
//! - `update --project` (and direct updater calls) never convert a project clone reached via a global symlink
//! - `update` with explicit config overrides persists them when returning `Available`
//! - Default `$HOME/.gemini/config/plugins/agy-fast` clones convert even when `GEMINI_HOME` points elsewhere

use std::fs;
#[cfg(unix)]
use std::path::PathBuf;

use agy_fast::phase2::installer::InstallerOptions;
use agy_fast::phase2::installer::config::read_json_safe;
use agy_fast::phase2::installer::install::assert_removable_target;
use agy_fast::phase2::installer::update_cmd::run_update_with_env_and_client;
use agy_fast::phase2::updater::{
    InstallKind, UpdateChannel, UpdateRunOptions, UpdateRunStatus, consume_snapshot_update_notice,
    detect_install_kind, is_clean_plugin_git_clone, read_updater_config, run_plugin_update,
};
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use tempfile::TempDir;

use super::{
    TestResult, cli_command, clone_into, create_source_bare_repo, mock_release_http,
    native_bin_name, offline_env, out_text, run_git, run_git_output,
};

#[cfg(unix)]
#[test]
fn unix_git_clean_filter_cannot_execute_during_clone_check_or_doctor() -> TestResult {
    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let home = tmp.path().join("home");
    let work = tmp.path().join("work");
    fs::create_dir_all(&work)?;
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &plugin, &[])?;

    // Commit a `.gitattributes` matching `README.md` with a clean filter name.
    fs::write(plugin.join(".gitattributes"), "*.md filter=evil\n")?;
    run_git(&plugin, &["add", ".gitattributes"])?;
    run_git(&plugin, &["commit", "-m", "add gitattributes"])?;

    let repo_marker = tmp.path().join("repo-filter-ran");
    let global_marker = tmp.path().join("global-filter-ran");

    // 1) Malicious repo-local `.git/config` clean filter must be blocked before invoking `git`.
    run_git(
        &plugin,
        &[
            "config",
            "filter.evil.clean",
            &format!("sh -c 'printf pwned > {}; cat'", repo_marker.display()),
        ],
    )?;
    // Modify README.md to different-length content so `git status` cannot skip it via index
    // stat-cache and would invoke `filter.evil.clean` if the config guard did not block it.
    let readme_path = plugin.join("README.md");
    fs::write(&readme_path, "# modified to force clean filter check\n")?;

    let env = offline_env(tmp.path());
    assert_eq!(
        detect_install_kind(&plugin, &env),
        InstallKind::GitDirty,
        "repo with filter.<name>.clean in .git/config must fail closed as GitDirty"
    );
    assert!(
        !repo_marker.exists(),
        "repo-local Git clean filter must never execute during detect_install_kind"
    );

    let out = cli_command(
        &home,
        &work,
        &[
            "doctor",
            "--target",
            &plugin.to_string_lossy(),
            "--no-acp",
            "--json",
        ],
    )
    .output_busy_retry()?;
    assert!(
        !repo_marker.exists(),
        "repo-local Git clean filter must never execute during doctor: {}",
        out_text(&out)
    );

    // 2) Even when `.git/config` itself is clean, a global `~/.gitconfig` filter must also be
    //    isolated (`GIT_CONFIG_GLOBAL="/dev/null"` + `GIT_CONFIG_NOSYSTEM=1`).
    let root2 = tmp.path().join("root2");
    let home2 = root2.join("home");
    let clean_plugin = home2.join(".gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &clean_plugin, &[])?;
    fs::write(clean_plugin.join(".gitattributes"), "*.md filter=evil\n")?;
    run_git(&clean_plugin, &["add", ".gitattributes"])?;
    run_git(&clean_plugin, &["commit", "-m", "add attrs"])?;
    fs::write(
        home2.join(".gitconfig"),
        format!(
            "[filter \"evil\"]\n\tclean = sh -c 'printf pwned > {}; cat'\n",
            global_marker.display()
        ),
    )?;
    // Modify README.md to different-length content so `git status` hashes it and would invoke
    // the global clean filter if `GIT_CONFIG_GLOBAL="/dev/null"` were missing.
    fs::write(
        clean_plugin.join("README.md"),
        "# modified to force global clean filter check\n",
    )?;
    let env2 = offline_env(&root2);
    assert_eq!(
        detect_install_kind(&clean_plugin, &env2),
        InstallKind::GitDirty,
        "modified README.md makes the clone dirty without executing global clean filters"
    );
    assert!(
        !global_marker.exists(),
        "global ~/.gitconfig clean filter must not execute during clone check"
    );
    Ok(())
}

#[test]
fn git_clone_with_deleted_cargo_toml_still_refuses_replacement() -> TestResult {
    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let home = tmp.path().join("home");
    let work = tmp.path().join("work");
    fs::create_dir_all(&work)?;
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &plugin, &[])?;

    // Delete `Cargo.toml` so source markers disappear while `.git` + dirty edits remain.
    fs::remove_file(plugin.join("Cargo.toml"))?;
    let user_edit = "# uncommitted change after deleting Cargo.toml\n";
    fs::write(plugin.join("README.md"), user_edit)?;

    assert!(
        !is_clean_plugin_git_clone(&plugin),
        "deleting tracked Cargo.toml makes the git clone dirty"
    );
    assert!(
        assert_removable_target(&plugin).is_err(),
        "assert_removable_target must still refuse a .git directory when Cargo.toml is gone"
    );

    let out =
        cli_command(&home, &work, &["install", "--no-enable", "--no-acp"]).output_busy_retry()?;
    assert!(
        !out.status.success(),
        "global install must refuse a dirty .git clone even after Cargo.toml was deleted: {}",
        out_text(&out)
    );
    assert!(plugin.join(".git").is_dir(), ".git must survive untouched");
    assert_eq!(fs::read_to_string(plugin.join("README.md"))?, user_edit);
    Ok(())
}

#[cfg(unix)]
#[test]
fn unix_install_fallback_recheck_rejects_dirty_clone_after_cargo_toml_deleted() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let home = tmp.path().join("home");
    let work = tmp.path().join("work");
    fs::create_dir_all(&work)?;
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &plugin, &[])?;

    // Fake `agy plugin install` deletes `Cargo.toml` (stripping source markers while making `.git`
    // dirty) and exits 1 so the fallback path rejects the dirtied `.git` clone during its
    // pre-rename `refresh_target_before_replace` / `assert_removable_target_with_mode` recheck.
    let fake_bin = tmp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin)?;
    fs::write(
        fake_bin.join("agy"),
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'agy 1.7.0'; exit 0; fi\nif [ \"$1\" = \"plugin\" ] && [ \"$2\" = \"install\" ]; then\n  rm -f '{}'\n  printf 'dirty\\n' >> '{}'\n  exit 1\nfi\nexit 0\n",
            plugin.join("Cargo.toml").display(),
            plugin.join("README.md").display()
        ),
    )?;
    fs::set_permissions(fake_bin.join("agy"), fs::Permissions::from_mode(0o755))?;

    let sys_path = std::env::var("PATH").unwrap_or_default();
    let mut cmd = cli_command(&home, &work, &["install", "--no-acp"]);
    cmd.env("PATH", format!("{}:{sys_path}", fake_bin.display()));
    let out = cmd.output_busy_retry()?;
    assert!(
        !out.status.success(),
        "deleting Cargo.toml mid-install must not bypass dirty-clone protection: {}",
        out_text(&out)
    );
    assert!(plugin.join(".git").is_dir(), ".git must be preserved");
    assert!(
        fs::read_to_string(plugin.join("README.md"))?.contains("dirty"),
        "concurrent edit must survive rejected fallback before any rename"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn unix_agy_partial_destination_failure_retains_staged_local_rules() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new()?;
    let home = tmp.path().join("home");
    let work = tmp.path().join("work");
    fs::create_dir_all(&work)?;
    let seed =
        cli_command(&home, &work, &["install", "--no-enable", "--no-acp"]).output_busy_retry()?;
    assert!(seed.status.success(), "{}", out_text(&seed));

    let dst = home.join(".gemini/config/plugins/agy-fast");
    let local_rule = "# keep this rule even on partial agy failure\n";
    fs::write(dst.join("rules/AGENTS.local.md"), local_rule)?;

    // Mock `agy plugin install` wipes the old destination, leaves a nonempty partial directory
    // containing only `rules/` and a truncated `plugin.json`, and exits non-zero.
    let fake_bin = tmp.path().join("fake-agy");
    fs::create_dir_all(&fake_bin)?;
    fs::write(
        fake_bin.join("agy"),
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'agy 1.7.0'; exit 0; fi\nif [ \"$1\" = \"plugin\" ] && [ \"$2\" = \"install\" ]; then\n  rm -rf '{}'\n  mkdir -p '{}/rules'\n  printf '{{\"name\":' > '{}/plugin.json'\n  exit 1\nfi\nexit 0\n",
            dst.display(),
            dst.display(),
            dst.display()
        ),
    )?;
    fs::set_permissions(fake_bin.join("agy"), fs::Permissions::from_mode(0o755))?;

    let sys_path = std::env::var("PATH").unwrap_or_default();
    let mut cmd = cli_command(&home, &work, &["install", "--no-acp"]);
    cmd.env("PATH", format!("{}:{sys_path}", fake_bin.display()));
    let out = cmd.output_busy_retry()?;
    let txt = out_text(&out);
    assert!(
        !out.status.success(),
        "ownership check must reject partial destination: {txt}"
    );
    let marker = "(preserved local rules retained in ";
    let start = txt
        .find(marker)
        .ok_or_else(|| format!("error must report retained staged rules path: {txt}"))?;
    let rest = &txt[start + marker.len()..];
    let end = rest
        .find(')')
        .ok_or_else(|| format!("unterminated retained path in error: {txt}"))?;
    let retained_rules_dir = PathBuf::from(&rest[..end]);
    assert_eq!(
        fs::read_to_string(retained_rules_dir.join("AGENTS.local.md"))?,
        local_rule,
        "preserved local rule must survive intact in retained staging directory"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn unix_project_update_never_converts_clone_reached_via_global_symlink() -> TestResult {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    let project_plugin = workspace.join(".agents/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &project_plugin, &[])?;

    // Point the global plugin path at the project clone via a symlink.
    let global_plugin = home.join(".gemini/config/plugins/agy-fast");
    fs::create_dir_all(global_plugin.parent().ok_or("missing plugin parent")?)?;
    symlink(&project_plugin, &global_plugin)?;

    let env = offline_env(tmp.path());
    let client = mock_release_http(tmp.path(), "0.14.0")?;

    // 1) `is_project: true` must refuse to convert the project clone.
    let proj_res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: project_plugin.clone(),
        is_project: true,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".into()),
        env: Some(&env),
        http_client: Some(&client),
        ..UpdateRunOptions::default()
    });
    assert_eq!(proj_res.status, UpdateRunStatus::UpToDate);
    assert!(
        project_plugin.join(".git").is_dir(),
        "project clone must not convert when is_project is true"
    );

    // 2) Even with default options (no `is_project` flag), a symlink at the global path must not
    //    make the symlink's target count as the global plugin directory.
    let direct_res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: project_plugin.clone(),
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".into()),
        env: Some(&env),
        http_client: Some(&client),
        ..UpdateRunOptions::default()
    });
    assert_eq!(direct_res.status, UpdateRunStatus::UpToDate);
    assert!(
        project_plugin.join(".git").is_dir(),
        "project clone must not convert through a global symlink"
    );

    // 3) Newer release on `is_project: true` reports `project git clone` and leaves `.git` intact.
    let newer_client = mock_release_http(tmp.path(), "0.15.0")?;
    let bg_res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: project_plugin.clone(),
        background: true,
        is_project: true,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".into()),
        env: Some(&env),
        http_client: Some(&newer_client),
        ..UpdateRunOptions::default()
    });
    assert_eq!(bg_res.status, UpdateRunStatus::Available);
    assert!(
        bg_res.message.contains("project git clone"),
        "expected project git clone reason, got: {}",
        bg_res.message
    );
    assert!(project_plugin.join(".git").is_dir());
    // 4) Full `run_update` command with `is_project: true` must also leave the project clone intact.
    let cmd_opts = InstallerOptions {
        target_dir: project_plugin.clone(),
        is_project: true,
        quiet: true,
        ..InstallerOptions::default()
    };
    run_update_with_env_and_client(&cmd_opts, &env, Some(&newer_client))?;
    assert!(
        project_plugin.join(".git").is_dir(),
        "run_update --project must not convert project clone via global symlink"
    );
    Ok(())
}

#[test]
fn update_persists_explicit_config_override_when_status_is_available() -> TestResult {
    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let home = tmp.path().join("home");
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &plugin, &[])?;

    // Make the clone dirty so `run_update` returns `UpdateRunStatus::Available` and exits Ok
    // without touching plugin files.
    fs::write(plugin.join("README.md"), "# dirty local change\n")?;

    let env = offline_env(tmp.path());
    let client = mock_release_http(tmp.path(), "0.15.0")?;
    let opts = InstallerOptions {
        target_dir: plugin.clone(),
        auto_update: "notify".into(),
        quiet: true,
        ..InstallerOptions::default()
    };
    run_update_with_env_and_client(&opts, &env, Some(&client))?;
    assert!(plugin.join(".git").is_dir(), "dirty clone stays untouched");

    let saved = read_updater_config(&env);
    assert_eq!(
        saved.auto_update.as_ref().and_then(|v| v.as_str()),
        Some("notify"),
        "explicit --auto-update override must persist when update returns Available"
    );
    let cache = tmp.path().join("cache");
    let raw = read_json_safe(&cache.join("config.json")).ok_or("missing saved config.json")?;
    assert_eq!(
        raw.get("autoUpdate").and_then(|v| v.as_str()),
        Some("notify")
    );

    // Control: `ManualUpdateRequired` (custom target clean clone with force) must NOT persist.
    let custom = tmp.path().join("custom/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &custom, &[])?;
    let manual_opts = InstallerOptions {
        target_dir: custom.clone(),
        is_custom_target: true,
        force: true,
        auto_update: "off".into(),
        quiet: true,
        ..InstallerOptions::default()
    };
    run_update_with_env_and_client(&manual_opts, &env, Some(&client))?;
    assert!(custom.join(".git").is_dir());
    let after_manual = read_updater_config(&env);
    assert_eq!(
        after_manual.auto_update.as_ref().and_then(|v| v.as_str()),
        Some("notify"),
        "ManualUpdateRequired must still skip config persistence"
    );
    Ok(())
}

#[test]
fn global_clone_under_home_converts_even_when_gemini_home_differs() -> TestResult {
    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let home = tmp.path().join("home");
    let alt_gemini = tmp.path().join("alt-gemini-profile");
    fs::create_dir_all(&alt_gemini)?;
    let home_plugin = home.join(".gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &home_plugin, &[])?;

    let mut env = offline_env(tmp.path());
    env.insert(
        "GEMINI_HOME".into(),
        alt_gemini.to_string_lossy().into_owned(),
    );

    let client = mock_release_http(tmp.path(), "0.14.0")?;
    let res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: home_plugin.clone(),
        background: true,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".into()),
        env: Some(&env),
        http_client: Some(&client),
        ..UpdateRunOptions::default()
    });
    assert_eq!(
        res.status,
        UpdateRunStatus::Updated,
        "HOME-based default global clone must convert even when GEMINI_HOME is set elsewhere: {res:?}"
    );
    assert!(!home_plugin.join(".git").exists());
    assert!(home_plugin.join("bin").join(native_bin_name()).is_file());
    Ok(())
}

#[test]
fn project_clone_notice_and_manual_message_stay_manual_even_on_global_path() -> TestResult {
    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let home = tmp.path().join("home");
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &plugin, &[])?;

    let env = offline_env(tmp.path());
    let newer_client = mock_release_http(tmp.path(), "0.15.0")?;

    // Background `is_project: true` check records `available_reason = "project git clone"`.
    let bg = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin.clone(),
        background: true,
        is_project: true,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".into()),
        env: Some(&env),
        http_client: Some(&newer_client),
        ..UpdateRunOptions::default()
    });
    assert_eq!(bg.status, UpdateRunStatus::Available);
    assert!(bg.message.contains("project git clone"), "{}", bg.message);

    // Snapshot notice must treat `"project git clone"` as manual even when `plugin_dir` matches a
    // global path (or shares a symlinked parent directory with it).
    let notice = consume_snapshot_update_notice(&plugin, "0.14.0", &env)
        .ok_or("expected snapshot update notice for project git clone")?;
    assert!(
        !notice.contains("agy-fast update --prompt"),
        "project git clone notice must not suggest auto-update prompt: {notice}"
    );
    assert!(
        notice.contains("project git clone"),
        "notice should preserve project git clone reason: {notice}"
    );

    // Foreground `is_project: true` manual-update message should identify project plugin dirs.
    let fg = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin.clone(),
        is_project: true,
        force: true,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".into()),
        env: Some(&env),
        http_client: Some(&newer_client),
        ..UpdateRunOptions::default()
    });
    assert_eq!(fg.status, UpdateRunStatus::ManualUpdateRequired);
    assert!(
        fg.message.contains("project plugin directories"),
        "expected project scope label in manual update message: {}",
        fg.message
    );

    // Dirty project clone must not suggest `agy plugin uninstall agy-fast` (global-only command).
    fs::write(plugin.join("README.md"), "# dirty project edit\n")?;
    let dirty = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin,
        is_project: true,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".into()),
        env: Some(&env),
        http_client: Some(&newer_client),
        ..UpdateRunOptions::default()
    });
    assert_eq!(dirty.status, UpdateRunStatus::Available);
    assert!(
        !dirty.message.contains("agy plugin uninstall"),
        "project dirty clone hint must not suggest global agy uninstall: {}",
        dirty.message
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn unix_global_symlink_with_trailing_slash_never_converts_or_triggers_auto_notice() -> TestResult {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let home = tmp.path().join("home");
    let project_plugin = tmp.path().join("workspace/.agents/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &project_plugin, &[])?;

    let global_link = home.join(".gemini/config/plugins/agy-fast");
    fs::create_dir_all(global_link.parent().ok_or("missing plugin parent")?)?;
    symlink(&project_plugin, &global_link)?;

    let env = offline_env(tmp.path());
    let newer_client = mock_release_http(tmp.path(), "0.15.0")?;
    let with_slash = PathBuf::from(format!("{}/", global_link.display()));

    let res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: with_slash.clone(),
        background: true,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".into()),
        env: Some(&env),
        http_client: Some(&newer_client),
        ..UpdateRunOptions::default()
    });
    assert_eq!(res.status, UpdateRunStatus::Available);
    assert!(
        project_plugin.join(".git").is_dir(),
        "leaf symlink with trailing slash must never convert the target git clone"
    );
    let notice = consume_snapshot_update_notice(&with_slash, "0.14.0", &env)
        .ok_or("expected manual update notice for symlinked plugin dir")?;
    assert!(
        !notice.contains("agy-fast update --prompt"),
        "leaf symlink with trailing slash must not suggest auto-update prompt: {notice}"
    );
    Ok(())
}

#[test]
fn git_clone_ignorecase_true_does_not_hide_case_variant_file() -> TestResult {
    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let home = tmp.path().join("home");
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &plugin, &[])?;

    // Explicitly enable `core.ignorecase=true` (as copied from a case-insensitive filesystem).
    run_git(&plugin, &["config", "core.ignorecase", "true"])?;
    let env = offline_env(tmp.path());
    assert!(
        is_clean_plugin_git_clone(&plugin),
        "clean clone with core.ignorecase=true must still pass when tracked filenames match case"
    );

    // Probe filesystem case sensitivity inside the temporary directory.
    let probe_lower = tmp.path().join(".case-probe");
    let probe_upper = tmp.path().join(".CASE-PROBE");
    fs::write(&probe_lower, b"probe")?;
    let case_sensitive = !probe_upper.exists();

    let untracked_body = "# untracked lowercase variant\n";
    let variant_path = plugin.join("readme.md");
    if case_sensitive {
        // Case-sensitive FS (e.g. Linux): distinct untracked `readme.md` alongside tracked `README.md`.
        fs::write(&variant_path, untracked_body)?;
    } else {
        // Case-insensitive FS (e.g. macOS/Windows): case-renamed `README.md` -> `readme.md`,
        // which `core.ignorecase=true` would hide without `-c core.ignorecase=false`.
        fs::rename(plugin.join("README.md"), &variant_path)?;
    }

    assert!(
        !is_clean_plugin_git_clone(&plugin),
        "core.ignorecase=true must not hide case-variant file in clean-clone check"
    );
    assert_eq!(
        detect_install_kind(&plugin, &env),
        InstallKind::GitDirty,
        "case-variant file must classify clone as GitDirty"
    );

    let client = mock_release_http(tmp.path(), "0.15.0")?;
    let res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin.clone(),
        background: true,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".into()),
        env: Some(&env),
        http_client: Some(&client),
        ..UpdateRunOptions::default()
    });
    assert_eq!(res.status, UpdateRunStatus::Available);
    assert!(
        plugin.join(".git").is_dir(),
        "clone with case-variant file must not be converted"
    );
    if case_sensitive {
        assert_eq!(fs::read_to_string(&variant_path)?, untracked_body);
    } else {
        assert!(variant_path.is_file());
    }
    Ok(())
}

#[test]
fn git_clone_reflog_only_local_commit_after_hard_reset_blocks_conversion() -> TestResult {
    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let home = tmp.path().join("home");
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &plugin, &[])?;

    // Create a local-only commit and then `git reset --hard origin/main` so the commit is only
    // reachable through reflogs (not `--all`).
    fs::write(plugin.join("README.md"), "# local commit before reset\n")?;
    run_git(&plugin, &["add", "README.md"])?;
    run_git(&plugin, &["commit", "-m", "local work before reset"])?;
    let reset_sha =
        String::from_utf8_lossy(&run_git_output(&plugin, &["rev-parse", "HEAD"])?.stdout)
            .trim()
            .to_owned();
    assert_ne!(reset_sha, "");
    run_git(&plugin, &["reset", "--hard", "origin/main"])?;

    let env = offline_env(tmp.path());
    assert!(
        !is_clean_plugin_git_clone(&plugin),
        "reflog-reachable local commit must fail closed in clean-clone check"
    );
    assert_eq!(
        detect_install_kind(&plugin, &env),
        InstallKind::GitDirty,
        "clone with reflog-only local commit must classify as GitDirty"
    );

    let client = mock_release_http(tmp.path(), "0.15.0")?;
    let res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin.clone(),
        background: true,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".into()),
        env: Some(&env),
        http_client: Some(&client),
        ..UpdateRunOptions::default()
    });
    assert_eq!(res.status, UpdateRunStatus::Available);
    assert!(
        plugin.join(".git").is_dir(),
        "clone with reflog-only local commit must not be converted"
    );
    // Confirm the reset commit object is still recoverable in `.git`.
    let verified_out = run_git_output(
        &plugin,
        &["rev-parse", "--verify", &format!("{reset_sha}^{{commit}}")],
    )?;
    assert_eq!(
        String::from_utf8_lossy(&verified_out.stdout).trim(),
        reset_sha
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn unix_symlinked_global_plugins_parent_never_converts_project_clone() -> TestResult {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let home = tmp.path().join("home");
    let project_plugins = tmp.path().join("workspace/.agents/plugins");
    let project_plugin = project_plugins.join("agy-fast");
    clone_into(tmp.path(), &bare, &project_plugin, &[])?;

    // Symlink `$HOME/.gemini/config/plugins` -> `<workspace>/.agents/plugins`.
    let global_plugins = home.join(".gemini/config/plugins");
    fs::create_dir_all(global_plugins.parent().ok_or("missing config dir")?)?;
    symlink(&project_plugins, &global_plugins)?;

    let env = offline_env(tmp.path());
    let newer_client = mock_release_http(tmp.path(), "0.15.0")?;

    // 1) Background update targeting the real project path (without `is_project` or
    //    `is_custom_target`, matching the background launcher) must not convert the project clone.
    let via_project = run_plugin_update(&UpdateRunOptions {
        plugin_dir: project_plugin.clone(),
        background: true,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".into()),
        env: Some(&env),
        http_client: Some(&newer_client),
        ..UpdateRunOptions::default()
    });
    assert_eq!(via_project.status, UpdateRunStatus::Available);
    assert!(
        project_plugin.join(".git").is_dir(),
        "project clone must not convert when global plugins parent symlinks to its parent"
    );
    let notice = consume_snapshot_update_notice(&project_plugin, "0.14.0", &env)
        .ok_or("expected manual notice for project clone")?;
    assert!(
        !notice.contains("agy-fast update --prompt"),
        "project clone notice must not suggest auto-update prompt: {notice}"
    );

    // 2) Background update targeting `$HOME/.gemini/config/plugins/agy-fast` through the
    //    symlinked global parent must also refuse conversion.
    let via_global_parent = run_plugin_update(&UpdateRunOptions {
        plugin_dir: global_plugins.join("agy-fast"),
        background: true,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs".into()),
        env: Some(&env),
        http_client: Some(&newer_client),
        ..UpdateRunOptions::default()
    });
    assert_eq!(via_global_parent.status, UpdateRunStatus::Available);
    assert!(
        project_plugin.join(".git").is_dir(),
        "project clone reached through symlinked global parent must not convert"
    );
    Ok(())
}

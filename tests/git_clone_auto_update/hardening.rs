//! Hardening regression tests for git-clone conversion safeguards, skip persistence,
//! custom-target exclusion, interrupted conversion recovery, and Unix fail-closed checks.

use std::fs;

use agy_fast::phase2::updater::{
    InstallKind, UpdateChannel, UpdateRunOptions, UpdateRunStatus, UpdateStatePatch,
    consume_snapshot_update_notice, read_update_state, run_plugin_update, write_update_state,
};
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use tempfile::TempDir;

use super::{
    TestResult, cli_command, clone_into, create_source_bare_repo, mock_release_http,
    native_bin_name, offline_env, out_text, run_git, run_release_update,
};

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

#[test]
fn same_version_conversion_skip_persists_across_background_checks() -> TestResult {
    let tmp = TempDir::new()?;
    let env = offline_env(tmp.path());
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let plugin = tmp.path().join("home/.gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &plugin, &[])?;
    let client = mock_release_http(tmp.path(), "0.14.0")?;

    // User skipped conversion to 0.14.0 while clone is at 0.14.0.
    write_update_state(
        UpdateStatePatch {
            skipped_version: Some(Some("0.14.0".to_owned())),
            ..UpdateStatePatch::default()
        },
        &env,
        Some(&plugin),
    )?;

    // First background check must honor the skip AND keep skippedVersion stored.
    let first = run_release_update(&plugin, &env, &client, false, true, false);
    assert_eq!(first.status, UpdateRunStatus::Available, "{first:?}");
    assert!(plugin.join(".git").is_dir(), "clone must not convert");
    assert_eq!(
        read_update_state(&env, Some(&plugin))
            .skipped_version
            .as_deref(),
        Some("0.14.0"),
        "same-version conversion skip must persist while clone remains unconverted"
    );

    // Second background check must STILL honor the skip instead of converting without consent.
    let second = run_release_update(&plugin, &env, &client, false, true, false);
    assert_eq!(second.status, UpdateRunStatus::Available, "{second:?}");
    assert!(plugin.join(".git").is_dir(), "clone must stay unconverted");
    assert_eq!(
        read_update_state(&env, Some(&plugin))
            .skipped_version
            .as_deref(),
        Some("0.14.0")
    );

    // Temporarily dirtying a tracked file (GitDirty -> UpToDate) must NOT clear the saved skip,
    // so restoring the file later still respects the user's skip choice.
    let main_rs = plugin.join("src/main.rs");
    let orig_main = fs::read_to_string(&main_rs)?;
    fs::write(&main_rs, "fn main() { /* temporary edit */ }\n")?;
    let dirty_check = run_release_update(&plugin, &env, &client, false, true, false);
    assert_eq!(dirty_check.install_kind, InstallKind::GitDirty);
    assert_eq!(dirty_check.status, UpdateRunStatus::UpToDate);
    assert_eq!(
        read_update_state(&env, Some(&plugin))
            .skipped_version
            .as_deref(),
        Some("0.14.0"),
        "temporary GitDirty check must not wipe same-version conversion skip"
    );

    fs::write(&main_rs, orig_main)?;
    let after_restore = run_release_update(&plugin, &env, &client, false, true, false);
    assert_eq!(after_restore.install_kind, InstallKind::GitClone);
    assert_eq!(after_restore.status, UpdateRunStatus::Available);
    assert!(
        plugin.join(".git").is_dir(),
        "restoring a previously dirty file must not auto-convert a skipped version"
    );
    Ok(())
}

#[test]
fn custom_target_update_refuses_to_convert_git_clone() -> TestResult {
    let tmp = TempDir::new()?;
    let env = offline_env(tmp.path());
    let bare = create_source_bare_repo(tmp.path(), "0.13.0", "v0.13.0")?;
    let plugin = tmp.path().join("custom/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &plugin, &[])?;
    let same_client = mock_release_http(tmp.path(), "0.13.0")?;
    let newer_client = mock_release_http(tmp.path(), "0.14.0")?;

    // Same-version custom target stays UpToDate without converting.
    let same = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin.clone(),
        check_only: false,
        force: false,
        background: false,
        is_custom_target: true,
        is_project: false,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs.git".to_owned()),
        timeout_ms: Some(15_000),
        env: Some(&env),
        http_client: Some(&same_client),
        checksums_text: None,
    });
    assert_eq!(same.status, UpdateRunStatus::UpToDate, "{same:?}");
    assert!(plugin.join(".git").is_dir());

    // Newer-version custom target refuses automatic clone conversion (ManualUpdateRequired).
    let newer = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin.clone(),
        check_only: false,
        force: true,
        background: false,
        is_custom_target: true,
        is_project: false,
        channel: Some(UpdateChannel::Release),
        repo_url: Some("https://github.com/PyModel/agy-fast-rs.git".to_owned()),
        timeout_ms: Some(15_000),
        env: Some(&env),
        http_client: Some(&newer_client),
        checksums_text: None,
    });
    assert_eq!(
        newer.status,
        UpdateRunStatus::ManualUpdateRequired,
        "{newer:?}"
    );
    assert!(
        newer.message.contains("custom --target"),
        "expected custom target explanation: {}",
        newer.message
    );
    assert!(plugin.join(".git").is_dir(), ".git must be preserved");
    assert!(plugin.join("src/main.rs").is_file());

    // Even when a caller omits `is_custom_target` (defaults to `false`, e.g. `updater --plugin-dir`),
    // a non-global plugin directory must still refuse automatic clone conversion.
    let default_same = run_release_update(&plugin, &env, &same_client, false, true, false);
    assert_eq!(
        default_same.status,
        UpdateRunStatus::UpToDate,
        "{default_same:?}"
    );
    assert!(plugin.join(".git").is_dir());

    let default_forced = run_release_update(&plugin, &env, &newer_client, false, false, true);
    assert_eq!(
        default_forced.status,
        UpdateRunStatus::ManualUpdateRequired,
        "{default_forced:?}"
    );
    assert!(
        default_forced.message.contains("non-global"),
        "expected non-global scope refusal: {}",
        default_forced.message
    );
    assert!(plugin.join(".git").is_dir());
    Ok(())
}

#[test]
fn submodule_gitlink_fails_closed_even_when_parent_status_looks_clean() -> TestResult {
    use agy_fast::phase2::updater::detect_install_kind;

    let tmp = TempDir::new()?;
    let env = offline_env(tmp.path());

    // Create a clean submodule bare repo with an ignored directory pattern.
    let sub_work = tmp.path().join("sub-work");
    fs::create_dir_all(&sub_work)?;
    run_git(&sub_work, &["init", "-b", "main"])?;
    run_git(&sub_work, &["config", "user.email", "test@example.com"])?;
    run_git(&sub_work, &["config", "user.name", "Test"])?;
    fs::write(sub_work.join(".gitignore"), "ignored/\n")?;
    fs::write(sub_work.join("lib.rs"), "pub fn v() {}\n")?;
    run_git(&sub_work, &["add", "."])?;
    run_git(&sub_work, &["commit", "-m", "sub init"])?;
    let sub_bare = tmp.path().join("sub.git");
    run_git(
        tmp.path(),
        &[
            "clone",
            "--bare",
            sub_work.to_string_lossy().as_ref(),
            sub_bare.to_string_lossy().as_ref(),
        ],
    )?;

    // Add the submodule as a tracked gitlink (`160000`) to a clean plugin clone.
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let seed = tmp.path().join("seed-sub");
    clone_into(tmp.path(), &bare, &seed, &[])?;
    run_git(
        &seed,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_bare.to_string_lossy().as_ref(),
            "vendor",
        ],
    )?;
    run_git(&seed, &["commit", "-m", "add vendor submodule"])?;
    run_git(&seed, &["push", "origin", "HEAD:main"])?;

    let plugin = tmp.path().join("sub/plugins/agy-fast");
    run_git(
        tmp.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "clone",
            "--recurse-submodules",
            bare.to_string_lossy().as_ref(),
            plugin.to_string_lossy().as_ref(),
        ],
    )?;
    fs::create_dir_all(plugin.join("vendor/ignored"))?;
    fs::write(
        plugin.join("vendor/ignored/user-work.txt"),
        "must not be deleted\n",
    )?;
    assert_eq!(
        detect_install_kind(&plugin, &env),
        InstallKind::GitDirty,
        "clones with tracked submodule gitlinks (160000) must fail closed"
    );
    Ok(())
}

#[test]
fn interrupted_git_clone_conversion_backup_is_recovered_by_global_install() -> TestResult {
    let tmp = TempDir::new()?;
    let (home, work) = (tmp.path().join("home"), tmp.path().join("work"));
    fs::create_dir_all(&work)?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let plugins_parent = home.join(".gemini/config/plugins");
    let global_plugin = plugins_parent.join("agy-fast");
    let backup = plugins_parent.join(".agy-fast.agy-backup-4242-0123456789abcdef");
    // Simulate a crash right after renaming the clean git clone to its backup, before swapping
    // the staged bundle into `global_plugin`.
    clone_into(tmp.path(), &bare, &backup, &[])?;
    let local_rule = "---\ntrigger: always_on\n---\n# recover me after crash\n";
    fs::write(backup.join("rules/AGENTS.local.md"), local_rule)?;
    assert!(!global_plugin.exists());

    let out =
        cli_command(&home, &work, &["install", "--no-enable", "--no-acp"]).output_busy_retry()?;
    let shown = out_text(&out);
    assert!(out.status.success(), "{shown}");
    assert!(
        shown.contains("Recovered the previous plugin"),
        "expected recovery message: {shown}"
    );
    assert!(
        shown.contains("AGENTS.local.md"),
        "expected recovered local rule to be reported: {shown}"
    );
    assert!(
        !backup.exists(),
        "recovered backup should be cleaned up once installed"
    );
    assert!(global_plugin.join("bin").join(native_bin_name()).is_file());
    assert!(!global_plugin.join(".git").exists());
    assert_eq!(
        fs::read_to_string(global_plugin.join("rules/AGENTS.local.md"))?,
        local_rule
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn unix_unreadable_dirs_and_truncated_git_output_fail_closed() -> TestResult {
    use agy_fast::phase2::updater::detect_install_kind;
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new()?;
    let env = offline_env(tmp.path());
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;

    // 1. Truncated git status output (> 512 KiB) must fail closed even when the 512 KiB prefix
    // consists solely of valid NUL-terminated local-rule records and stderr is empty.
    let trunc_clone = tmp.path().join("trunc/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &trunc_clone, &[])?;
    assert_eq!(
        detect_install_kind(&trunc_clone, &env),
        InstallKind::GitClone
    );
    let fake_bin = tmp.path().join("fake-git-bin");
    fs::create_dir_all(&fake_bin)?;
    let fake_git = fake_bin.join("git");
    // Each record is exactly 32 bytes (`?? rules/a123456789012.local.md\0`):
    // - 16,384 records = exact 524,288-byte cap (positive control -> GitClone).
    // - 16,385 records = 524,320 bytes (32 bytes past cap, clean 512 KiB prefix -> GitDirty only
    //   via `stdout_truncated`).
    let real_git_path = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .ok_or("real git not found on PATH")?;
    let script = format!(
        "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = \"status\" ]; then\n    awk -v n=\"${{FAKE_GIT_RECORDS:-0}}\" 'BEGIN {{ for (i = 0; i < n; i++) printf \"?? rules/a123456789012.local.md%c\", 0 }}'\n    exit $?\n  fi\ndone\nexec '{}' \"$@\"\n",
        real_git_path.display()
    );
    fs::write(&fake_git, script)?;
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755))?;
    let fake_path = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut exact_cap_env = env.clone();
    exact_cap_env.insert("PATH".to_owned(), fake_path.clone());
    exact_cap_env.insert("FAKE_GIT_RECORDS".to_owned(), "16384".to_owned());
    assert_eq!(
        detect_install_kind(&trunc_clone, &exact_cap_env),
        InstallKind::GitClone,
        "exact 512 KiB clean git status output through fake git wrapper must pass positive control"
    );
    let mut trunc_env = env.clone();
    trunc_env.insert("PATH".to_owned(), fake_path);
    trunc_env.insert("FAKE_GIT_RECORDS".to_owned(), "16385".to_owned());
    assert_eq!(
        detect_install_kind(&trunc_clone, &trunc_env),
        InstallKind::GitDirty,
        "truncated git status output must fail closed"
    );

    if rustix::process::geteuid().is_root() {
        return Ok(());
    }

    // 2. Unreadable 0o111 untracked directory causes git status stderr warning -> GitDirty.
    let priv_clone = tmp.path().join("priv/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &priv_clone, &[])?;
    let private_dir = priv_clone.join("private");
    fs::create_dir_all(&private_dir)?;
    fs::write(private_dir.join("secret.txt"), "do not delete\n")?;
    fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o111))?;
    let priv_kind = detect_install_kind(&priv_clone, &env);
    let _ = fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o700));
    assert_eq!(
        priv_kind,
        InstallKind::GitDirty,
        "unreadable 0111 directory must fail closed"
    );

    // 3. Unreadable 0o111 rules/ directory fails closed in BOTH install and updater swap.
    let home = tmp.path().join("home-0111");
    let work = tmp.path().join("work-0111");
    fs::create_dir_all(&work)?;
    let rules_clone = home.join(".gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &rules_clone, &[])?;
    let local_rule = rules_clone.join("rules/AGENTS.local.md");
    fs::write(&local_rule, "# keep me\n")?;
    fs::set_permissions(rules_clone.join("rules"), fs::Permissions::from_mode(0o111))?;
    let inst_out =
        cli_command(&home, &work, &["install", "--no-enable", "--no-acp"]).output_busy_retry()?;
    let client = mock_release_http(tmp.path(), "0.14.0")?;
    let upd_res = run_release_update(&rules_clone, &env, &client, false, false, false);
    let _ = fs::set_permissions(rules_clone.join("rules"), fs::Permissions::from_mode(0o700));
    assert!(
        !inst_out.status.success(),
        "install must fail closed when rules/ is 0111: {}",
        out_text(&inst_out)
    );
    assert_eq!(
        upd_res.install_kind,
        InstallKind::GitDirty,
        "unreadable rules/ dir must classify clone as GitDirty: {upd_res:?}"
    );
    assert_eq!(
        upd_res.status,
        UpdateRunStatus::UpToDate,
        "same-version GitDirty clone must not convert: {upd_res:?}"
    );
    assert!(rules_clone.join(".git").is_dir());
    assert_eq!(fs::read_to_string(&local_rule)?, "# keep me\n");

    // 3b. Unreadable 0o111 rules/ directory on an already-copied bundle ALSO fails closed
    // directly in snapshot_local_rules_strict (independent of git status).
    let home_copied = tmp.path().join("home-copied-0111");
    let work_copied = tmp.path().join("work-copied-0111");
    fs::create_dir_all(&work_copied)?;
    let seed_inst = cli_command(
        &home_copied,
        &work_copied,
        &["install", "--no-enable", "--no-acp"],
    )
    .output_busy_retry()?;
    assert!(seed_inst.status.success(), "{}", out_text(&seed_inst));
    let copied_plugin = home_copied.join(".gemini/config/plugins/agy-fast");
    let copied_rule = copied_plugin.join("rules/AGENTS.local.md");
    fs::write(&copied_rule, "# copied local rule\n")?;
    fs::set_permissions(
        copied_plugin.join("rules"),
        fs::Permissions::from_mode(0o111),
    )?;
    let copied_reinst = cli_command(
        &home_copied,
        &work_copied,
        &["install", "--no-enable", "--no-acp"],
    )
    .output_busy_retry()?;
    let _ = fs::set_permissions(
        copied_plugin.join("rules"),
        fs::Permissions::from_mode(0o700),
    );
    assert!(
        !copied_reinst.status.success(),
        "reinstall must fail closed when rules/ cannot be enumerated: {}",
        out_text(&copied_reinst)
    );
    assert!(
        out_text(&copied_reinst).contains("local rules could not be read"),
        "{}",
        out_text(&copied_reinst)
    );
    assert_eq!(fs::read_to_string(&copied_rule)?, "# copied local rule\n");
    Ok(())
}

#[cfg(unix)]
#[test]
fn unix_install_toctou_dirty_clone_aborts_swap() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;

    // Global install TOCTOU guard: fake `agy` dirties src/main.rs during prefer_agy and fails;
    // the pre-swap recheck must refuse replacement and preserve the new edit (also runs as root).
    let home_race = tmp.path().join("home-race");
    let work_race = tmp.path().join("work-race");
    fs::create_dir_all(&work_race)?;
    let race_clone = home_race.join(".gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &race_clone, &[])?;
    let agy_dir = tmp.path().join("fake-agy-bin");
    fs::create_dir_all(&agy_dir)?;
    let fake_agy = agy_dir.join("agy");
    let agy_script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'agy 1.7.0'; exit 0; fi\nif [ \"$1\" = \"plugin\" ] && [ \"$2\" = \"install\" ]; then\n  printf 'fn main() {{ /* saved mid-install */ }}\\n' > '{}'\n  exit 1\nfi\nexit 0\n",
        race_clone.join("src/main.rs").display()
    );
    fs::write(&fake_agy, agy_script)?;
    fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755))?;
    let joined_race_path = format!(
        "{}:{}",
        agy_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut race_cmd = cli_command(&home_race, &work_race, &["install", "--no-acp"]);
    race_cmd.env("PATH", joined_race_path);
    let race_out = race_cmd.output_busy_retry()?;
    assert!(
        !race_out.status.success(),
        "install must abort when clone becomes dirty before swap: {}",
        out_text(&race_out)
    );
    assert!(race_clone.join(".git").is_dir());
    assert!(
        fs::read_to_string(race_clone.join("src/main.rs"))?.contains("saved mid-install"),
        "newly saved edit must survive"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn unix_agy_fallback_preserves_local_rules() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let sys_path = std::env::var("PATH").unwrap_or_default();

    // Case A: Mock `agy plugin install` wipes the existing clean git clone dir and fails with
    // exit 1; fallback atomic swap must still preserve `rules/AGENTS.local.md`.
    let home_a = tmp.path().join("home-a");
    let work_a = tmp.path().join("work-a");
    fs::create_dir_all(&work_a)?;
    let dst_a = home_a.join(".gemini/config/plugins/agy-fast");
    clone_into(tmp.path(), &bare, &dst_a, &[])?;
    let rule_a = "# survive agy wipe-and-fail\n";
    fs::write(dst_a.join("rules/AGENTS.local.md"), rule_a)?;
    let marker_a = tmp.path().join("agy-a-invoked");
    let agy_dir_a = tmp.path().join("fake-agy-a");
    fs::create_dir_all(&agy_dir_a)?;
    fs::write(
        agy_dir_a.join("agy"),
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'agy 1.7.0'; exit 0; fi\nif [ \"$1\" = \"plugin\" ] && [ \"$2\" = \"install\" ]; then\n  printf 'invoked' > '{}'\n  rm -rf '{}'\n  exit 1\nfi\nexit 0\n",
            marker_a.display(),
            dst_a.display()
        ),
    )?;
    fs::set_permissions(agy_dir_a.join("agy"), fs::Permissions::from_mode(0o755))?;
    let mut cmd_a = cli_command(&home_a, &work_a, &["install", "--no-acp"]);
    cmd_a.env("PATH", format!("{}:{sys_path}", agy_dir_a.display()));
    let out_a = cmd_a.output_busy_retry()?;
    let txt_a = out_text(&out_a);
    assert!(
        out_a.status.success(),
        "fallback install after agy wipe must succeed: {txt_a}"
    );
    assert!(
        marker_a.is_file(),
        "mock agy plugin install must actually run in Case A: {txt_a}"
    );
    assert!(
        txt_a.contains("installed via filesystem fallback"),
        "expected filesystem fallback warning in Case A: {txt_a}"
    );
    assert!(dst_a.join("bin").join(native_bin_name()).is_file());
    assert!(!dst_a.join(".git").exists());
    assert_eq!(
        fs::read_to_string(dst_a.join("rules/AGENTS.local.md"))?,
        rule_a
    );

    // Case B: Mock `agy plugin install` copies the staged bundle over an existing copied install
    // while omitting `rules/AGENTS.local.md` and returns valid `plugin list --json`; ONLY the
    // missing local rule triggers `verify_agy_materialized` failure, and fallback must restore it.
    let home_b = tmp.path().join("home-b");
    let work_b = tmp.path().join("work-b");
    fs::create_dir_all(&work_b)?;
    let seed_b = cli_command(&home_b, &work_b, &["install", "--no-enable", "--no-acp"])
        .output_busy_retry()?;
    assert!(seed_b.status.success(), "{}", out_text(&seed_b));
    let dst_b = home_b.join(".gemini/config/plugins/agy-fast");
    let rule_b = "# survive agy omit-local-rule\n";
    fs::write(dst_b.join("rules/AGENTS.local.md"), rule_b)?;
    let marker_b = tmp.path().join("agy-b-invoked");
    let agy_dir_b = tmp.path().join("fake-agy-b");
    fs::create_dir_all(&agy_dir_b)?;
    fs::write(
        agy_dir_b.join("agy"),
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'agy 1.7.0'; exit 0; fi\nif [ \"$1\" = \"plugin\" ] && [ \"$2\" = \"list\" ]; then printf '[{{\"name\":\"agy-fast\",\"enabled\":true}}]\\n'; exit 0; fi\nif [ \"$1\" = \"plugin\" ] && [ \"$2\" = \"validate\" ]; then printf '{{\"findings\":[]}}\\n'; exit 0; fi\nif [ \"$1\" = \"plugin\" ] && [ \"$2\" = \"install\" ]; then\n  printf 'invoked' > '{}'\n  rm -rf '{}'\n  cp -R \"$3\" '{}'\n  rm -f '{}/rules/AGENTS.local.md'\n  exit 0\nfi\nexit 0\n",
            marker_b.display(),
            dst_b.display(),
            dst_b.display(),
            dst_b.display()
        ),
    )?;
    fs::set_permissions(agy_dir_b.join("agy"), fs::Permissions::from_mode(0o755))?;
    let mut cmd_b = cli_command(&home_b, &work_b, &["install", "--no-acp"]);
    cmd_b.env("PATH", format!("{}:{sys_path}", agy_dir_b.display()));
    let out_b = cmd_b.output_busy_retry()?;
    let txt_b = out_text(&out_b);
    assert!(
        out_b.status.success(),
        "fallback install after agy omitted local rule must succeed: {txt_b}"
    );
    assert!(
        marker_b.is_file(),
        "mock agy plugin install must actually run in Case B: {txt_b}"
    );
    assert!(
        txt_b.contains("post-install verification failed")
            && txt_b.contains("installed via filesystem fallback"),
        "expected post-install verification fallback warning in Case B: {txt_b}"
    );
    assert_eq!(
        fs::read_to_string(dst_b.join("rules/AGENTS.local.md"))?,
        rule_b
    );

    // Case C (positive control for Case B): Same mock `agy` retains `rules/AGENTS.local.md` and
    // returns valid `plugin list --json` -> succeeds via native `agy plugin install` WITHOUT
    // filesystem fallback, proving Case B fell back solely due to the omitted local rule.
    let home_c = tmp.path().join("home-c");
    let work_c = tmp.path().join("work-c");
    fs::create_dir_all(&work_c)?;
    let seed_c = cli_command(&home_c, &work_c, &["install", "--no-enable", "--no-acp"])
        .output_busy_retry()?;
    assert!(seed_c.status.success(), "{}", out_text(&seed_c));
    let dst_c = home_c.join(".gemini/config/plugins/agy-fast");
    let rule_c = "# native agy keeps local rule\n";
    fs::write(dst_c.join("rules/AGENTS.local.md"), rule_c)?;
    let marker_c = tmp.path().join("agy-c-invoked");
    let agy_dir_c = tmp.path().join("fake-agy-c");
    fs::create_dir_all(&agy_dir_c)?;
    fs::write(
        agy_dir_c.join("agy"),
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'agy 1.7.0'; exit 0; fi\nif [ \"$1\" = \"plugin\" ] && [ \"$2\" = \"list\" ]; then printf '[{{\"name\":\"agy-fast\",\"enabled\":true}}]\\n'; exit 0; fi\nif [ \"$1\" = \"plugin\" ] && [ \"$2\" = \"validate\" ]; then printf '{{\"findings\":[]}}\\n'; exit 0; fi\nif [ \"$1\" = \"plugin\" ] && [ \"$2\" = \"install\" ]; then\n  printf 'invoked' > '{}'\n  rm -rf '{}'\n  cp -R \"$3\" '{}'\n  exit 0\nfi\nexit 0\n",
            marker_c.display(),
            dst_c.display(),
            dst_c.display()
        ),
    )?;
    fs::set_permissions(agy_dir_c.join("agy"), fs::Permissions::from_mode(0o755))?;
    let mut cmd_c = cli_command(&home_c, &work_c, &["install", "--no-acp"]);
    cmd_c.env("PATH", format!("{}:{sys_path}", agy_dir_c.display()));
    let out_c = cmd_c.output_busy_retry()?;
    let txt_c = out_text(&out_c);
    assert!(
        out_c.status.success(),
        "native agy control install must succeed: {txt_c}"
    );
    assert!(
        marker_c.is_file(),
        "mock agy plugin install must run in Case C: {txt_c}"
    );
    assert!(
        !txt_c.contains("installed via filesystem fallback"),
        "Case C control must succeed via native agy without fallback: {txt_c}"
    );
    assert_eq!(
        fs::read_to_string(dst_c.join("rules/AGENTS.local.md"))?,
        rule_c
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn unix_install_replaces_symlink_to_dirty_source_checkout() -> TestResult {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new()?;
    let bare = create_source_bare_repo(tmp.path(), "0.14.0", "v0.14.0")?;
    let checkout = tmp.path().join("dev-checkout");
    clone_into(tmp.path(), &bare, &checkout, &[])?;
    let dirty_body = "fn main() { /* unsaved dev work */ }\n";
    fs::write(checkout.join("src/main.rs"), dirty_body)?;

    let home = tmp.path().join("home-link");
    let work = tmp.path().join("work-link");
    fs::create_dir_all(&work)?;
    let dst = home.join(".gemini/config/plugins/agy-fast");
    fs::create_dir_all(dst.parent().ok_or("missing plugin parent")?)?;
    symlink(&checkout, &dst)?;

    let out =
        cli_command(&home, &work, &["install", "--no-enable", "--no-acp"]).output_busy_retry()?;
    assert!(
        out.status.success(),
        "install must replace symlink pointing to a source checkout without touching the checkout: {}",
        out_text(&out)
    );
    assert!(
        !fs::symlink_metadata(&dst)?.file_type().is_symlink(),
        "dst must now be a real copied bundle directory"
    );
    assert!(dst.join("bin").join(native_bin_name()).is_file());
    assert!(!dst.join(".git").exists());
    assert_eq!(
        fs::read_to_string(checkout.join("src/main.rs"))?,
        dirty_body,
        "linked dev checkout must stay completely intact"
    );
    Ok(())
}

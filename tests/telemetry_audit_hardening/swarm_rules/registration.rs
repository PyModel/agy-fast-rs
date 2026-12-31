use super::*;

pub(super) struct SyncFixture {
    _tmp: tempfile::TempDir,
    pub(super) home: std::path::PathBuf,
    pub(super) cache: std::path::PathBuf,
    pub(super) options: SwarmRulesSyncOptions,
}

impl SyncFixture {
    pub(super) fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let root = real_home(&tmp)?;
        let home = root.join("home");
        let cache = home.join(".gemini/cache/agy-fast");
        let workspace_dir = root.join("repo");
        let plugin_dir = home.join(".gemini/config/plugins/agy-fast");
        for d in [&cache, &workspace_dir, &plugin_dir] {
            fs::create_dir_all(d)?;
        }
        assert!(
            git_cmd(&workspace_dir, &home)
                .args(["init", "-q"])
                .status()?
                .success()
        );
        fs::write(cache.join("config.json"), r#"{"swarmRules":true}"#)?;
        let home_str = home.to_string_lossy().into_owned();
        let options = SwarmRulesSyncOptions {
            workspace_dir,
            plugin_dir,
            env: Some(HashMap::from([
                ("HOME".to_owned(), home_str.clone()),
                ("USERPROFILE".to_owned(), home_str),
            ])),
            force_enable: false,
        };
        Ok(Self {
            _tmp: tmp,
            home,
            cache,
            options,
        })
    }

    pub(super) fn gemini(&self) -> std::path::PathBuf {
        self.options.workspace_dir.join("GEMINI.md")
    }

    pub(super) fn state(&self) -> std::path::PathBuf {
        self.cache.join(SWARM_RULES_STATE_FILENAME)
    }

    /// Runs `agy-fast config --swarm-rules off --json` in this home, as a user does.
    pub(super) fn disable(&self) -> std::io::Result<std::process::Output> {
        Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"))
            .current_dir(&self.home)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env_remove("GEMINI_HOME")
            .env_remove("AGY_FAST_CACHE_DIR")
            .env_remove("AGY_FAST_SWARM_RULES")
            .env("AGY_FAST_AUTO_UPDATE", "off")
            .args(["config", "--swarm-rules", "off", "--json"])
            .output()
    }

    /// Starts a session in another Git workspace of the same home.
    pub(super) async fn sync_in(
        &self,
        workspace: &Path,
    ) -> Result<SwarmRulesSyncStatus, Box<dyn std::error::Error>> {
        fs::create_dir_all(workspace)?;
        if !workspace.join(".git").exists() {
            assert!(
                git_cmd(workspace, &self.home)
                    .args(["init", "-q"])
                    .status()?
                    .success()
            );
        }
        let mut options = self.options.clone();
        options.workspace_dir = workspace.to_path_buf();
        Ok(sync_workspace_swarm_rules(&options).await.status)
    }

    async fn while_waiting(
        &self,
        change: impl FnOnce() -> TestResult,
    ) -> Result<SwarmRulesSyncStatus, Box<dyn std::error::Error>> {
        let lock = hold_exclusive_lock(&self.cache.join("swarm-rules-state.lock"))?;
        let sync = sync_workspace_swarm_rules(&self.options);
        tokio::pin!(sync);
        assert!(
            tokio::time::timeout(Duration::from_millis(250), &mut sync)
                .await
                .is_err()
        );
        change()?;
        drop(lock);
        Ok(sync.await.status)
    }
}

#[tokio::test]
async fn swarm_rules_preserve_a_file_created_during_lock_contention() -> TestResult {
    let fixture = SyncFixture::new()?;
    let status = fixture
        .while_waiting(|| {
            fs::write(fixture.gemini(), "local note\n")?;
            Ok(())
        })
        .await?;
    assert!(fs::read_to_string(fixture.gemini())?.starts_with("local note\n"));
    assert_eq!(status, SwarmRulesSyncStatus::Updated);
    let state: SwarmRulesStateFile = serde_json::from_slice(&fs::read(fixture.state())?)?;
    assert!(!state.entries[0].created_file);
    assert!(state.entries[0].exclude_entry.is_none());
    Ok(())
}

#[tokio::test]
async fn swarm_rules_recheck_git_after_lock_contention() -> TestResult {
    let fixture = SyncFixture::new()?;
    fs::write(fixture.gemini(), "old\n")?;
    let status = fixture
        .while_waiting(|| {
            fs::write(fixture.gemini(), "tracked\n")?;
            assert!(
                git_cmd(&fixture.options.workspace_dir, &fixture.home)
                    .args(["add", "GEMINI.md"])
                    .status()?
                    .success()
            );
            Ok(())
        })
        .await?;
    assert_eq!(status, SwarmRulesSyncStatus::SkippedTracked);
    assert_eq!(fs::read_to_string(fixture.gemini())?, "tracked\n");
    assert!(!fixture.state().exists());
    Ok(())
}

#[tokio::test]
async fn swarm_rules_recheck_saved_opt_out_after_lock_contention() -> TestResult {
    let fixture = SyncFixture::new()?;
    let status = fixture
        .while_waiting(|| {
            fs::write(fixture.cache.join("config.json"), r#"{"swarmRules":false}"#)?;
            Ok(())
        })
        .await?;
    assert_eq!(status, SwarmRulesSyncStatus::Disabled);
    assert!(!fixture.gemini().exists());
    assert!(!fixture.state().exists());
    Ok(())
}

#[tokio::test]
async fn swarm_rules_unusable_state_does_not_change_workspace_or_excludes() -> TestResult {
    let fixture = SyncFixture::new()?;
    let exclude = fixture.options.workspace_dir.join(".git/info/exclude");
    let original = fs::read(&exclude).ok();
    fs::create_dir(fixture.state())?;
    let blocked = sync_workspace_swarm_rules(&fixture.options).await;
    assert_eq!(blocked.status, SwarmRulesSyncStatus::Error);
    assert!(!fixture.gemini().exists());
    assert_eq!(fs::read(&exclude).ok(), original);
    fs::remove_dir(fixture.state())?;
    fs::write(fixture.state(), "{")?;
    let corrupt = sync_workspace_swarm_rules(&fixture.options).await;
    assert_eq!(corrupt.status, SwarmRulesSyncStatus::Error);
    assert_eq!(fs::read(fixture.state())?, b"{");
    assert!(!fixture.gemini().exists());
    assert_eq!(fs::read(&exclude).ok(), original);
    fs::remove_file(fixture.state())?;
    let retried = sync_workspace_swarm_rules(&fixture.options).await;
    assert_eq!(retried.status, SwarmRulesSyncStatus::Created);
    assert!(fixture.state().is_file());
    Ok(())
}

#[tokio::test]
async fn swarm_rules_unchanged_block_restores_missing_cleanup_record() -> TestResult {
    let fixture = SyncFixture::new()?;
    let first = sync_workspace_swarm_rules(&fixture.options).await;
    assert_eq!(first.status, SwarmRulesSyncStatus::Created);
    let contents = fs::read(fixture.gemini())?;
    fs::remove_file(fixture.state())?;
    let retried = sync_workspace_swarm_rules(&fixture.options).await;
    assert_eq!(retried.status, SwarmRulesSyncStatus::Unchanged);
    assert_eq!(fs::read(fixture.gemini())?, contents);
    let state: SwarmRulesStateFile = serde_json::from_slice(&fs::read(fixture.state())?)?;
    assert_eq!(state.entries.len(), 1);
    assert_eq!(
        state.entries[0].exclude_entry.as_deref(),
        Some("/GEMINI.md")
    );
    Ok(())
}

#[tokio::test]
async fn swarm_rules_disable_waits_for_registration_before_cleanup() -> TestResult {
    let fixture = SyncFixture::new()?;
    let first = sync_workspace_swarm_rules(&fixture.options).await;
    assert_eq!(first.status, SwarmRulesSyncStatus::Created);

    let lock = hold_exclusive_lock(&fixture.cache.join("swarm-rules-state.lock"))?;
    let mut disable = tokio::process::Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"))
        .current_dir(&fixture.home)
        .env("HOME", &fixture.home)
        .env("USERPROFILE", &fixture.home)
        .env_remove("GEMINI_HOME")
        .env_remove("AGY_FAST_CACHE_DIR")
        .env_remove("AGY_FAST_SWARM_RULES")
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .args(["config", "--swarm-rules", "off"])
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while agy_fast::utils::swarm_rules::is_swarm_rules_enabled(fixture.options.env.as_ref()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), disable.wait())
            .await
            .is_err()
    );
    assert!(fixture.gemini().is_file());
    assert!(fixture.state().is_file());
    drop(lock);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), disable.wait())
            .await??
            .success()
    );
    assert!(!fixture.gemini().exists());
    assert!(!fixture.state().exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn swarm_rules_unsafe_exclude_still_guards_tracked_files() -> TestResult {
    let f = SyncFixture::new()?;
    let repo = &f.options.workspace_dir;
    fs::write(f.gemini(), "tracked\n")?;
    assert!(
        git_cmd(repo, &f.home)
            .args(["add", "GEMINI.md"])
            .status()?
            .success()
    );
    let exclude = repo.join(".git/info/exclude");
    if exclude.exists() {
        fs::remove_file(&exclude)?;
    }
    fs::create_dir_all(repo.join(".git/info"))?;
    std::os::unix::fs::symlink(f.cache.join("config.json"), exclude)?;
    let result = sync_workspace_swarm_rules(&f.options).await;
    assert_eq!(result.status, SwarmRulesSyncStatus::SkippedTracked);
    assert_eq!(fs::read_to_string(f.gemini())?, "tracked\n");
    Ok(())
}

#[tokio::test]
async fn swarm_rules_partial_cleanup_reports_saved_setting_and_can_retry() -> TestResult {
    let f = SyncFixture::new()?;
    assert_eq!(
        sync_workspace_swarm_rules(&f.options).await.status,
        SwarmRulesSyncStatus::Created
    );
    let disable = || f.disable();
    let lock = hold_exclusive_lock(&f.cache.join("swarm-rules-state.lock"))?;
    let busy = disable()?;
    drop(lock);
    assert_eq!(busy.status.code(), Some(1), "{busy:?}");
    let json: serde_json::Value = serde_json::from_slice(&busy.stdout)?;
    assert_eq!(json["ok"], false);
    assert_eq!(json["saved"]["swarmRules"], false);
    let note = cleanup_note(&busy)?;
    assert!(note.contains("--swarm-rules off"), "{note}");
    // A busy lock is named as one, so the user knows that waiting is enough.
    assert!(note.contains("swarm-rules-state.lock"), "{note}");
    assert!(note.contains("another agy-fast process"), "{note}");
    assert!(f.state().exists());
    assert!(f.gemini().exists());

    let exclude = f.options.workspace_dir.join(".git/info/exclude");
    let original = fs::read(&exclude)?;
    let repo_lock = hold_exclusive_lock(
        &f.options
            .workspace_dir
            .join(".git/agy-fast-swarm-rules.lock"),
    )?;
    let repo_busy = disable()?;
    assert_eq!(repo_busy.status.code(), Some(1), "{repo_busy:?}");
    let note = cleanup_note(&repo_busy)?;
    assert!(names_path(&note, "repo/.git/info/exclude"), "{note}");
    assert!(note.contains("another agy-fast process"), "{note}");
    assert!(f.state().exists());
    assert!(f.gemini().exists());
    assert_eq!(fs::read(&exclude)?, original);
    drop(repo_lock);

    fs::write(&exclude, [0xff])?;
    let partial = disable()?;
    assert_eq!(partial.status.code(), Some(1), "{partial:?}");
    let note = cleanup_note(&partial)?;
    assert!(names_path(&note, "repo/.git/info/exclude"), "{note}");
    assert!(note.contains("could not be read"), "{note}");
    assert!(!f.gemini().exists());
    assert!(f.state().exists());

    fs::write(&exclude, original)?;
    let retry = disable()?;
    assert!(retry.status.success(), "{retry:?}");
    assert!(!f.state().exists());
    assert!(!fs::read_to_string(&exclude)?.contains("/GEMINI.md"));
    Ok(())
}

/// Whether `note` names a path that ends in `tail`. The start of a recorded path and its
/// separators differ between platforms, so compare the end with `/` as the separator.
pub(super) fn names_path(note: &str, tail: &str) -> bool {
    note.replace('\\', "/").contains(tail)
}

/// The `swarmRulesCleanupNote` of a `config --json` reply.
pub(super) fn cleanup_note(
    out: &std::process::Output,
) -> Result<String, Box<dyn std::error::Error>> {
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    Ok(json["swarmRulesCleanupNote"]
        .as_str()
        .ok_or_else(|| format!("no swarmRulesCleanupNote in {json}"))?
        .to_owned())
}

#[tokio::test]
async fn swarm_rules_keep_the_record_while_the_parent_of_a_workspace_is_missing() -> TestResult {
    check_absent_workspace_keeps_its_record(false).await
}

#[tokio::test]
async fn swarm_rules_keep_the_record_while_the_parent_of_a_workspace_is_empty() -> TestResult {
    check_absent_workspace_keeps_its_record(true).await
}

/// A volume that is away leaves its mount point missing or empty, and then comes back.
/// A session that starts elsewhere in between must not forget the workspace on it.
async fn check_absent_workspace_keeps_its_record(mount_point_stays: bool) -> TestResult {
    let f = SyncFixture::new()?;
    let root = f.home.parent().ok_or("fixture home has no parent")?;
    let (volume, away) = (root.join("volume"), root.join("away"));
    let workspace = volume.join("project");
    assert_eq!(f.sync_in(&workspace).await?, SwarmRulesSyncStatus::Created);
    let exclude = workspace.join(".git/info/exclude");
    assert!(fs::read_to_string(&exclude)?.contains("/GEMINI.md"));

    if mount_point_stays {
        fs::create_dir(&away)?;
        fs::rename(&workspace, away.join("project"))?;
    } else {
        fs::rename(&volume, &away)?;
    }
    assert_eq!(
        sync_workspace_swarm_rules(&f.options).await.status,
        SwarmRulesSyncStatus::Created
    );
    if mount_point_stays {
        fs::rename(away.join("project"), &workspace)?;
    } else {
        fs::rename(&away, &volume)?;
    }

    let out = f.disable()?;
    assert!(out.status.success(), "{out:?}");
    assert!(!workspace.join("GEMINI.md").exists());
    assert!(!fs::read_to_string(&exclude)?.contains("/GEMINI.md"));
    assert!(!f.gemini().exists());
    assert!(!f.state().exists());
    Ok(())
}

#[tokio::test]
async fn swarm_rules_full_list_gives_the_oldest_unreachable_record_to_a_new_workspace() -> TestResult
{
    let f = SyncFixture::new()?;
    let root = f.home.parent().ok_or("fixture home has no parent")?;
    let tracked = |dir: &Path| SwarmRulesTrackedEntry {
        workspace_dir: dir.to_string_lossy().into_owned(),
        file_path: dir.join("GEMINI.md").to_string_lossy().into_owned(),
        created_file: true,
        user_file: false,
        exclude_path: None,
        exclude_entry: None,
        updated_at: "2026-01-01T00:00:00.000Z".into(),
    };
    // The newest record is first. Both unreachable ones are older than every live one.
    let mut entries = Vec::with_capacity(SWARM_RULES_MAX_TRACKED);
    for i in 0..SWARM_RULES_MAX_TRACKED - 2 {
        let live = root.join(format!("live-{i}"));
        fs::create_dir(&live)?;
        entries.push(tracked(&live));
    }
    let (newer, oldest) = (root.join("away/newer"), root.join("away/oldest"));
    entries.extend([tracked(&newer), tracked(&oldest)]);
    let seeded = SwarmRulesStateFile {
        version: 1,
        entries,
    };
    fs::write(f.state(), serde_json::to_string(&seeded)?)?;

    assert_eq!(
        sync_workspace_swarm_rules(&f.options).await.status,
        SwarmRulesSyncStatus::Created
    );
    let saved: SwarmRulesStateFile = serde_json::from_slice(&fs::read(f.state())?)?;
    let dirs: Vec<&str> = saved
        .entries
        .iter()
        .map(|e| e.workspace_dir.as_str())
        .collect();
    assert_eq!(dirs.len(), SWARM_RULES_MAX_TRACKED);
    assert!(dirs.contains(&&*newer.to_string_lossy()), "{dirs:?}");
    assert!(!dirs.contains(&&*oldest.to_string_lossy()), "{dirs:?}");
    Ok(())
}

use super::*;

struct SyncFixture {
    _tmp: tempfile::TempDir,
    home: std::path::PathBuf,
    cache: std::path::PathBuf,
    options: SwarmRulesSyncOptions,
}

impl SyncFixture {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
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

    fn gemini(&self) -> std::path::PathBuf {
        self.options.workspace_dir.join("GEMINI.md")
    }

    fn state(&self) -> std::path::PathBuf {
        self.cache.join(SWARM_RULES_STATE_FILENAME)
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
    let disable = || {
        Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"))
            .current_dir(&f.home)
            .env("HOME", &f.home)
            .env("USERPROFILE", &f.home)
            .env_remove("GEMINI_HOME")
            .env_remove("AGY_FAST_CACHE_DIR")
            .env_remove("AGY_FAST_SWARM_RULES")
            .env("AGY_FAST_AUTO_UPDATE", "off")
            .args(["config", "--swarm-rules", "off", "--json"])
            .output()
    };
    let lock = hold_exclusive_lock(&f.cache.join("swarm-rules-state.lock"))?;
    let busy = disable()?;
    drop(lock);
    assert_eq!(busy.status.code(), Some(1), "{busy:?}");
    let json: serde_json::Value = serde_json::from_slice(&busy.stdout)?;
    assert_eq!(json["ok"], false);
    assert_eq!(json["saved"]["swarmRules"], false);
    assert!(
        json["swarmRulesCleanupNote"]
            .as_str()
            .is_some_and(|s| s.contains("--swarm-rules off"))
    );
    assert!(f.state().exists());
    assert!(f.gemini().exists());

    let exclude = f.options.workspace_dir.join(".git/info/exclude");
    let original = fs::read(&exclude)?;
    let repo_lock = hold_exclusive_lock(
        &f.options
            .workspace_dir
            .join(".git/agy-fast-swarm-rules.lock"),
    )?;
    assert_eq!(disable()?.status.code(), Some(1));
    assert!(f.state().exists());
    assert!(f.gemini().exists());
    assert_eq!(fs::read(&exclude)?, original);
    drop(repo_lock);

    fs::write(&exclude, [0xff])?;
    let partial = disable()?;
    assert_eq!(partial.status.code(), Some(1), "{partial:?}");
    assert!(!f.gemini().exists());
    assert!(f.state().exists());

    fs::write(&exclude, original)?;
    let retry = disable()?;
    assert!(retry.status.success(), "{retry:?}");
    assert!(!f.state().exists());
    assert!(!fs::read_to_string(&exclude)?.contains("/GEMINI.md"));
    Ok(())
}

//! The rules file that agy-fast created is gone, and the user makes another one at its path.

use super::registration::SyncFixture;
use super::*;
use agy_fast::utils::swarm_rules::SWARM_RULES_END_MARKER;

/// Starts a session that creates the rules file and its exclusion.
async fn with_created_file() -> Result<SyncFixture, Box<dyn std::error::Error>> {
    let f = SyncFixture::new()?;
    let first = sync_workspace_swarm_rules(&f.options).await;
    assert_eq!(first.status, SwarmRulesSyncStatus::Created);
    assert!(entry(&f)?.created_file);
    assert!(excludes(&f)?.contains("/GEMINI.md"));
    Ok(f)
}

fn entry(f: &SyncFixture) -> Result<SwarmRulesTrackedEntry, Box<dyn std::error::Error>> {
    let mut state: SwarmRulesStateFile = serde_json::from_slice(&fs::read(f.state())?)?;
    assert_eq!(state.entries.len(), 1);
    Ok(state.entries.remove(0))
}

fn excludes(f: &SyncFixture) -> std::io::Result<String> {
    fs::read_to_string(f.options.workspace_dir.join(".git/info/exclude"))
}

#[tokio::test]
async fn swarm_rules_keep_and_show_a_file_that_the_user_made_between_sessions() -> TestResult {
    for text in ["", "my notes\n"] {
        let f = with_created_file().await?;
        fs::remove_file(f.gemini())?;
        fs::write(f.gemini(), text)?;

        let second = sync_workspace_swarm_rules(&f.options).await;
        assert_eq!(second.status, SwarmRulesSyncStatus::Updated, "{text:?}");
        let entry = entry(&f)?;
        assert!(!entry.created_file, "{text:?}: claims the file of the user");
        assert_eq!(entry.exclude_entry, None, "{text:?}");
        assert!(!excludes(&f)?.contains("/GEMINI.md"), "{text:?}: hidden");
        let status = git_cmd(&f.options.workspace_dir, &f.home)
            .args(["status", "--porcelain"])
            .output()?;
        assert_eq!(String::from_utf8(status.stdout)?, "?? GEMINI.md\n");

        let out = f.disable()?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(fs::read_to_string(f.gemini())?, text);
    }
    Ok(())
}

/// A file that still has the block can be the one that agy-fast created, with notes added.
#[tokio::test]
async fn swarm_rules_keep_the_exclusion_of_a_created_file_with_notes() -> TestResult {
    let f = with_created_file().await?;
    let text = format!("{}\nmy notes\n", fs::read_to_string(f.gemini())?);
    fs::write(f.gemini(), text)?;
    let second = sync_workspace_swarm_rules(&f.options).await;
    assert_eq!(second.status, SwarmRulesSyncStatus::Unchanged);
    assert!(entry(&f)?.created_file);
    assert!(excludes(&f)?.contains("/GEMINI.md"));
    Ok(())
}

/// Adds a linked worktree at `path` that has the rules file of agy-fast too.
fn add_worktree(f: &SyncFixture, path: &Path) -> TestResult {
    let git = |args: &[&str]| {
        git_cmd(&f.options.workspace_dir, &f.home)
            .args(args)
            .status()
    };
    let (name, email) = ("user.name=t", "user.email=t@example.com");
    let commit = ["commit", "-q", "--allow-empty", "-m", "first"];
    assert!(git(&[&["-c", name, "-c", email][..], &commit].concat())?.success());
    let root = path.to_string_lossy();
    assert!(git(&["worktree", "add", "-q", "-b", "other", &root])?.success());
    fs::copy(f.gemini(), path.join("GEMINI.md"))?;
    Ok(())
}

/// All worktrees of a repository share one exclusion. One on a volume that is away still needs it.
#[tokio::test]
async fn swarm_rules_keep_an_exclusion_that_another_worktree_needs() -> TestResult {
    for volume_is in ["here", "away", "an empty mount point"] {
        let f = with_created_file().await?;
        let volume = f.home.join("volume");
        fs::create_dir(&volume)?;
        add_worktree(&f, &volume.join("other"))?;
        if volume_is != "here" {
            fs::rename(&volume, f.home.join("away"))?;
        }
        if volume_is == "an empty mount point" {
            fs::create_dir_all(volume.join("other"))?;
        }
        fs::write(f.gemini(), "my notes\n")?;

        let second = sync_workspace_swarm_rules(&f.options).await;
        assert_eq!(second.status, SwarmRulesSyncStatus::Updated);
        let entry = entry(&f)?;
        assert!(!entry.created_file);
        assert_eq!(entry.exclude_entry.as_deref(), Some("/GEMINI.md"));
        assert!(excludes(&f)?.contains("/GEMINI.md"), "{volume_is}");
    }
    Ok(())
}

/// The block is in the file of the user by then, so only the state can say whose file it is.
#[tokio::test]
async fn swarm_rules_show_a_file_when_the_other_worktree_goes_later() -> TestResult {
    let f = with_created_file().await?;
    let other = f.home.join("other");
    add_worktree(&f, &other)?;
    fs::write(f.gemini(), "my notes\n")?;
    sync_workspace_swarm_rules(&f.options).await;
    let again = sync_workspace_swarm_rules(&f.options).await;
    assert_eq!(again.status, SwarmRulesSyncStatus::Unchanged);
    assert!(excludes(&f)?.contains("/GEMINI.md"), "`other` needs it");

    fs::remove_dir_all(&other)?;
    let last = sync_workspace_swarm_rules(&f.options).await;
    assert_eq!(last.status, SwarmRulesSyncStatus::Unchanged);
    assert_eq!(entry(&f)?.exclude_entry, None);
    assert!(!excludes(&f)?.contains("/GEMINI.md"));
    Ok(())
}

/// Git does not note where the main worktree of a separate Git folder is.
#[tokio::test]
async fn swarm_rules_show_a_file_of_a_repository_with_a_separate_git_folder() -> TestResult {
    for has_other in [false, true] {
        let f = SyncFixture::new()?;
        let git_dir = f.home.join("separate");
        let arg = format!("--separate-git-dir={}", git_dir.display());
        let mut init = git_cmd(&f.options.workspace_dir, &f.home);
        assert!(init.args(["init", "-q", &arg]).status()?.success());
        let excludes = || fs::read_to_string(git_dir.join("info/exclude"));
        sync_workspace_swarm_rules(&f.options).await;
        assert!(excludes()?.contains("/GEMINI.md"));
        if has_other {
            add_worktree(&f, &f.home.join("other"))?;
        }

        fs::write(f.gemini(), "my notes\n")?;
        sync_workspace_swarm_rules(&f.options).await;
        assert_eq!(excludes()?.contains("/GEMINI.md"), has_other);
    }
    Ok(())
}

/// Turning the setting off in one home must not show the files of another home.
#[tokio::test]
async fn swarm_rules_cleanup_keeps_an_exclusion_that_another_home_uses() -> TestResult {
    for is_own in [false, true] {
        let f = with_created_file().await?;
        let other = f.home.join("other");
        add_worktree(&f, &other)?;
        if is_own {
            f.sync_in(&other).await?;
        }
        let out = f.disable()?;
        assert!(out.status.success(), "own: {is_own}: {out:?}");
        assert!(!f.gemini().exists());
        assert_eq!(excludes(&f)?.contains("/GEMINI.md"), !is_own);
        assert!(!f.state().exists(), "own: {is_own}");
    }
    Ok(())
}

/// A deleted worktree that Git still lists needs nothing.
#[tokio::test]
async fn swarm_rules_show_a_file_when_the_other_worktree_was_deleted() -> TestResult {
    let f = with_created_file().await?;
    let other = f.home.join("other");
    add_worktree(&f, &other)?;
    fs::remove_dir_all(&other)?;
    fs::write(f.gemini(), "my notes\n")?;
    sync_workspace_swarm_rules(&f.options).await;
    assert_eq!(entry(&f)?.exclude_entry, None);
    assert!(!excludes(&f)?.contains("/GEMINI.md"));
    Ok(())
}

/// agy-fast does not edit these files, but it must not hide them or track them either.
#[tokio::test]
async fn swarm_rules_show_a_replacement_that_they_do_not_edit() -> TestResult {
    let near_cap = "x".repeat(23_990);
    let over_cap = "x".repeat(30_000);
    let huge = "x".repeat(2 * 1024 * 1024);
    let half_block = format!("{SWARM_RULES_START_MARKER}\n{over_cap}");
    let mut cases = vec![
        (
            Some(near_cap.as_bytes()),
            SwarmRulesSyncStatus::SkippedSizeCap,
        ),
        (
            Some(over_cap.as_bytes()),
            SwarmRulesSyncStatus::SkippedSizeCap,
        ),
        (
            Some(half_block.as_bytes()),
            SwarmRulesSyncStatus::SkippedSizeCap,
        ),
        (Some(huge.as_bytes()), SwarmRulesSyncStatus::SkippedSizeCap),
        (Some(&b"a\0b"[..]), SwarmRulesSyncStatus::SkippedBinary),
    ];
    if cfg!(unix) {
        cases.push((None, SwarmRulesSyncStatus::SkippedSymlink));
    }
    for (content, status) in cases {
        let f = with_created_file().await?;
        fs::remove_file(f.gemini())?;
        if let Some(content) = content {
            fs::write(f.gemini(), content)?;
        } else {
            #[cfg(unix)]
            std::os::unix::fs::symlink("AGENTS.md", f.gemini())?;
        }
        let second = sync_workspace_swarm_rules(&f.options).await;
        assert_eq!(second.status, status);
        assert!(!excludes(&f)?.contains("/GEMINI.md"), "{status:?}: hidden");
        let state: SwarmRulesStateFile = serde_json::from_slice(&fs::read(f.state())?)?;
        assert_eq!(state.entries, [], "{status:?}");

        let out = f.disable()?;
        assert!(out.status.success(), "{status:?}: {out:?}");
        assert!(fs::symlink_metadata(f.gemini()).is_ok(), "{status:?}");
    }
    Ok(())
}

/// A file with the block can be the created one, however large the notes in it are.
#[tokio::test]
async fn swarm_rules_keep_the_exclusion_of_a_created_file_that_grew() -> TestResult {
    let f = with_created_file().await?;
    let text = fs::read_to_string(f.gemini())? + &"x".repeat(30_000);
    fs::write(f.gemini(), text)?;
    let second = sync_workspace_swarm_rules(&f.options).await;
    assert_eq!(second.status, SwarmRulesSyncStatus::SkippedSizeCap);
    assert!(entry(&f)?.created_file);
    assert!(excludes(&f)?.contains("/GEMINI.md"));
    Ok(())
}

/// Another home, or the user, can remove the line. This home must then not claim the next one.
#[tokio::test]
async fn swarm_rules_forget_an_exclusion_that_is_gone() -> TestResult {
    for is_file_gone in [false, true] {
        let f = with_created_file().await?;
        let exclude = f.options.workspace_dir.join(".git/info/exclude");
        if is_file_gone {
            fs::remove_file(&exclude)?;
        } else {
            fs::write(&exclude, "*.log\n")?;
        }
        let second = sync_workspace_swarm_rules(&f.options).await;
        assert_eq!(second.status, SwarmRulesSyncStatus::Unchanged);
        let entry = entry(&f)?;
        assert!(entry.created_file, "the file still has the block");
        assert_eq!(entry.exclude_entry, None, "file gone: {is_file_gone}");
        assert_eq!(exclude.exists(), !is_file_gone);
    }
    Ok(())
}

/// The block is still in the workspace, so turning the setting off must tell the user about it.
#[cfg(unix)]
#[tokio::test]
async fn swarm_rules_keep_track_of_a_block_behind_a_link() -> TestResult {
    let f = with_created_file().await?;
    fs::rename(f.gemini(), f.options.workspace_dir.join("AGENTS.md"))?;
    std::os::unix::fs::symlink("AGENTS.md", f.gemini())?;
    let second = sync_workspace_swarm_rules(&f.options).await;
    assert_eq!(second.status, SwarmRulesSyncStatus::SkippedSymlink);
    assert!(!excludes(&f)?.contains("/GEMINI.md"));
    assert!(!entry(&f)?.created_file);

    let out = f.disable()?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = String::from_utf8(out.stdout)? + &String::from_utf8(out.stderr)?;
    assert!(text.contains("GEMINI.md: now a"), "{text}");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn swarm_rules_release_a_missing_file_in_a_read_only_workspace() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let f = with_created_file().await?;
    fs::remove_file(f.gemini())?;
    let set_mode = |mode| {
        let mode = fs::Permissions::from_mode(mode);
        fs::set_permissions(&f.options.workspace_dir, mode)
    };
    set_mode(0o555)?;
    let second = sync_workspace_swarm_rules(&f.options).await;
    set_mode(0o755)?;
    assert_eq!(second.status, SwarmRulesSyncStatus::SkippedReadOnly);
    assert!(!entry(&f)?.created_file);
    Ok(())
}

/// The record of the user's file does not name the line that the other worktree added later.
#[tokio::test]
async fn swarm_rules_cleanup_removes_a_line_that_another_worktree_added() -> TestResult {
    for is_other_file_gone in [false, true] {
        let f = with_created_file().await?;
        let other = f.home.join("other");
        add_worktree(&f, &other)?;
        fs::remove_file(other.join("GEMINI.md"))?;
        fs::write(f.gemini(), "my notes\n")?;
        sync_workspace_swarm_rules(&f.options).await;
        assert!(!excludes(&f)?.contains("/GEMINI.md"));
        assert_eq!(f.sync_in(&other).await?, SwarmRulesSyncStatus::Created);
        assert!(excludes(&f)?.contains("/GEMINI.md"));
        if is_other_file_gone {
            fs::remove_file(other.join("GEMINI.md"))?;
        }

        let out = f.disable()?;
        assert!(out.status.success(), "gone: {is_other_file_gone}: {out:?}");
        assert!(!excludes(&f)?.contains("/GEMINI.md"), "hidden");
        assert_eq!(fs::read_to_string(f.gemini())?, "my notes\n");
        assert!(!other.join("GEMINI.md").exists());
        assert!(!f.state().exists());
    }
    Ok(())
}

/// An exclusion does nothing for a file that Git tracks.
#[tokio::test]
async fn swarm_rules_need_no_exclusion_for_a_committed_file_in_another_worktree() -> TestResult {
    for is_cleanup in [false, true] {
        let f = with_created_file().await?;
        let other = f.home.join("other");
        add_worktree(&f, &other)?;
        let mut add = git_cmd(&other, &f.home);
        assert!(add.args(["add", "-f", "GEMINI.md"]).status()?.success());
        fs::write(f.gemini(), "my notes\n")?;
        if is_cleanup {
            let out = f.disable()?;
            assert!(out.status.success(), "{out:?}");
        } else {
            sync_workspace_swarm_rules(&f.options).await;
            assert_eq!(entry(&f)?.exclude_entry, None);
        }
        assert!(!excludes(&f)?.contains("/GEMINI.md"), "{is_cleanup}");
        assert!(other.join("GEMINI.md").exists());
    }
    Ok(())
}

#[tokio::test]
async fn swarm_rules_cleanup_removes_every_block_of_a_file() -> TestResult {
    let f = with_created_file().await?;
    let block = fs::read_to_string(f.gemini())?;
    fs::write(f.gemini(), format!("{block}\nmy notes\n\n{block}"))?;
    let out = f.disable()?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read_to_string(f.gemini())?, "my notes\n");
    assert!(!excludes(&f)?.contains("/GEMINI.md"));
    Ok(())
}

/// The first home still has the record of the file that the user deleted.
#[tokio::test]
async fn swarm_rules_keep_hiding_a_file_that_another_home_created() -> TestResult {
    let f = with_created_file().await?;
    fs::write(f.gemini(), "my notes\n")?;
    sync_workspace_swarm_rules(&f.options).await;
    assert!(entry(&f)?.user_file);
    fs::remove_file(f.gemini())?;

    let home = f.home.join("second");
    let cache = home.join(".gemini/cache/agy-fast");
    fs::create_dir_all(&cache)?;
    fs::write(cache.join("config.json"), r#"{"swarmRules":true}"#)?;
    let mut second = f.options.clone();
    let home = home.to_string_lossy().into_owned();
    second.env = Some(HashMap::from([
        ("HOME".to_owned(), home.clone()),
        ("USERPROFILE".to_owned(), home),
    ]));
    let created = sync_workspace_swarm_rules(&second).await;
    assert_eq!(created.status, SwarmRulesSyncStatus::Created);

    sync_workspace_swarm_rules(&f.options).await;
    assert!(excludes(&f)?.contains("/GEMINI.md"), "exposed");
    assert!(!entry(&f)?.user_file);
    Ok(())
}

/// A start or end marker alone, such as after an edit by hand, is not the edge of a block.
#[tokio::test]
async fn swarm_rules_keep_the_text_next_to_a_stray_marker() -> TestResult {
    let (start, end) = (SWARM_RULES_START_MARKER, SWARM_RULES_END_MARKER);
    for text in [
        format!("{start}\nmy notes\n"),
        format!("{start}\nmy notes\n\n{start}\nold\n{end}\n\nmore\n{end}\n"),
        format!("{end}\nmy notes\n{start}\n"),
    ] {
        let f = SyncFixture::new()?;
        fs::write(f.gemini(), &text)?;
        for _ in 0..3 {
            sync_workspace_swarm_rules(&f.options).await;
            let now = fs::read_to_string(f.gemini())?;
            assert!(now.contains("my notes"), "{text:?} became {now:?}");
            assert_eq!(now.contains("more"), text.contains("more"), "{now:?}");
        }
        // The user turns the setting off, on and off again.
        for is_on in [false, true, false] {
            if is_on {
                fs::write(f.cache.join("config.json"), r#"{"swarmRules":true}"#)?;
                sync_workspace_swarm_rules(&f.options).await;
            } else {
                let out = f.disable()?;
                assert!(out.status.success(), "{out:?}");
            }
            let left = fs::read_to_string(f.gemini())?;
            assert!(left.contains("my notes"), "{text:?} became {left:?}");
            assert_eq!(left.contains("more"), text.contains("more"), "{left:?}");
            assert_eq!(left.contains("agy-fast-mcp"), is_on, "{left:?}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn swarm_rules_keep_the_exclusions_below_a_stray_marker() -> TestResult {
    let f = with_created_file().await?;
    let stray = format!("{SWARM_RULES_EXCLUDE_START}\n\n/mine\n\n");
    let exclude = f.options.workspace_dir.join(".git/info/exclude");
    fs::write(&exclude, stray.clone() + &excludes(&f)?)?;
    let out = f.disable()?;
    assert!(out.status.success(), "{out:?}");
    let left = excludes(&f)?;
    assert!(left.starts_with(stray.trim_end()), "{left:?}");
    assert!(!left.contains("/GEMINI.md"), "{left:?}");
    assert!(!left.contains(SWARM_RULES_EXCLUDE_END), "{left:?}");
    Ok(())
}

/// The worktree of the created file is gone. The file in the main one is not from agy-fast.
#[tokio::test]
async fn swarm_rules_cleanup_ends_when_only_files_of_the_user_are_left() -> TestResult {
    for (is_tracked, name) in [
        (true, "GEMINI.md"),
        (true, "gemini.md"),
        (false, "GEMINI.md"),
    ] {
        // The other name is the same file only where names are not case-sensitive.
        if name == "gemini.md" && !cfg!(any(windows, target_os = "macos")) {
            continue;
        }
        let f = with_created_file().await?;
        let other = f.home.join("other");
        add_worktree(&f, &other)?;
        let out = f.disable()?;
        assert!(out.status.success(), "{out:?}");
        fs::remove_file(other.join("GEMINI.md"))?;
        fs::write(f.options.workspace_dir.join(name), "my notes\n")?;
        if is_tracked {
            let mut add = git_cmd(&f.options.workspace_dir, &f.home);
            assert!(add.args(["add", "-f", name]).status()?.success());
        }
        fs::write(f.cache.join("config.json"), r#"{"swarmRules":true}"#)?;
        assert_eq!(f.sync_in(&other).await?, SwarmRulesSyncStatus::Created);
        assert!(excludes(&f)?.contains("/GEMINI.md"));

        fs::remove_dir_all(&other)?;
        let out = f.disable()?;
        assert!(out.status.success(), "{is_tracked} {name}: {out:?}");
        assert!(!excludes(&f)?.contains("/GEMINI.md"));
        assert!(!f.state().exists());
        assert_eq!(fs::read_to_string(f.gemini())?, "my notes\n");
    }
    Ok(())
}

/// The line is for a worktree of another home, and its volume is away.
#[tokio::test]
async fn swarm_rules_cleanup_keeps_a_line_for_a_volume_that_is_away() -> TestResult {
    for is_recorded in [true, false] {
        let f = with_created_file().await?;
        let volume = f.home.join("volume");
        fs::create_dir(&volume)?;
        add_worktree(&f, &volume.join("other"))?;
        fs::rename(&volume, f.home.join("away"))?;
        if !is_recorded {
            let mut state: SwarmRulesStateFile = serde_json::from_slice(&fs::read(f.state())?)?;
            state.entries[0].exclude_path = None;
            state.entries[0].exclude_entry = None;
            fs::write(f.state(), serde_json::to_string(&state)?)?;
        }
        let out = f.disable()?;
        assert!(out.status.success(), "{out:?}");
        assert!(excludes(&f)?.contains("/GEMINI.md"), "{is_recorded}");
        assert!(!f.gemini().exists());
    }
    Ok(())
}

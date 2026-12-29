//! `agy-fast config --swarm-rules off`, as a user runs it: what it reports and when it ends.

use super::registration::{SyncFixture, cleanup_note, names_path};
use super::*;

#[cfg(unix)]
#[tokio::test]
async fn swarm_rules_cleanup_names_a_linked_rules_file_and_stops_tracking_it() -> TestResult {
    check_replaced_rules_file("symbolic link", |f| {
        let moved = f.options.workspace_dir.join("AGENTS.md");
        fs::rename(f.gemini(), &moved)?;
        std::os::unix::fs::symlink("AGENTS.md", f.gemini())?;
        Ok(moved)
    })
    .await
}

#[tokio::test]
async fn swarm_rules_cleanup_names_a_directory_in_place_of_the_rules_file() -> TestResult {
    check_replaced_rules_file("directory", |f| {
        let moved = f.options.workspace_dir.join("AGENTS.md");
        fs::rename(f.gemini(), &moved)?;
        fs::create_dir(f.gemini())?;
        Ok(moved)
    })
    .await
}

/// A rules file that is no longer a regular file can never be cleaned by a retry: agy-fast
/// does not write through a link. The first run says so and names the path. The next one is
/// clean, because nothing is left that agy-fast could do.
async fn check_replaced_rules_file(
    kind: &str,
    replace: impl FnOnce(&SyncFixture) -> std::io::Result<std::path::PathBuf>,
) -> TestResult {
    let f = SyncFixture::new()?;
    assert_eq!(
        sync_workspace_swarm_rules(&f.options).await.status,
        SwarmRulesSyncStatus::Created
    );
    let block = fs::read_to_string(f.gemini())?;
    let exclude = f.options.workspace_dir.join(".git/info/exclude");
    assert!(fs::read_to_string(&exclude)?.contains("/GEMINI.md"));
    let moved = replace(&f)?;
    let replaced = fs::symlink_metadata(f.gemini())?.file_type();

    let first = f.disable()?;
    assert_eq!(first.status.code(), Some(1), "{first:?}");
    let note = cleanup_note(&first)?;
    assert!(names_path(&note, "repo/GEMINI.md"), "{note}");
    assert!(note.contains(kind), "{note}");
    // No retry can clean this, so the note must not ask for one.
    assert!(!note.contains("--swarm-rules off"), "{note}");
    // The user's files are as they left them.
    assert_eq!(fs::read_to_string(&moved)?, block);
    assert_eq!(fs::symlink_metadata(f.gemini())?.file_type(), replaced);
    // The exclusion stays, because another worktree of the repository can still need it.
    // The note names it, and no record is left to retry.
    assert!(fs::read_to_string(&exclude)?.contains("/GEMINI.md"));
    assert!(names_path(&note, "repo/.git/info/exclude"), "{note}");
    assert!(!f.state().exists());

    let second = f.disable()?;
    assert!(second.status.success(), "{second:?}");
    Ok(())
}

#[tokio::test]
async fn swarm_rules_cleanup_ends_when_the_workspace_became_a_file() -> TestResult {
    let f = SyncFixture::new()?;
    assert_eq!(
        sync_workspace_swarm_rules(&f.options).await.status,
        SwarmRulesSyncStatus::Created
    );
    fs::remove_dir_all(&f.options.workspace_dir)?;
    fs::write(&f.options.workspace_dir, "not a folder any more\n")?;

    let out = f.disable()?;
    assert!(out.status.success(), "{out:?}");
    assert!(!f.state().exists());
    assert_eq!(
        fs::read_to_string(&f.options.workspace_dir)?,
        "not a folder any more\n"
    );
    Ok(())
}

/// `git submodule absorbgitdirs` moves the Git folder away and leaves a file named `.git`.
/// The exclusion moved with it, to a place that the record does not name.
#[tokio::test]
async fn swarm_rules_cleanup_names_an_exclusion_that_moved_with_the_git_folder() -> TestResult {
    let f = SyncFixture::new()?;
    assert_eq!(
        sync_workspace_swarm_rules(&f.options).await.status,
        SwarmRulesSyncStatus::Created
    );
    let git = f.options.workspace_dir.join(".git");
    let moved = f.home.join("moved-git");
    fs::rename(&git, &moved)?;
    fs::write(&git, format!("gitdir: {}\n", moved.display()))?;

    let first = f.disable()?;
    assert_eq!(first.status.code(), Some(1), "{first:?}");
    let note = cleanup_note(&first)?;
    assert!(names_path(&note, "repo/.git/info/exclude"), "{note}");
    assert!(note.contains("/GEMINI.md"), "{note}");
    assert!(!note.contains("--swarm-rules off"), "{note}");
    // The block is gone. The line that agy-fast could not reach is as it was.
    assert!(!f.gemini().exists());
    assert!(fs::read_to_string(moved.join("info/exclude"))?.contains("/GEMINI.md"));
    assert!(!f.state().exists());

    let second = f.disable()?;
    assert!(second.status.success(), "{second:?}");
    Ok(())
}

#[tokio::test]
async fn swarm_rules_cleanup_names_a_state_file_that_it_cannot_use() -> TestResult {
    let f = SyncFixture::new()?;
    for (state, cause) in [
        (r#"{"version":2,"entries":[]}"#, "newer agy-fast"),
        (r#"{"version":1,"entr"#, "not valid"),
    ] {
        fs::write(f.state(), state)?;
        let out = f.disable()?;
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let note = cleanup_note(&out)?;
        assert!(
            names_path(&note, ".gemini/cache/agy-fast/swarm-rules-state.json"),
            "{note}"
        );
        assert!(note.contains(cause), "{note}");
        // The records in it may still matter. Leave it for the user or a newer agy-fast.
        assert_eq!(fs::read_to_string(f.state())?, state);
    }
    Ok(())
}

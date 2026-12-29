//! Registration and cleanup share one lock per cache home.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jiff::Timestamp;

use super::git::{
    ensure_git_info_exclude_entry_sync, exclude_target, lock_git_exclude, managed_exclude_entry,
    prune_stale_tracked_entries_sync, remove_git_info_exclude_entry_sync,
    write_file_atomically_sync, write_rules_if_unchanged,
};
use super::{
    ExcludeEntryResult, ReadExistingGeminiOutcome, SWARM_RULES_END_MARKER, SWARM_RULES_MAX_TRACKED,
    SWARM_RULES_START_MARKER, SWARM_RULES_STATE_FILENAME, SWARM_RULES_STATE_MAX_BYTES,
    SwarmRulesStateFile, SwarmRulesTrackedEntry, UpsertMarkedResult, path_compare_key,
    read_existing_gemini_sync, strip_marked_block,
};
use crate::phase2::updater::{UpdateLockGuard, acquire_lock};
use crate::utils::fs_utils::read_regular_file_nofollow_bounded;

pub(crate) fn acquire_swarm_rules_lock(cache_dir: &Path) -> Option<UpdateLockGuard> {
    // Windows may already have spent 180 ms retrying a sharing violation inside acquire_lock.
    // Count that time toward the hook's wait budget too.
    const WAIT: Duration = Duration::from_millis(1500);
    const POLL: Duration = Duration::from_millis(20);
    let lock_path = cache_dir.join("swarm-rules-state.lock");
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(guard) = acquire_lock(&lock_path).ok()? {
            return Some(guard);
        }
        let left = deadline.checked_duration_since(Instant::now())?;
        std::thread::sleep(POLL.min(left));
        if Instant::now() >= deadline {
            return None;
        }
    }
}

fn load_state(path: &Path) -> Result<SwarmRulesStateFile, ()> {
    match read_regular_file_nofollow_bounded(path, SWARM_RULES_STATE_MAX_BYTES, true) {
        Ok(raw) => {
            let text = std::str::from_utf8(&raw).map_err(|_| ())?;
            let state: SwarmRulesStateFile =
                serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text))
                    .map_err(|_| ())?;
            if state.version != 1 {
                return Err(());
            }
            Ok(state)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(SwarmRulesStateFile {
            version: 1,
            entries: Vec::new(),
        }),
        Err(_) => Err(()),
    }
}

fn save_state(path: &Path, state: &SwarmRulesStateFile) -> Result<(), ()> {
    let mut payload = serde_json::to_string_pretty(state).map_err(|_| ())?;
    payload.push('\n');
    if payload.len() as u64 > SWARM_RULES_STATE_MAX_BYTES {
        return Err(());
    }
    write_file_atomically_sync(path, &payload).map_err(|_| ())
}

fn changed_exclusion(record: &SwarmRulesTrackedEntry, target: Option<&ExcludeEntryResult>) -> bool {
    let (Some(path), Some(item), Some(target)) = (
        record.exclude_path.as_deref(),
        record.exclude_entry.as_deref(),
        target,
    ) else {
        return false;
    };
    path_compare_key(path) != path_compare_key(&target.exclude_path.to_string_lossy())
        || item.trim() != target.entry
}

fn register(
    state: &SwarmRulesStateFile,
    mut entry: SwarmRulesTrackedEntry,
    target: Option<&ExcludeEntryResult>,
    changed: bool,
) -> SwarmRulesStateFile {
    let key = path_compare_key(&entry.file_path);
    let mut retained = Vec::with_capacity(state.entries.len());
    let mut previous = None;
    for record in &state.entries {
        if record.file_path.is_empty() || record.workspace_dir.is_empty() {
            if record.is_exclude_only() {
                retained.push(record.clone());
            }
            continue;
        }
        if path_compare_key(&record.file_path) != key {
            retained.push(record.clone());
        } else if changed_exclusion(record, target) {
            // The same workspace path now belongs to a different repository. Retry only
            // the old exclusion, never a workspace edit against its new occupant.
            let mut pending = record.clone();
            pending.workspace_dir.clear();
            pending.file_path.clear();
            pending.created_file = false;
            retained.push(pending);
        } else {
            previous.get_or_insert(record);
        }
    }
    if let Some(prev) = previous {
        entry.created_file |= prev.created_file;
        if entry.exclude_path.is_none() {
            entry.exclude_path.clone_from(&prev.exclude_path);
            entry.exclude_entry.clone_from(&prev.exclude_entry);
        }
        if !changed {
            entry.updated_at.clone_from(&prev.updated_at);
        }
    }
    let mut entries = prune_stale_tracked_entries_sync(
        retained,
        entry
            .exclude_path
            .as_deref()
            .zip(entry.exclude_entry.as_deref()),
    );
    entries.insert(0, entry);
    SwarmRulesStateFile {
        version: state.version,
        entries,
    }
}

fn has_managed_publication(path: &Path) -> bool {
    let ReadExistingGeminiOutcome::Loaded(text) = read_existing_gemini_sync(path) else {
        return false;
    };
    let stripped = strip_marked_block(&text, SWARM_RULES_START_MARKER, SWARM_RULES_END_MARKER);
    stripped.removed && stripped.is_empty
}

pub(super) enum CommitOutcome {
    Disabled,
    Saved { exclude_updated: bool },
}

pub(super) fn commit_swarm_rules_sync(
    _guard: UpdateLockGuard,
    cache_dir: &Path,
    gemini_path: &Path,
    previous: Option<&str>,
    upserted: &UpsertMarkedResult,
    git_target: Option<&(PathBuf, String)>,
    still_enabled: impl FnOnce() -> bool,
) -> Result<CommitOutcome, ()> {
    let state_path = cache_dir.join(SWARM_RULES_STATE_FILENAME);
    let state = load_state(&state_path)?;
    let target = git_target.map(|(dir, rel)| exclude_target(dir, rel));
    let exclude = target
        .as_ref()
        .filter(|target| previous.is_none() || managed_exclude_entry(target));
    let entry = SwarmRulesTrackedEntry {
        workspace_dir: gemini_path
            .parent()
            .ok_or(())?
            .to_string_lossy()
            .into_owned(),
        file_path: gemini_path.to_string_lossy().into_owned(),
        created_file: previous.is_none(),
        exclude_path: exclude.map(|e| e.exclude_path.to_string_lossy().into_owned()),
        exclude_entry: exclude.map(|e| e.entry.clone()),
        updated_at: format!("{:.3}", Timestamp::now()),
    };
    let next = register(&state, entry, target.as_ref(), upserted.changed);
    // Never evict the last cleanup record for a live workspace or a deferred exclusion.
    if next.entries.len() > SWARM_RULES_MAX_TRACKED {
        return Err(());
    }
    // Keep the exclusion reserved until publication or rollback finishes. Pruning
    // above takes its own short-lived locks, one repository at a time.
    let _repo_guard = exclude
        .map(|e| lock_git_exclude(&e.exclude_path).ok_or(()))
        .transpose()?;
    // Register before publishing either change, so cleanup can find it after interruption.
    if next != state {
        save_state(&state_path, &next)?;
    }
    let rollback_registration = || {
        if next != state {
            let _ = save_state(&state_path, &state);
        }
    };
    let mut added = None;
    if previous.is_none()
        && let Some((dir, rel)) = git_target
    {
        let Some(result) = ensure_git_info_exclude_entry_sync(dir, rel) else {
            rollback_registration();
            return Err(());
        };
        if result.added {
            added = Some(result);
        }
    }
    // The CLI saves opt-out before waiting on this lock. It can time out during slow I/O.
    let disabled = !still_enabled();
    if disabled
        || (upserted.changed
            && write_rules_if_unchanged(gemini_path, previous, &upserted.content).is_err())
    {
        // An independently locked home may have used our exclusion and won creation.
        // Keep a competing user note visible to Git.
        if let Some(added) = &added
            && !has_managed_publication(gemini_path)
            && !remove_git_info_exclude_entry_sync(added)
        {
            // Leave the registration for cleanup if we could not undo the exclusion.
            return Err(());
        }
        rollback_registration();
        return if disabled {
            Ok(CommitOutcome::Disabled)
        } else {
            Err(())
        };
    }
    Ok(CommitOutcome::Saved {
        exclude_updated: added.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn swarm_rules_new_file_conflict_keeps_winning_home_exclusion() -> std::io::Result<()> {
        check_competing_homes(false)
    }

    #[test]
    fn swarm_rules_other_home_retries_after_in_flight_rollback() -> std::io::Result<()> {
        check_competing_homes(true)
    }

    fn check_competing_homes(rollback_first: bool) -> std::io::Result<()> {
        use crate::utils::swarm_rules::render_workspace_swarm_rules_block;

        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let main = root.join("main");
        let isolated = root.join("isolated");
        let git = root.join(".git");
        fs::create_dir(&git)?;
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
        let main_guard = acquire_swarm_rules_lock(&main)
            .ok_or_else(|| std::io::Error::other("missing main lock"))?;
        let isolated_guard = acquire_swarm_rules_lock(&isolated)
            .ok_or_else(|| std::io::Error::other("missing isolated lock"))?;
        let path = root.join("GEMINI.md");
        let target = (git.clone(), "GEMINI.md".to_owned());
        let rules = |cmd| UpsertMarkedResult {
            changed: true,
            content: format!("{}\n", render_workspace_swarm_rules_block(cmd)),
        };
        let winner = rules("isolated-cli");
        if rollback_first {
            // The second home must not adopt a line that the first could still roll back.
            let result = commit_swarm_rules_sync(
                main_guard,
                &main,
                &path,
                None,
                &rules("main-cli"),
                Some(&target),
                || {
                    let second = commit_swarm_rules_sync(
                        isolated_guard,
                        &isolated,
                        &path,
                        None,
                        &winner,
                        Some(&target),
                        || true,
                    );
                    assert!(second.is_err());
                    false
                },
            );
            assert!(matches!(result, Ok(CommitOutcome::Disabled)));
            assert!(!path.exists());
            assert!(!fs::read_to_string(git.join("info/exclude"))?.contains("/GEMINI.md"));
            let retry = acquire_swarm_rules_lock(&isolated)
                .ok_or_else(|| std::io::Error::other("missing retry lock"))?;
            let saved = commit_swarm_rules_sync(
                retry,
                &isolated,
                &path,
                None,
                &winner,
                Some(&target),
                || true,
            );
            assert!(matches!(
                saved,
                Ok(CommitOutcome::Saved {
                    exclude_updated: true
                })
            ));
        } else {
            // Both homes observed a missing file. The isolated home publishes first.
            let second = commit_swarm_rules_sync(
                isolated_guard,
                &isolated,
                &path,
                None,
                &winner,
                Some(&target),
                || true,
            );
            assert!(matches!(
                second,
                Ok(CommitOutcome::Saved {
                    exclude_updated: true
                })
            ));
            let result = commit_swarm_rules_sync(
                main_guard,
                &main,
                &path,
                None,
                &rules("main-cli"),
                Some(&target),
                || true,
            );
            assert!(result.is_err());
        }
        assert_eq!(fs::read_to_string(path)?, winner.content);
        assert!(
            fs::read_to_string(git.join("info/exclude"))?
                .lines()
                .any(|line| line == "/GEMINI.md")
        );
        let state = |dir: &Path| {
            load_state(&dir.join(SWARM_RULES_STATE_FILENAME))
                .map_err(|()| std::io::Error::other("unreadable state"))
        };
        assert_eq!(state(&main)?.entries.len(), 0);
        let saved = state(&isolated)?;
        assert_eq!(saved.entries.len(), 1);
        assert_eq!(
            saved.entries[0].exclude_entry.as_deref(),
            Some("/GEMINI.md")
        );
        Ok(())
    }

    #[test]
    fn swarm_rules_new_file_conflict_removes_managed_exclusion() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let cache = root.join("cache");
        let git = root.join(".git");
        fs::create_dir(&git)?;
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
        let guard = acquire_swarm_rules_lock(&cache)
            .ok_or_else(|| std::io::Error::other("missing lock"))?;
        let path = root.join("GEMINI.md");
        fs::write(&path, "editor")?;
        let upserted = UpsertMarkedResult {
            changed: true,
            content: "generated".into(),
        };
        let target = (git.clone(), "GEMINI.md".to_owned());
        assert!(
            commit_swarm_rules_sync(guard, &cache, &path, None, &upserted, Some(&target), || {
                true
            })
            .is_err()
        );
        assert_eq!(fs::read_to_string(path)?, "editor");
        assert!(!fs::read_to_string(git.join("info/exclude"))?.contains("/GEMINI.md"));
        Ok(())
    }

    #[test]
    fn swarm_rules_opt_out_during_commit_cancels_publication() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let cache = root.join("cache");
        let git = root.join(".git");
        fs::create_dir(&git)?;
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
        let guard = acquire_swarm_rules_lock(&cache)
            .ok_or_else(|| std::io::Error::other("missing lock"))?;
        let path = root.join("GEMINI.md");
        let upserted = UpsertMarkedResult {
            changed: true,
            content: "generated".into(),
        };
        let target = (git.clone(), "GEMINI.md".to_owned());
        let outcome =
            commit_swarm_rules_sync(guard, &cache, &path, None, &upserted, Some(&target), || {
                false
            });
        assert!(!path.exists());
        assert!(matches!(outcome, Ok(CommitOutcome::Disabled)));
        assert!(!fs::read_to_string(git.join("info/exclude"))?.contains("/GEMINI.md"));
        Ok(())
    }
}

//! Registration and cleanup share one lock per cache home.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jiff::Timestamp;

use super::claims::{
    forget_exclusion, forget_lost_exclusion, has_rules_block, hides_user_file, is_only_rules_block,
    release_created_file,
};
use super::git::{
    ensure_git_info_exclude_entry_sync, exclude_target, lock_git_exclude, managed_exclude_entry,
    prune_stale_tracked_entries_sync, remove_git_info_exclude_entry_sync,
    write_file_atomically_sync, write_rules_if_unchanged,
};
use super::{
    ExcludeEntryResult, ReadExistingGeminiOutcome, SWARM_RULES_MAX_TRACKED,
    SWARM_RULES_STATE_FILENAME, SWARM_RULES_STATE_MAX_BYTES, SwarmRulesStateFile,
    SwarmRulesTrackedEntry, UpsertMarkedResult, path_compare_key, read_existing_gemini_sync,
};
use crate::phase2::updater::{UpdateLockGuard, acquire_lock, lock_dir};
use crate::utils::fs_utils::read_regular_file_nofollow_bounded;

/// Why [`try_acquire_swarm_rules_lock`] did not take the lock of a cache home.
#[derive(Debug)]
pub(crate) enum SwarmRulesLockError {
    /// Another process held the lock at this path for the whole wait.
    Busy(PathBuf),
    /// The lock file cannot be used. The text names it and gives the cause.
    Unusable(String),
}

/// The lock of a cache home.
///
/// It is on the lock file and, where the system can do that, on the directory. Another session then
/// stays out when someone deletes only the lock file, while the state file still has the entries of
/// this session.
pub(crate) struct SwarmRulesLock {
    file: UpdateLockGuard,
    dir: Option<UpdateLockGuard>,
    cache_dir: PathBuf,
}

impl SwarmRulesLock {
    fn try_new(cache_dir: &Path, lock_path: &Path) -> Result<Option<Self>, String> {
        let Some(file) = acquire_lock(lock_path)? else {
            return Ok(None);
        };
        let dir = match lock_dir(cache_dir) {
            Ok(None) => return Ok(None),
            Ok(dir) => dir,
            // The lock file is then the only protection.
            Err(_) => None,
        };
        Ok(Some(Self {
            file,
            dir,
            cache_dir: cache_dir.to_path_buf(),
        }))
    }

    /// Whether no other session can have the lock of this cache home by now.
    pub(crate) fn is_current(&self) -> bool {
        self.dir.as_ref().map_or_else(
            || self.file.is_current(),
            |dir| dir.is_lock_of_dir(&self.cache_dir),
        )
    }
}

pub(crate) fn try_acquire_swarm_rules_lock(
    cache_dir: &Path,
) -> Result<SwarmRulesLock, SwarmRulesLockError> {
    // Windows may already have spent 180 ms retrying a sharing violation inside acquire_lock.
    // Count that time toward the hook's wait budget too.
    const WAIT: Duration = Duration::from_millis(1500);
    const POLL: Duration = Duration::from_millis(20);
    let lock_path = cache_dir.join("swarm-rules-state.lock");
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(lock) =
            SwarmRulesLock::try_new(cache_dir, &lock_path).map_err(SwarmRulesLockError::Unusable)?
        {
            return Ok(lock);
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return Err(SwarmRulesLockError::Busy(lock_path));
        };
        std::thread::sleep(POLL.min(left));
        if Instant::now() >= deadline {
            return Err(SwarmRulesLockError::Busy(lock_path));
        }
    }
}

pub(crate) fn acquire_swarm_rules_lock(cache_dir: &Path) -> Option<SwarmRulesLock> {
    try_acquire_swarm_rules_lock(cache_dir).ok()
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

/// The turn of one process to change the state file.
pub(super) struct StateTurn {
    lock: SwarmRulesLock,
    path: PathBuf,
}

impl StateTurn {
    pub(super) fn start(
        lock: SwarmRulesLock,
        cache_dir: &Path,
    ) -> Result<(Self, SwarmRulesStateFile), ()> {
        let path = cache_dir.join(SWARM_RULES_STATE_FILENAME);
        let state = load_state(&path)?;
        Ok((Self { lock, path }, state))
    }

    /// Fails when someone deleted the cache directory, because another process can then have a turn too,
    /// and this would overwrite what it saved. The next session syncs again.
    pub(super) fn save(&self, state: &SwarmRulesStateFile) -> Result<(), ()> {
        if !self.lock.is_current() {
            return Err(());
        }
        save_state(&self.path, state)
    }
}

/// Adds `record`, an exclusion that is still to remove, to the state of a new turn. The turn that
/// made the exclusion is lost, and without the record no cleanup would find it.
fn keep_exclusion(cache_dir: &Path, record: &SwarmRulesTrackedEntry) -> Result<(), ()> {
    // A turn is lost only when someone deletes the cache directory during it.
    const MAX_TURNS: usize = 3;
    for _ in 0..MAX_TURNS {
        let lock = acquire_swarm_rules_lock(cache_dir).ok_or(())?;
        let (turn, mut state) = StateTurn::start(lock, cache_dir)?;
        let is_same = |entry: &SwarmRulesTrackedEntry| {
            entry.exclude_path == record.exclude_path && entry.exclude_entry == record.exclude_entry
        };
        if state.entries.iter().any(is_same) {
            return Ok(());
        }
        let exclusion = record
            .exclude_path
            .as_deref()
            .zip(record.exclude_entry.as_deref());
        state.entries = prune_stale_tracked_entries_sync(
            state.entries,
            exclusion,
            // The record takes one place.
            SWARM_RULES_MAX_TRACKED - 1,
        );
        if state.entries.len() >= SWARM_RULES_MAX_TRACKED {
            return Err(());
        }
        state.entries.insert(0, record.clone());
        if turn.save(&state).is_ok() {
            return Ok(());
        }
        if turn.lock.is_current() {
            return Err(());
        }
    }
    Err(())
}

fn save_state(path: &Path, state: &SwarmRulesStateFile) -> Result<(), ()> {
    let mut payload = serde_json::to_string_pretty(state).map_err(|_| ())?;
    payload.push('\n');
    if payload.len() as u64 > SWARM_RULES_STATE_MAX_BYTES {
        return Err(());
    }
    write_file_atomically_sync(path, &payload).map_err(|_| ())
}

pub(super) fn changed_exclusion(
    record: &SwarmRulesTrackedEntry,
    target: Option<&ExcludeEntryResult>,
) -> bool {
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

fn detach_workspace(record: &mut SwarmRulesTrackedEntry) {
    record.workspace_dir.clear();
    record.file_path.clear();
    record.created_file = false;
    record.user_file = false;
}

fn register(
    state: &SwarmRulesStateFile,
    mut entry: SwarmRulesTrackedEntry,
    target: Option<&ExcludeEntryResult>,
    changed: bool,
    has_user_text: bool,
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
            detach_workspace(&mut pending);
            retained.push(pending);
        } else {
            previous.get_or_insert(record);
        }
    }
    if let Some(prev) = previous {
        entry.created_file |= prev.created_file;
        // Another home can have created this file after the user deleted the one of the record.
        entry.user_file |= prev.user_file && has_user_text;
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
        // The new entry takes one place.
        SWARM_RULES_MAX_TRACKED - 1,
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
    is_only_rules_block(&text)
}

pub(super) enum CommitOutcome {
    Disabled,
    Saved { exclude_updated: bool },
}

pub(super) fn commit_swarm_rules_sync(
    lock: SwarmRulesLock,
    cache_dir: &Path,
    gemini_path: &Path,
    previous: Option<&str>,
    upserted: &UpsertMarkedResult,
    git_target: Option<&(PathBuf, String)>,
    still_enabled: impl FnOnce() -> bool,
) -> Result<CommitOutcome, ()> {
    let (turn, mut state) = StateTurn::start(lock, cache_dir)?;
    let has_block = previous.is_some_and(has_rules_block);
    if !has_block {
        release_created_file(&turn, &mut state, gemini_path)?;
    }
    let target = git_target.map(|(dir, rel)| exclude_target(dir, rel));
    let mut is_stale = false;
    if previous.is_some()
        && let Some(target) = &target
    {
        is_stale = forget_lost_exclusion(&mut state, target);
    }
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
        user_file: previous.is_some() && !has_block,
        exclude_path: exclude.map(|e| e.exclude_path.to_string_lossy().into_owned()),
        exclude_entry: exclude.map(|e| e.entry.clone()),
        updated_at: format!("{:.3}", Timestamp::now()),
    };
    let has_user_text = previous.is_some_and(|text| !is_only_rules_block(text));
    let mut next = register(
        &state,
        entry,
        target.as_ref(),
        upserted.changed,
        has_user_text,
    );
    // Never evict the last cleanup record for a live workspace or a deferred exclusion.
    if next.entries.len() > SWARM_RULES_MAX_TRACKED {
        return Err(());
    }
    // Keep the exclusion reserved until publication or rollback finishes. Pruning
    // above takes its own short-lived locks, one repository at a time.
    let repo_guard = exclude
        .map(|e| lock_git_exclude(&e.exclude_path).ok_or(()))
        .transpose()?;
    // The exclusion was for the file that agy-fast created, and the user has made another one since.
    // A failure ends the sync before it adds the block, so that the next session tries again. When
    // another worktree needs the line, it stays, and a later session looks again.
    if previous.is_some()
        && next.entries.first().is_some_and(|entry| entry.user_file)
        && let Some(target) = exclude
        && hides_user_file(target, gemini_path)
    {
        if !remove_git_info_exclude_entry_sync(target) {
            return Err(());
        }
        forget_exclusion(&mut next, target);
        forget_exclusion(&mut state, target);
        is_stale = true;
    }
    let (state, next) = (state, next);
    // Register before publishing either change, so cleanup can find it after interruption.
    if is_stale || next != state {
        turn.save(&next)?;
    }
    let rollback_registration = |state: &SwarmRulesStateFile| {
        if next != *state {
            let _ = turn.save(state);
        }
    };
    let mut added = None;
    if previous.is_none()
        && let Some((dir, rel)) = git_target
    {
        let Some(result) = ensure_git_info_exclude_entry_sync(dir, rel) else {
            rollback_registration(&state);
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
        // An editor can publish without taking the repository lock. Keep only the
        // exclusion if the winning block uses it or the rollback needs a retry.
        let is_managed = has_managed_publication(gemini_path);
        let managed = added.is_some() && is_managed;
        // The exclusion of an earlier session was for the file that is gone.
        let leftover = target.as_ref().filter(|target| {
            previous.is_none()
                && added.is_none()
                && !is_managed
                && hides_user_file(target, gemini_path)
        });
        let unneeded = added.as_ref().or(leftover);
        if let Some(line) = unneeded
            && (managed || !remove_git_info_exclude_entry_sync(line))
        {
            // Reuse the slot reserved by register, even when the list is full.
            let mut pending = next;
            detach_workspace(pending.entries.first_mut().ok_or(())?);
            if turn.save(&pending).is_err() {
                if turn.lock.is_current() {
                    return Err(());
                }
                // Every process takes the state lock before the lock of a repository.
                drop(repo_guard);
                keep_exclusion(cache_dir, pending.entries.first().ok_or(())?)?;
            }
            if !managed {
                return Err(());
            }
        } else {
            let mut state = state;
            if let Some(line) = unneeded {
                forget_exclusion(&mut state, line);
            }
            rollback_registration(&state);
        }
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

    /// Someone deletes the cache during a sync, and another session saves its own entry.
    #[cfg(unix)]
    #[test]
    fn swarm_rules_rollback_keeps_the_entry_of_a_later_turn() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let cache = root.join("cache");
        let missing = || std::io::Error::other("missing lock");
        let rules = UpsertMarkedResult {
            changed: true,
            content: "rules\n".to_owned(),
        };
        let sync = |lock, name: &str, still_enabled: &dyn Fn() -> bool| {
            let path = root.join(name);
            commit_swarm_rules_sync(lock, &cache, &path, None, &rules, None, still_enabled)
        };
        let first = acquire_swarm_rules_lock(&cache).ok_or_else(missing)?;
        // The first session is disabled at the end, so it takes its registration back.
        let result = sync(first, "first.md", &|| {
            let saved = fs::remove_dir_all(&cache).is_ok()
                && acquire_swarm_rules_lock(&cache)
                    .is_some_and(|second| sync(second, "second.md", &|| true).is_ok());
            assert!(saved, "the second session did not save");
            false
        });
        assert!(matches!(result, Ok(CommitOutcome::Disabled)));
        let state = load_state(&cache.join(SWARM_RULES_STATE_FILENAME))
            .map_err(|()| std::io::Error::other("unreadable state"))?;
        assert_eq!(state.entries.len(), 1);
        assert!(state.entries[0].file_path.ends_with("second.md"));
        Ok(())
    }

    /// The same, while the exclusion of the first session cannot be removed.
    #[cfg(unix)]
    #[test]
    fn swarm_rules_lost_turn_keeps_its_pending_exclusion() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let cache = root.join("cache");
        let git = root.join(".git");
        fs::create_dir(&git)?;
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
        let exclude = git.join("info/exclude");
        let missing = || std::io::Error::other("missing lock");
        let rules = UpsertMarkedResult {
            changed: true,
            content: "rules\n".to_owned(),
        };
        let first = acquire_swarm_rules_lock(&cache).ok_or_else(missing)?;
        let result = commit_swarm_rules_sync(
            first,
            &cache,
            &root.join("GEMINI.md"),
            None,
            &rules,
            Some(&(git, "GEMINI.md".to_owned())),
            || {
                let other = root.join("other");
                let saved = fs::remove_dir_all(&cache).is_ok()
                    && fs::create_dir(&other).is_ok()
                    && acquire_swarm_rules_lock(&cache).is_some_and(|second| {
                        let path = other.join("GEMINI.md");
                        commit_swarm_rules_sync(second, &cache, &path, None, &rules, None, || true)
                            .is_ok()
                    })
                    && fs::write(&exclude, [0xff]).is_ok();
                assert!(saved, "the second session did not save");
                false
            },
        );
        assert!(result.is_err());
        let entries = load_state(&cache.join(SWARM_RULES_STATE_FILENAME))
            .map_err(|()| std::io::Error::other("unreadable state"))?
            .entries;
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_exclude_only());
        assert_eq!(entries[0].exclude_entry.as_deref(), Some("/GEMINI.md"));
        assert!(entries[1].file_path.ends_with("other/GEMINI.md"));
        Ok(())
    }

    /// Someone deletes only the lock file during a sync, and an editor writes the managed block.
    #[cfg(unix)]
    #[test]
    fn swarm_rules_deleted_lock_file_lets_no_other_session_in() -> std::io::Result<()> {
        use crate::utils::swarm_rules::render_workspace_swarm_rules_block;

        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let cache = root.join("cache");
        let git = root.join(".git");
        fs::create_dir(&git)?;
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
        let rules = UpsertMarkedResult {
            changed: true,
            content: render_workspace_swarm_rules_block("main-cli"),
        };
        let path = root.join("GEMINI.md");
        let lock = acquire_swarm_rules_lock(&cache)
            .ok_or_else(|| std::io::Error::other("missing lock"))?;
        let mut edit = Ok(());
        let mut second = None;
        let target = (git, "GEMINI.md".to_owned());
        let result =
            commit_swarm_rules_sync(lock, &cache, &path, None, &rules, Some(&target), || {
                edit = fs::write(&path, render_workspace_swarm_rules_block("editor-cli"))
                    .and_then(|()| fs::remove_file(cache.join("swarm-rules-state.lock")));
                second = Some(try_acquire_swarm_rules_lock(&cache));
                true
            });
        edit?;
        assert!(matches!(second, Some(Err(SwarmRulesLockError::Busy(_)))));
        assert!(result.is_err());
        let entries = load_state(&cache.join(SWARM_RULES_STATE_FILENAME))
            .map_err(|()| std::io::Error::other("unreadable state"))?
            .entries;
        // A cleanup deletes a file that an entry claims.
        assert_eq!(entries.len(), 1);
        assert!(entries[0].is_exclude_only());
        assert!(acquire_swarm_rules_lock(&cache).is_some(), "released");
        Ok(())
    }

    /// A session created the file, someone deleted it, and an editor writes a new one during the
    /// next sync.
    #[test]
    fn swarm_rules_rollback_does_not_claim_the_file_that_replaced_a_created_one()
    -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let cache = root.join("cache");
        let path = root.join("GEMINI.md");
        let missing = || std::io::Error::other("missing lock");
        let rules = UpsertMarkedResult {
            changed: true,
            content: "rules\n".to_owned(),
        };
        let created = || {
            load_state(&cache.join(SWARM_RULES_STATE_FILENAME))
                .map(|state| Vec::from_iter(state.entries.iter().map(|entry| entry.created_file)))
                .map_err(|()| std::io::Error::other("unreadable state"))
        };
        let lock = acquire_swarm_rules_lock(&cache).ok_or_else(missing)?;
        let first = commit_swarm_rules_sync(lock, &cache, &path, None, &rules, None, || true);
        assert!(first.is_ok());
        assert_eq!(created()?, [true]);

        fs::remove_file(&path)?;
        let lock = acquire_swarm_rules_lock(&cache).ok_or_else(missing)?;
        let second = commit_swarm_rules_sync(lock, &cache, &path, None, &rules, None, || {
            fs::write(&path, "editor").is_ok()
        });
        assert!(second.is_err());
        assert_eq!(fs::read_to_string(&path)?, "editor");
        assert_eq!(created()?, [false]);

        // The same when the sync stops before it changes anything.
        fs::remove_file(&path)?;
        let lock = acquire_swarm_rules_lock(&cache).ok_or_else(missing)?;
        let third = commit_swarm_rules_sync(lock, &cache, &path, None, &rules, None, || true);
        assert!(third.is_ok());
        assert_eq!(created()?, [true]);
        fs::remove_file(&path)?;
        let git = root.join(".git");
        fs::create_dir_all(git.join("info"))?;
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
        let busy = lock_git_exclude(&git.join("info/exclude")).ok_or_else(missing)?;
        let target = (git, "GEMINI.md".to_owned());
        let lock = acquire_swarm_rules_lock(&cache).ok_or_else(missing)?;
        let fourth =
            commit_swarm_rules_sync(lock, &cache, &path, None, &rules, Some(&target), || true);
        assert!(fourth.is_err());
        assert_eq!(created()?, [false]);
        drop(busy);
        Ok(())
    }

    /// The same, with the exclusion that the first session left. The next sync writes nothing,
    /// because of the editor or because the user turns the rules off.
    #[test]
    fn swarm_rules_rollback_shows_the_file_that_replaced_a_created_one() -> std::io::Result<()> {
        // `is_line_lost`: something removed the line too, so the sync adds it and rolls it back.
        for (is_early, is_enabled, is_line_lost) in [
            (false, true, false),
            (false, false, false),
            (true, false, false),
            (false, true, true),
            (false, false, true),
        ] {
            let tmp = tempfile::tempdir()?;
            let root = fs::canonicalize(tmp.path())?;
            let cache = root.join("cache");
            let git = root.join(".git");
            fs::create_dir(&git)?;
            fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
            let path = root.join("GEMINI.md");
            let exclude = git.join("info/exclude");
            let target = (git, "GEMINI.md".to_owned());
            let rules = UpsertMarkedResult {
                changed: true,
                content: "rules\n".to_owned(),
            };
            let sync = |previous, still_enabled: &dyn Fn() -> bool| {
                let lock = acquire_swarm_rules_lock(&cache).ok_or(())?;
                let target = Some(&target);
                commit_swarm_rules_sync(
                    lock,
                    &cache,
                    &path,
                    previous,
                    &rules,
                    target,
                    still_enabled,
                )
            };
            assert!(sync(None, &|| true).is_ok());
            assert!(fs::read_to_string(&exclude)?.contains("/GEMINI.md"));
            fs::remove_file(&path)?;
            if is_line_lost {
                fs::remove_file(&exclude)?;
            }
            if is_early {
                fs::write(&path, "editor")?;
            }
            let _ = sync(is_early.then_some("editor"), &|| {
                fs::write(&path, "editor").is_ok() && is_enabled
            });
            let case = format!("early {is_early}, enabled {is_enabled}, lost {is_line_lost}");
            assert_eq!(fs::read_to_string(&path)?, "editor", "{case}");
            assert!(
                !fs::read_to_string(&exclude)?.contains("/GEMINI.md"),
                "{case}"
            );
            let state = load_state(&cache.join(SWARM_RULES_STATE_FILENAME))
                .map_err(|()| std::io::Error::other("unreadable state"))?;
            assert_eq!(state.entries.len(), 1, "{case}");
            assert_eq!(state.entries[0].exclude_entry, None, "{case}");
            assert!(!state.entries[0].created_file, "{case}");
        }
        Ok(())
    }

    #[test]
    fn swarm_rules_editor_block_keeps_only_exclusion_at_capacity() -> std::io::Result<()> {
        check_editor_conflict(false)
    }

    #[test]
    fn swarm_rules_failed_exclusion_rollback_does_not_claim_editor_file() -> std::io::Result<()> {
        check_editor_conflict(true)
    }

    fn check_editor_conflict(fail_removal: bool) -> std::io::Result<()> {
        use crate::utils::swarm_rules::render_workspace_swarm_rules_block;

        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let cache = root.join("cache");
        let git = root.join(".git");
        fs::create_dir(&git)?;
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
        let guard = acquire_swarm_rules_lock(&cache)
            .ok_or_else(|| std::io::Error::other("missing lock"))?;
        let state_path = cache.join(SWARM_RULES_STATE_FILENAME);
        let path = root.join("GEMINI.md");
        let target = (git.clone(), "GEMINI.md".to_owned());
        let exclude = git.join("info/exclude");
        let note = if fail_removal {
            "user note".to_owned()
        } else {
            render_workspace_swarm_rules_block("editor-cli")
        };
        let mut prior = Vec::new();
        if !fail_removal {
            // Only one slot in the full state is available, from a missing workspace.
            let mut state = SwarmRulesStateFile {
                version: 1,
                entries: Vec::new(),
            };
            for i in 0..SWARM_RULES_MAX_TRACKED {
                let dir = root.join(format!("workspace-{i}"));
                if i > 0 {
                    fs::create_dir(&dir)?;
                }
                state.entries.push(SwarmRulesTrackedEntry {
                    workspace_dir: dir.to_string_lossy().into_owned(),
                    file_path: dir.join("GEMINI.md").to_string_lossy().into_owned(),
                    created_file: true,
                    user_file: false,
                    exclude_path: None,
                    exclude_entry: None,
                    updated_at: "2026-01-01T00:00:00Z".into(),
                });
            }
            save_state(&state_path, &state).map_err(|()| std::io::Error::other("seed state"))?;
            prior = state.entries.split_off(1);
        }
        let upserted = UpsertMarkedResult {
            changed: true,
            content: render_workspace_swarm_rules_block("main-cli"),
        };
        let mut original = Vec::new();
        let mut edit = Ok(());
        let result =
            commit_swarm_rules_sync(guard, &cache, &path, None, &upserted, Some(&target), || {
                edit = fs::write(&path, &note).and_then(|()| {
                    original = fs::read(&exclude)?;
                    if fail_removal {
                        fs::write(&exclude, [0xff])?;
                    }
                    Ok(())
                });
                true
            });
        edit?;
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&path)?, note);
        if fail_removal {
            fs::write(&exclude, original)?;
        }
        assert!(fs::read_to_string(&exclude)?.contains("/GEMINI.md"));
        let saved = load_state(&state_path).map_err(|()| std::io::Error::other("read state"))?;
        assert_eq!(saved.entries.len(), prior.len() + 1);
        let pending = saved
            .entries
            .iter()
            .find(|e| e.is_exclude_only())
            .ok_or_else(|| std::io::Error::other("missing exclusion-only retry"))?;
        assert!(!pending.created_file);
        assert_eq!(
            pending.exclude_path.as_deref().map(Path::new),
            Some(exclude.as_path())
        );
        assert_eq!(pending.exclude_entry.as_deref(), Some("/GEMINI.md"));
        fs::remove_file(&path)?;
        assert_eq!(
            prune_stale_tracked_entries_sync(saved.entries, None, SWARM_RULES_MAX_TRACKED),
            prior
        );
        assert!(!fs::read_to_string(&exclude)?.contains("/GEMINI.md"));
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

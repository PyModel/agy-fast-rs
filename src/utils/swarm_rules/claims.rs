//! What the state says that agy-fast made: the rules file and its Git exclusion. A claim ends when
//! the file at that path is not from agy-fast anymore.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::git::{
    exclude_target, find_managed_exclude_entry, has_other_worktree_using_exclude_entry,
    lock_git_exclude, managed_exclude_entry, remove_git_info_exclude_entry_sync,
    resolve_git_repo_info_sync,
};
use super::state::{StateTurn, SwarmRulesLock, changed_exclusion};
use super::{
    ExcludeEntryResult, SWARM_RULES_END_MARKER, SWARM_RULES_START_MARKER, SwarmRulesStateFile,
    find_marked_span, path_compare_key, strip_rules_blocks,
};
use crate::phase2::installer::agy_cli::spawn_and_capture;
use crate::utils::exec_utils::with_non_interactive_git_env;
use crate::utils::fs_utils::{
    HARDENED_GIT_CONFIG_ARGS, read_regular_file_nofollow_bounded, relative_path, to_posix_path,
};
use crate::utils::session_workspace::canonicalize_dir_sync;

pub(super) fn has_rules_block(text: &str) -> bool {
    find_marked_span(text, SWARM_RULES_START_MARKER, SWARM_RULES_END_MARKER).is_some()
}

/// Whether `text` has a block and nothing of a user.
pub(super) fn is_only_rules_block(text: &str) -> bool {
    let stripped = strip_rules_blocks(text);
    stripped.removed && stripped.is_empty
}

/// The managed exclusion that covers `file` now. A record does not always name it, because another
/// worktree or another home can add the line after the last session of the record.
pub(crate) fn managed_exclusion_of(file: &Path) -> Option<ExcludeEntryResult> {
    let dir = canonicalize_dir_sync(file.parent()?);
    let info = resolve_git_repo_info_sync(&dir)?;
    let rel = relative_path(&info.repo_root, &dir.join(file.file_name()?));
    let target = exclude_target(&info.git_common_dir, &to_posix_path(&rel));
    managed_exclude_entry(&target).then_some(target)
}

/// Whether the managed exclusion hides a file at `path` that the user made, and no other worktree
/// needs it. The caller knows that the file there is not from agy-fast.
pub(super) fn hides_user_file(target: &ExcludeEntryResult, path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
        && managed_exclude_entry(target)
        && !has_other_worktree_using_exclude_entry(target, path)
}

/// Drops an exclusion that is no longer in the repository. Another home can add the same line
/// later, and a cleanup of this state must not remove that one. Returns whether `state` changed.
pub(super) fn forget_exclusion(
    state: &mut SwarmRulesStateFile,
    target: &ExcludeEntryResult,
) -> bool {
    let mut has_changed = false;
    for record in &mut state.entries {
        if record.exclude_path.is_some()
            && record.exclude_entry.is_some()
            && !changed_exclusion(record, Some(target))
        {
            record.exclude_path = None;
            record.exclude_entry = None;
            has_changed = true;
        }
    }
    state
        .entries
        .retain(|record| !record.file_path.is_empty() || record.exclude_path.is_some());
    has_changed
}

/// [`forget_exclusion`] for a line that another home, or the user, removed.
pub(super) fn forget_lost_exclusion(
    state: &mut SwarmRulesStateFile,
    target: &ExcludeEntryResult,
) -> bool {
    find_managed_exclude_entry(target) == Some(false) && forget_exclusion(state, target)
}

/// Drops the claim that agy-fast created the file at `gemini_path`, and saves that at once,
/// because the sync can still end without a change.
///
/// The file that an earlier session created is gone when this one finds none, or one without the
/// managed block. The next file there is the file of an editor, and a cleanup must not delete it.
pub(super) fn release_created_file(
    turn: &StateTurn,
    state: &mut SwarmRulesStateFile,
    gemini_path: &Path,
) -> Result<(), ()> {
    let key = path_compare_key(&gemini_path.to_string_lossy());
    let mut has_old_claim = false;
    for record in &mut state.entries {
        if record.created_file && path_compare_key(&record.file_path) == key {
            record.created_file = false;
            has_old_claim = true;
        }
    }
    if has_old_claim {
        turn.save(state)?;
    }
    Ok(())
}

/// [`release_created_file`] for a sync that cannot change the workspace.
pub(super) fn forget_created_file(
    lock: SwarmRulesLock,
    cache_dir: &Path,
    gemini_path: &Path,
) -> Result<(), ()> {
    let (turn, mut state) = StateTurn::start(lock, cache_dir)?;
    release_created_file(&turn, &mut state, gemini_path)
}

/// Whether what is at `path` cannot be the file of agy-fast: no regular file, or no managed block.
pub(super) fn is_file_of_user(path: &Path) -> bool {
    const MAX_BYTES: u64 = 64 * 1024 * 1024;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return true;
    }
    let find = |raw: &[u8], marker: &str| memchr::memmem::find(raw, marker.as_bytes());
    read_regular_file_nofollow_bounded(path, MAX_BYTES, false).is_ok_and(|raw| {
        find(&raw, SWARM_RULES_START_MARKER)
            .and_then(|start| find(&raw[start..], SWARM_RULES_END_MARKER))
            .is_none()
    })
}

/// Whether Git tracks `file` in the worktree at `root`. An exclusion does nothing for such a file.
/// An unclear answer is `false`, because the exclusion then stays.
pub(super) fn is_in_index(root: &Path, file: &Path) -> bool {
    let Ok(rel) = file.strip_prefix(root) else {
        return false;
    };
    // Git finds a tracked `gemini.md` for `GEMINI.md` where both names are the same file.
    let is_case_folded = cfg!(any(target_os = "windows", target_os = "macos"));
    let mut pathspec = OsString::from(if is_case_folded {
        ":(top,literal,icase)"
    } else {
        ":(top,literal)"
    });
    pathspec.push(to_posix_path(rel));
    // A Git hook of another repository can set the variables of Git, such as `GIT_DIR`.
    let env = with_non_interactive_git_env(None)
        .into_iter()
        .filter(|(key, _)| !key.to_ascii_uppercase().starts_with("GIT_"));
    let mut git = Command::new("git");
    git.args(HARDENED_GIT_CONFIG_ARGS)
        .arg("-C")
        .arg(root)
        .args(["ls-files", "--error-unmatch", "--"])
        .arg(pathspec)
        .env_clear()
        .envs(env)
        .env("GIT_TERMINAL_PROMPT", "0");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        git.creation_flags(CREATE_NO_WINDOW);
    }
    spawn_and_capture(&mut git, None, Duration::from_secs(10), "git")
        .is_ok_and(|out| out.status.success())
}

/// Whether `path` is a link to a file that has the managed block, or that cannot be read. The user
/// can move the created file and link to it, and the record is what lets a cleanup name that file.
fn is_link_to_rules_block(path: &Path) -> bool {
    if !std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return false;
    }
    match std::fs::canonicalize(path) {
        Ok(real) => !is_file_of_user(&real),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Ends the tracking of a rules file that the user replaced with one that agy-fast does not edit,
/// such as a link or a large file, and removes the exclusion that would hide it.
pub(super) fn release_replaced_file(
    lock: SwarmRulesLock,
    cache_dir: &Path,
    gemini_path: &Path,
    git_target: Option<&(PathBuf, String)>,
) -> Result<(), ()> {
    let (turn, mut state) = StateTurn::start(lock, cache_dir)?;
    let key = path_compare_key(&gemini_path.to_string_lossy());
    let is_tracked = state
        .entries
        .iter()
        .any(|record| path_compare_key(&record.file_path) == key);
    if !is_tracked || !is_file_of_user(gemini_path) {
        return Ok(());
    }
    release_created_file(&turn, &mut state, gemini_path)?;
    if let Some((dir, rel)) = git_target {
        let target = exclude_target(dir, rel);
        if !forget_lost_exclusion(&mut state, &target) && managed_exclude_entry(&target) {
            let _guard = lock_git_exclude(&target.exclude_path).ok_or(())?;
            if hides_user_file(&target, gemini_path) {
                if !remove_git_info_exclude_entry_sync(&target) {
                    return Err(());
                }
                forget_exclusion(&mut state, &target);
            }
        }
    }
    // Without an exclusion or a block, nothing of agy-fast is left at this path.
    if !is_link_to_rules_block(gemini_path) {
        state.entries.retain(|record| {
            record.exclude_path.is_some() || path_compare_key(&record.file_path) != key
        });
    }
    turn.save(&state)
}

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use tempfile::Builder as TempFileBuilder;

use crate::utils::exec_utils::{ExecOptions, exec_binary_async, with_non_interactive_git_env};
use crate::utils::fs_utils::{
    HARDENED_GIT_CONFIG_ARGS, read_regular_file_nofollow_bounded, resolve_path,
};
use crate::utils::session_workspace::canonicalize_dir_sync;

use super::claims::{is_file_of_user, is_in_index};
use super::{
    ExcludeEntryResult, GIT_CHECK_TIMEOUT_MS, GITDIR_RE, SWARM_RULES_EXCLUDE_END,
    SWARM_RULES_EXCLUDE_START, SWARM_RULES_GIT_META_MAX_BYTES, SWARM_RULES_TARGET_MAX_BYTES,
    SwarmRulesTrackedEntry, find_marked_span, has_unsafe_control_chars, is_invalid_optional_entry,
    is_real_dir, is_valid_git_head, path_compare_key, strip_marked_block, upsert_marked_block,
};

pub(super) struct GitRepoInfo {
    pub(super) repo_root: PathBuf,
    pub(super) git_common_dir: PathBuf,
    /// Not a linked worktree.
    is_main_worktree: bool,
}

pub(super) fn resolve_git_repo_info_sync(workspace_dir: &Path) -> Option<GitRepoInfo> {
    // Avoid re-parsing an already-canonical path through string-based resolution, which
    // trims trailing whitespace from valid directory names and loses the repository.
    let mut current = if workspace_dir.is_absolute() {
        std::fs::canonicalize(workspace_dir).unwrap_or_else(|_| workspace_dir.to_path_buf())
    } else {
        canonicalize_dir_sync(workspace_dir)
    };
    for _ in 0..32 {
        let dot_git = current.join(".git");
        match std::fs::symlink_metadata(&dot_git) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return None;
                }
                let gd = if meta.is_dir() {
                    dot_git
                } else if meta.is_file() {
                    let bytes = read_regular_file_nofollow_bounded(
                        &dot_git,
                        SWARM_RULES_GIT_META_MAX_BYTES,
                        false,
                    )
                    .ok()?;
                    let raw = std::str::from_utf8(&bytes).ok()?;
                    let caps = GITDIR_RE.as_ref().and_then(|r| r.captures(raw.trim()))?;
                    let target = caps.get(1)?.as_str().trim();
                    if target.is_empty() || has_unsafe_control_chars(target) {
                        return None;
                    }
                    resolve_path(target, Some(&current))
                } else {
                    return None;
                };
                if !is_real_dir(&gd) || !is_valid_git_head(&gd) {
                    return None;
                }
                let mut common = gd.clone();
                let commondir_path = gd.join("commondir");
                match std::fs::symlink_metadata(&commondir_path) {
                    Ok(cm) => {
                        if cm.file_type().is_symlink() || !cm.is_file() {
                            return None;
                        }
                        let bytes = read_regular_file_nofollow_bounded(
                            &commondir_path,
                            SWARM_RULES_GIT_META_MAX_BYTES,
                            false,
                        )
                        .ok()?;
                        let common_raw = std::str::from_utf8(&bytes).ok()?;
                        let t = common_raw.trim();
                        if has_unsafe_control_chars(t) {
                            return None;
                        }
                        if !t.is_empty() {
                            common = resolve_path(t, Some(&gd));
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
                if common != gd && (!is_real_dir(&common) || !is_valid_git_head(&common)) {
                    return None;
                }
                // A bad exclude path must not bypass the index check. Validate it at use.
                return Some(GitRepoInfo {
                    is_main_worktree: common == gd,
                    repo_root: current,
                    git_common_dir: common,
                });
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent.to_path_buf();
    }
    None
}

pub(super) async fn resolve_git_repo_info(workspace_dir: &Path) -> Option<GitRepoInfo> {
    let ws = workspace_dir.to_path_buf();
    tokio::task::spawn_blocking(move || resolve_git_repo_info_sync(&ws))
        .await
        .ok()
        .flatten()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TrackedState {
    Tracked,
    Untracked,
    Unknown,
}

pub(super) async fn is_git_tracked_file(repo_root: &Path, rel_posix: &str) -> TrackedState {
    let opts = ExecOptions {
        cwd: Some(repo_root.to_path_buf()),
        timeout_ms: Some(GIT_CHECK_TIMEOUT_MS),
        max_output_bytes: Some(4096),
        env: Some(with_non_interactive_git_env(None)),
        cancel: None,
    };
    let mut args: Vec<String> = HARDENED_GIT_CONFIG_ARGS
        .iter()
        .map(|&s| s.to_owned())
        .collect();
    args.extend([
        "-C".to_owned(),
        repo_root.to_string_lossy().into_owned(),
        "ls-files".to_owned(),
        "--error-unmatch".to_owned(),
        "--".to_owned(),
        rel_posix.to_owned(),
    ]);
    let res = exec_binary_async("git", &args, &opts).await;
    if res.error.is_none() && !res.timed_out {
        if res.exit_code == Some(0) {
            return TrackedState::Tracked;
        }
        if res.exit_code == Some(1) {
            return TrackedState::Untracked;
        }
    }
    TrackedState::Unknown
}

fn stage_file(file_path: &Path, content: &str) -> std::io::Result<tempfile::NamedTempFile> {
    let dir = file_path.parent().unwrap_or_else(|| Path::new("."));
    let base = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let existing_perms = std::fs::symlink_metadata(file_path)
        .ok()
        .filter(|meta| !meta.file_type().is_symlink() && meta.is_file())
        .map(|meta| meta.permissions());
    let mut tmp = TempFileBuilder::new()
        .prefix(&format!(".{base}."))
        .suffix(".tmp")
        .tempfile_in(dir)?;
    tmp.write_all(content.as_bytes())?;
    if let Some(perms) = existing_perms {
        let _ = tmp.as_file().set_permissions(perms);
    }
    Ok(tmp)
}

pub(super) fn write_file_atomically_sync(file_path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = stage_file(file_path, content)?;
    tmp.persist(file_path).map(|_| ()).map_err(|e| e.error)
}

/// The state lock coordinates our own writers, but editors do not take that lock.
pub(super) fn write_rules_if_unchanged(
    path: &Path,
    previous: Option<&str>,
    content: &str,
) -> std::io::Result<()> {
    let tmp = stage_file(path, content)?;
    if let Some(previous) = previous {
        let current =
            read_regular_file_nofollow_bounded(path, super::ANTIGRAVITY_RULE_CAP_BYTES, false)?;
        if current != previous.as_bytes() {
            return Err(std::io::Error::other("workspace rules changed during sync"));
        }
        tmp.persist(path).map(|_| ()).map_err(|e| e.error)
    } else {
        tmp.persist_noclobber(path).map(|_| ()).map_err(|e| e.error)
    }
}

/// Why [`try_lock_git_exclude`] did not take the lock of a repository.
#[derive(Debug)]
pub(crate) enum GitExcludeLockError {
    /// The path is not `info/exclude` below a real Git directory.
    NotGitExclude,
    /// Another process holds the lock.
    Busy,
    /// The lock file at this path cannot be opened.
    Unusable(PathBuf, std::io::Error),
}

// Independent cache homes can publish into the same repository. Use a nonblocking
// repository lock inside the home lock, and leave the Git directory mode untouched.
pub(crate) fn try_lock_git_exclude(
    path: &Path,
) -> Result<crate::utils::fs_utils::HeldFileLock, GitExcludeLockError> {
    let git = path
        .parent()
        .filter(|info| {
            path.file_name() == Some(OsStr::new("exclude"))
                && info.file_name() == Some(OsStr::new("info"))
        })
        .and_then(Path::parent)
        .filter(|git| is_real_dir(git) && is_valid_git_head(git))
        .ok_or(GitExcludeLockError::NotGitExclude)?;
    let lock = git.join("agy-fast-swarm-rules.lock");
    match crate::utils::fs_utils::try_file_lock(&lock, true) {
        Ok(Some(held)) => Ok(held),
        Ok(None) => Err(GitExcludeLockError::Busy),
        Err(error) => Err(GitExcludeLockError::Unusable(lock, error)),
    }
}

pub(crate) fn lock_git_exclude(path: &Path) -> Option<crate::utils::fs_utils::HeldFileLock> {
    try_lock_git_exclude(path).ok()
}

pub(super) fn exclude_target(common_dir: &Path, rel: &str) -> ExcludeEntryResult {
    ExcludeEntryResult {
        exclude_path: common_dir.join("info/exclude"),
        entry: format!("/{}", rel.trim_start_matches('/')),
        added: false,
    }
}

/// Recover a missing registration without adding an exclusion for a user's own file.
pub(super) fn managed_exclude_entry(target: &ExcludeEntryResult) -> bool {
    find_managed_exclude_entry(target) == Some(true)
}

/// Whether the managed lines have the entry. `None` when the exclude file cannot be read.
pub(super) fn find_managed_exclude_entry(target: &ExcludeEntryResult) -> Option<bool> {
    let git_dir = target.exclude_path.parent().and_then(Path::parent)?;
    if is_missing_path(&target.exclude_path.to_string_lossy()) && is_valid_git_head(git_dir) {
        return Some(false);
    }
    if !is_safe_git_exclude_path(&target.exclude_path) {
        return None;
    }
    let raw = read_regular_file_nofollow_bounded(
        &target.exclude_path,
        SWARM_RULES_TARGET_MAX_BYTES,
        false,
    )
    .ok()?;
    let text = std::str::from_utf8(&raw).ok()?;
    let span = find_marked_span(text, SWARM_RULES_EXCLUDE_START, SWARM_RULES_EXCLUDE_END);
    Some(span.is_some_and(|(start, end)| {
        text[start..end]
            .lines()
            .any(|line| line.trim() == target.entry)
    }))
}

pub(super) fn ensure_git_info_exclude_entry_sync(
    git_common_dir: &Path,
    rel_posix_path: &str,
) -> Option<ExcludeEntryResult> {
    if has_unsafe_control_chars(rel_posix_path) {
        return None;
    }
    if !is_real_dir(git_common_dir) {
        return None;
    }
    let ExcludeEntryResult {
        exclude_path,
        entry,
        ..
    } = exclude_target(git_common_dir, rel_posix_path);
    let info_dir = git_common_dir.join("info");

    match std::fs::symlink_metadata(&info_dir) {
        Ok(info_meta) => {
            if info_meta.file_type().is_symlink() || !info_meta.is_dir() {
                return None;
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            match std::fs::create_dir(&info_dir) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(_) => return None,
            }
            if !is_real_dir(&info_dir) {
                return None;
            }
        }
        Err(_) => return None,
    }

    let existing = match std::fs::symlink_metadata(&exclude_path) {
        Ok(ex_meta) => {
            if ex_meta.file_type().is_symlink() || !ex_meta.is_file() {
                return None;
            }
            let bytes = read_regular_file_nofollow_bounded(
                &exclude_path,
                SWARM_RULES_TARGET_MAX_BYTES,
                false,
            )
            .ok()?;
            Some(String::from_utf8(bytes).ok()?)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(_) => return None,
    };

    if let Some(ref text) = existing {
        let lines: HashSet<&str> = text.lines().map(str::trim).collect();
        if lines.contains(entry.as_str()) {
            return Some(ExcludeEntryResult {
                exclude_path,
                entry,
                added: false,
            });
        }
    }

    let mut managed: Vec<String> = Vec::new();
    if let Some(ref text) = existing
        && let Some((start, end)) =
            find_marked_span(text, SWARM_RULES_EXCLUDE_START, SWARM_RULES_EXCLUDE_END)
    {
        let body = text
            .get(start + SWARM_RULES_EXCLUDE_START.len()..end - SWARM_RULES_EXCLUDE_END.len())
            .unwrap_or("");
        managed = body
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    if !managed.contains(&entry) {
        managed.push(entry.clone());
    }
    let mut block_lines = Vec::with_capacity(managed.len() + 2);
    block_lines.push(SWARM_RULES_EXCLUDE_START.to_owned());
    block_lines.extend(managed);
    block_lines.push(SWARM_RULES_EXCLUDE_END.to_owned());
    let block = block_lines.join("\n");

    let upserted = upsert_marked_block(
        existing.as_deref(),
        &block,
        SWARM_RULES_EXCLUDE_START,
        SWARM_RULES_EXCLUDE_END,
    );
    if upserted.changed {
        if !is_real_dir(&info_dir) || is_invalid_optional_entry(&exclude_path, false) {
            return None;
        }
        write_file_atomically_sync(&exclude_path, &upserted.content).ok()?;
    }
    Some(ExcludeEntryResult {
        exclude_path,
        entry,
        added: true,
    })
}

/// Removes one entry of the managed block, and the block with its last entry.
pub(crate) fn strip_exclude_entry(raw: &str, item: &str) -> (bool, String) {
    let span = find_marked_span(raw, SWARM_RULES_EXCLUDE_START, SWARM_RULES_EXCLUDE_END);
    let Some((si, end)) = span else {
        return (false, raw.to_string());
    };
    let body_start = si + SWARM_RULES_EXCLUDE_START.len();
    let ei = end - SWARM_RULES_EXCLUDE_END.len();
    let kept: Vec<&str> = raw[body_start..ei]
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && t != item
        })
        .collect();
    if kept.is_empty() {
        let r = strip_marked_block(raw, SWARM_RULES_EXCLUDE_START, SWARM_RULES_EXCLUDE_END);
        return (r.removed, r.content);
    }
    let updated = format!(
        "{}{}\n{}\n{}{}",
        &raw[..si],
        SWARM_RULES_EXCLUDE_START,
        kept.join("\n"),
        SWARM_RULES_EXCLUDE_END,
        &raw[ei + SWARM_RULES_EXCLUDE_END.len()..]
    );
    (updated != raw, updated)
}

pub(crate) fn is_safe_git_exclude_path(exclude_path: &Path) -> bool {
    if exclude_path.file_name() != Some(OsStr::new("exclude")) {
        return false;
    }
    let Some(info_dir) = exclude_path.parent() else {
        return false;
    };
    if info_dir.file_name() != Some(OsStr::new("info")) || !is_real_dir(info_dir) {
        return false;
    }
    let Some(git_common_dir) = info_dir.parent() else {
        return false;
    };
    if !is_real_dir(git_common_dir) || !is_valid_git_head(git_common_dir) {
        return false;
    }
    std::fs::symlink_metadata(exclude_path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
}

/// Returns false if cleanup must retry this entry.
pub(super) fn remove_git_info_exclude_entry_sync(added: &ExcludeEntryResult) -> bool {
    if !is_safe_git_exclude_path(&added.exclude_path) {
        return !path_present_or_unreadable(&added.exclude_path);
    }
    let Ok(bytes) = read_regular_file_nofollow_bounded(
        &added.exclude_path,
        SWARM_RULES_TARGET_MAX_BYTES,
        false,
    ) else {
        return false;
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return false;
    };
    let (changed, next) = strip_exclude_entry(&text, &added.entry);
    !changed
        || (is_safe_git_exclude_path(&added.exclude_path)
            && write_file_atomically_sync(&added.exclude_path, &next).is_ok())
}

fn is_missing_path(path: &str) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

fn path_present_or_unreadable(path: &Path) -> bool {
    !std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

enum MainWorktree {
    At(PathBuf),
    /// A bare repository.
    None,
    Unknown,
}

/// Where the main worktree of a Git folder is. A folder named `.git` sits in it. A separate
/// Git folder, as `git init --separate-git-dir` makes, names it in `core.worktree`.
fn main_worktree_of(git_common_dir: &Path) -> MainWorktree {
    if git_common_dir.file_name() == Some(OsStr::new(".git")) {
        return git_common_dir
            .parent()
            .map_or(MainWorktree::Unknown, |root| MainWorktree::At(root.into()));
    }
    let Some(config) = read_regular_file_nofollow_bounded(
        &git_common_dir.join("config"),
        SWARM_RULES_GIT_META_MAX_BYTES,
        false,
    )
    .ok()
    .and_then(|bytes| String::from_utf8(bytes).ok()) else {
        return MainWorktree::Unknown;
    };
    let mut in_core = false;
    let mut found = MainWorktree::Unknown;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            in_core = line.eq_ignore_ascii_case("[core]");
        } else if in_core && let Some((key, value)) = line.split_once('=') {
            let value = value.trim().trim_matches('"');
            match key.trim().to_ascii_lowercase().as_str() {
                "worktree" if !value.is_empty() && !has_unsafe_control_chars(value) => {
                    return MainWorktree::At(resolve_path(value, Some(git_common_dir)));
                }
                "bare" if value.eq_ignore_ascii_case("true") => found = MainWorktree::None,
                _ => {}
            }
        }
    }
    found
}

/// Whether the exclusion hides `file`, in the worktree at `root`, for agy-fast: the file has the
/// managed block and Git does not track it. The line may not hide a file of the user.
fn needs_exclusion(root: &Path, file: &Path) -> bool {
    path_present_or_unreadable(file) && !is_file_of_user(file) && !is_in_index(root, file)
}

pub(crate) fn has_live_worktree_using_exclude_entry(exclude_path: &Path, entry: &str) -> bool {
    has_worktree_file(exclude_path, entry, None, needs_exclusion)
}

/// The root of the main worktree, if `file` is in it. The Git folder does not always name it, for
/// example after `git init --separate-git-dir`.
fn main_worktree_with(file: &Path) -> Option<PathBuf> {
    resolve_git_repo_info_sync(file.parent()?)
        .filter(|info| info.is_main_worktree)
        .map(|info| info.repo_root)
}

/// Whether another worktree than the one of `own_file` needs the exclusion.
pub(super) fn has_other_worktree_using_exclude_entry(
    target: &ExcludeEntryResult,
    own_file: &Path,
) -> bool {
    let main = main_worktree_with(own_file);
    is_needed_elsewhere(&target.exclude_path, &target.entry, own_file, main)
}

/// The same after the cleanup of `file`. The record of the other file, of this Gemini home or of
/// another one, then removes the line. Without a known main worktree, only the linked ones count.
pub(crate) fn is_needed_after_cleanup(exclude_path: &Path, entry: &str, file: &Path) -> bool {
    let main = main_worktree_with(file).or_else(|| file.parent().map(Path::to_path_buf));
    is_needed_elsewhere(exclude_path, entry, file, main)
}

/// A worktree on a volume that is away counts, because its file comes back with the volume. Its root
/// is then missing, or an empty mount point without `.git`.
fn is_needed_elsewhere(
    exclude_path: &Path,
    entry: &str,
    own_file: &Path,
    main: Option<PathBuf>,
) -> bool {
    let own = path_compare_key(&own_file.to_string_lossy());
    has_worktree_file(exclude_path, entry, main, |root, file| {
        path_compare_key(&file.to_string_lossy()) != own
            && (needs_exclusion(root, file)
                || (!path_present_or_unreadable(&root.join(".git"))
                    && (path_present_or_unreadable(root) || !is_deleted_dir(root))))
    })
}

/// Whether `needs_entry` is true for the root of a worktree and the path of `entry` in it.
/// Anything unclear counts as a need. `main_if_unknown` is the main worktree for a Git folder that
/// does not name it.
fn has_worktree_file(
    exclude_path: &Path,
    entry: &str,
    main_if_unknown: Option<PathBuf>,
    needs_entry: impl Fn(&Path, &Path) -> bool,
) -> bool {
    const MAX_WORKTREE_SCAN: usize = 256;
    let Some(info_dir) = exclude_path.parent() else {
        return false;
    };
    if info_dir.file_name() != Some(OsStr::new("info")) {
        return false;
    }
    let Some(git_common_dir) = info_dir.parent() else {
        return false;
    };
    if !is_real_dir(git_common_dir) || !is_valid_git_head(git_common_dir) {
        return false;
    }
    let rel = entry.trim().trim_start_matches('/');
    if rel.is_empty()
        || has_unsafe_control_chars(rel)
        || Path::new(rel)
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return true;
    }
    let is_used = |root: &Path| needs_entry(root, &root.join(rel));
    let main_root = match main_worktree_of(git_common_dir) {
        MainWorktree::At(root) => Some(root),
        MainWorktree::None => None,
        MainWorktree::Unknown => {
            // Without a root, the line may still cover a file in it.
            let Some(root) = main_if_unknown else {
                return true;
            };
            Some(root)
        }
    };
    if main_root.is_some_and(|root| is_used(&root)) {
        return true;
    }
    let worktrees_dir = git_common_dir.join("worktrees");
    match std::fs::symlink_metadata(&worktrees_dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return false,
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
        _ => return true,
    }
    let Ok(read_dir) = std::fs::read_dir(&worktrees_dir) else {
        return true;
    };
    for (idx, wt_res) in read_dir.enumerate() {
        if idx >= MAX_WORKTREE_SCAN {
            return true;
        }
        let Ok(wt) = wt_res else {
            return true;
        };
        let gitdir_file = wt.path().join("gitdir");
        let bytes = match read_regular_file_nofollow_bounded(
            &gitdir_file,
            SWARM_RULES_GIT_META_MAX_BYTES,
            false,
        ) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => return true,
        };
        let Ok(raw) = std::str::from_utf8(&bytes) else {
            return true;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || has_unsafe_control_chars(trimmed) {
            return true;
        }
        let gitdir_path = resolve_path(trimmed, Some(&wt.path()));
        let Some(wt_root) = gitdir_path.parent() else {
            return true;
        };
        if is_used(wt_root) {
            return true;
        }
    }
    false
}

/// What the disk says about the workspace of a tracked entry.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Workspace {
    /// The folder or its rules file is there, or cannot be inspected.
    Present,
    /// The folder is gone and its parent still holds something else: somebody deleted it.
    Deleted,
    /// The folder is gone together with its parent, or the parent is empty. A volume that is
    /// away looks like this, and the workspace comes back with it.
    Unreachable,
}

fn workspace_on_disk(entry: &SwarmRulesTrackedEntry) -> Workspace {
    if !(is_missing_path(&entry.workspace_dir) && is_missing_path(&entry.file_path)) {
        return Workspace::Present;
    }
    if is_deleted_dir(Path::new(&entry.workspace_dir)) {
        Workspace::Deleted
    } else {
        Workspace::Unreachable
    }
}

/// Whether the missing `dir` was deleted: its parent still holds something else.
fn is_deleted_dir(dir: &Path) -> bool {
    dir.parent()
        .and_then(|parent| std::fs::read_dir(parent).ok())
        .is_some_and(|mut listing| matches!(listing.next(), Some(Ok(_))))
}

/// Drops the tracked entries that have nothing left to clean, and removes any managed
/// `.git/info/exclude` lines that no surviving entry or `protected_exclude` still references.
///
/// An entry goes when its workspace was deleted, or when it only holds an exclusion that can
/// now be removed. An entry whose workspace is unreachable stays, because a missing folder is
/// no proof that its rules file is gone: only when more than `room` entries would remain do
/// the oldest unreachable ones, which are last in the list, make way for a new workspace.
pub(super) fn prune_stale_tracked_entries_sync(
    entries: Vec<SwarmRulesTrackedEntry>,
    protected_exclude: Option<(&str, &str)>,
    room: usize,
) -> Vec<SwarmRulesTrackedEntry> {
    let (mut surviving, dead): (Vec<_>, Vec<_>) = entries.into_iter().partition(|entry| {
        !entry.is_exclude_only() && workspace_on_disk(entry) != Workspace::Deleted
    });
    release_exclusions(dead, &mut surviving, protected_exclude);
    // Count after the release: a record whose exclusion could not be removed is back in the list.
    let mut excess = surviving.len().saturating_sub(room);
    if excess == 0 {
        return surviving;
    }
    let mut evicted = Vec::new();
    let mut kept = Vec::with_capacity(surviving.len());
    for entry in surviving.into_iter().rev() {
        if excess > 0
            && !entry.is_exclude_only()
            && workspace_on_disk(&entry) == Workspace::Unreachable
        {
            excess -= 1;
            evicted.push(entry);
        } else {
            kept.push(entry);
        }
    }
    kept.reverse();
    release_exclusions(evicted, &mut kept, protected_exclude);
    kept
}

/// Removes the exclusion of each dead entry that no surviving entry or `protected_exclude`
/// still references. A dead entry whose exclusion stays in place returns to `surviving`.
fn release_exclusions(
    dead: Vec<SwarmRulesTrackedEntry>,
    surviving: &mut Vec<SwarmRulesTrackedEntry>,
    protected_exclude: Option<(&str, &str)>,
) {
    if dead.is_empty() {
        return;
    }
    let mut kept_excludes: HashSet<(String, String)> = surviving
        .iter()
        .filter_map(|e| {
            let ep = e.exclude_path.as_deref()?;
            let ee = e.exclude_entry.as_deref()?.trim();
            (!ep.is_empty() && !ee.is_empty()).then(|| (path_compare_key(ep), ee.to_owned()))
        })
        .collect();
    if let Some((ep, ee)) = protected_exclude {
        let trimmed = ee.trim();
        if !ep.is_empty() && !trimmed.is_empty() {
            kept_excludes.insert((path_compare_key(ep), trimmed.to_owned()));
        }
    }
    for entry in dead {
        let (Some(ep), Some(ee)) = (
            entry.exclude_path.as_deref(),
            entry.exclude_entry.as_deref(),
        ) else {
            continue;
        };
        let trimmed = ee.trim();
        if ep.is_empty() || trimmed.is_empty() {
            continue;
        }
        let key = (path_compare_key(ep), trimmed.to_owned());
        if kept_excludes.insert(key) {
            let exclude_path = PathBuf::from(ep);
            if !path_present_or_unreadable(&exclude_path) {
                continue;
            }
            let guard = lock_git_exclude(&exclude_path);
            if guard.is_none()
                || has_live_worktree_using_exclude_entry(&exclude_path, trimmed)
                || !remove_git_info_exclude_entry_sync(&ExcludeEntryResult {
                    exclude_path,
                    entry: trimmed.to_owned(),
                    added: false,
                })
            {
                // Keep one owner for a later retry, including during transient read/write errors.
                surviving.push(entry);
            }
        }
    }
}

/// Ensures `rel_posix_path` is listed inside `<git_common_dir>/info/exclude`.
pub async fn ensure_git_info_exclude_entry(
    git_common_dir: &Path,
    rel_posix_path: &str,
) -> Option<ExcludeEntryResult> {
    let common = git_common_dir.to_path_buf();
    let rel = rel_posix_path.to_owned();
    tokio::task::spawn_blocking(move || {
        let _guard = lock_git_exclude(&common.join("info/exclude"))?;
        ensure_git_info_exclude_entry_sync(&common, &rel)
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_exclude_cleanup_keeps_one_retry_until_removal_succeeds() -> std::io::Result<()> {
        let repo = tempfile::tempdir()?;
        std::fs::write(repo.path().join("HEAD"), "ref: refs/heads/main\n")?;
        // This Git folder has no main worktree that the exclusion could cover.
        std::fs::write(repo.path().join("config"), "[core]\n\tbare = true\n")?;
        let added = ensure_git_info_exclude_entry_sync(repo.path(), "GEMINI.md")
            .ok_or_else(|| std::io::Error::other("no entry added"))?;
        let original = std::fs::read(&added.exclude_path)?;
        let gone = repo.path().join("gone");
        let entry = SwarmRulesTrackedEntry {
            workspace_dir: gone.to_string_lossy().into_owned(),
            file_path: gone.join("GEMINI.md").to_string_lossy().into_owned(),
            created_file: true,
            user_file: false,
            exclude_path: Some(added.exclude_path.to_string_lossy().into_owned()),
            exclude_entry: Some(added.entry),
            updated_at: "2026-01-01T00:00:00.000Z".into(),
        };
        std::fs::write(&added.exclude_path, [0xff])?;
        let pending =
            prune_stale_tracked_entries_sync(vec![entry.clone(), entry.clone()], None, usize::MAX);
        assert_eq!(pending, [entry]);
        assert_eq!(std::fs::read(&added.exclude_path)?, [0xff]);
        std::fs::write(&added.exclude_path, &original)?;
        let guard = lock_git_exclude(&added.exclude_path)
            .ok_or_else(|| std::io::Error::other("missing repository lock"))?;
        let retry = prune_stale_tracked_entries_sync(pending, None, usize::MAX);
        assert_eq!(retry.len(), 1);
        assert_eq!(std::fs::read(&added.exclude_path)?, original);
        drop(guard);
        assert_eq!(
            prune_stale_tracked_entries_sync(retry, None, usize::MAX).len(),
            0
        );
        assert_eq!(std::fs::read_to_string(&added.exclude_path)?, "");
        Ok(())
    }

    #[test]
    fn a_record_that_returns_for_a_retry_still_lets_an_unreachable_one_make_room()
    -> std::io::Result<()> {
        let repo = tempfile::tempdir()?;
        std::fs::write(repo.path().join("HEAD"), "ref: refs/heads/main\n")?;
        let added = ensure_git_info_exclude_entry_sync(repo.path(), "GEMINI.md")
            .ok_or_else(|| std::io::Error::other("no entry added"))?;
        // Its exclusion cannot be read, so this record of a deleted workspace has to stay.
        std::fs::write(&added.exclude_path, [0xff])?;
        let tracked = |dir: &Path, exclude: Option<&ExcludeEntryResult>| SwarmRulesTrackedEntry {
            workspace_dir: dir.to_string_lossy().into_owned(),
            file_path: dir.join("GEMINI.md").to_string_lossy().into_owned(),
            created_file: true,
            user_file: false,
            exclude_path: exclude.map(|e| e.exclude_path.to_string_lossy().into_owned()),
            exclude_entry: exclude.map(|e| e.entry.clone()),
            updated_at: "2026-01-01T00:00:00.000Z".into(),
        };
        let live = tracked(repo.path(), None);
        let away = tracked(&repo.path().join("away/project"), None);
        let retry = tracked(&repo.path().join("deleted"), Some(&added));

        let kept =
            prune_stale_tracked_entries_sync(vec![live.clone(), away, retry.clone()], None, 2);
        assert_eq!(kept, [live, retry]);
        Ok(())
    }

    #[test]
    fn a_separate_git_folder_still_guards_the_file_in_its_main_worktree() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let (git, main) = (tmp.path().join("metadata"), tmp.path().join("main"));
        std::fs::create_dir_all(git.join("info"))?;
        std::fs::create_dir(&main)?;
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
        let exclude = git.join("info/exclude");
        let config = |text: String| std::fs::write(git.join("config"), text);

        // `git init --separate-git-dir` records the worktree in the configuration.
        config(format!(
            "[core]\n\tbare = false\n\tworktree = {}\n",
            main.display()
        ))?;
        assert!(!has_live_worktree_using_exclude_entry(
            &exclude,
            "/GEMINI.md"
        ));
        let block = crate::utils::swarm_rules::render_workspace_swarm_rules_block("cli");
        std::fs::write(main.join("GEMINI.md"), block)?;
        assert!(has_live_worktree_using_exclude_entry(
            &exclude,
            "/GEMINI.md"
        ));
        // A bare repository has no main worktree.
        config("[core]\n\tbare = true\n".to_owned())?;
        assert!(!has_live_worktree_using_exclude_entry(
            &exclude,
            "/GEMINI.md"
        ));
        // Nothing says where the main worktree is: keep the exclusion.
        config("[core]\n\tbare = false\n".to_owned())?;
        assert!(has_live_worktree_using_exclude_entry(
            &exclude,
            "/GEMINI.md"
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn exclude_lock_refuses_a_linked_lock_file_and_a_folder_that_is_not_git() -> std::io::Result<()>
    {
        let repo = tempfile::tempdir()?;
        let exclude = repo.path().join("info/exclude");
        std::fs::create_dir(repo.path().join("info"))?;
        // No HEAD yet: this is not a Git directory, so nothing may be created in it.
        assert!(matches!(
            try_lock_git_exclude(&exclude),
            Err(GitExcludeLockError::NotGitExclude)
        ));
        assert!(!repo.path().join("agy-fast-swarm-rules.lock").exists());

        std::fs::write(repo.path().join("HEAD"), "ref: refs/heads/main\n")?;
        let outside = repo.path().join("outside");
        std::os::unix::fs::symlink(&outside, repo.path().join("agy-fast-swarm-rules.lock"))?;
        assert!(matches!(
            try_lock_git_exclude(&exclude),
            Err(GitExcludeLockError::Unusable(..))
        ));
        assert!(lock_git_exclude(&exclude).is_none());
        assert!(!outside.exists());
        Ok(())
    }

    #[test]
    fn a_changed_or_new_workspace_file_survives_a_stale_write() -> std::io::Result<()> {
        let repo = tempfile::tempdir()?;
        let path = repo.path().join("GEMINI.md");
        std::fs::write(&path, "new note")?;
        for snapshot in [Some("old note"), None] {
            assert!(write_rules_if_unchanged(&path, snapshot, "generated").is_err());
            assert_eq!(std::fs::read_to_string(&path)?, "new note");
        }
        Ok(())
    }

    #[test]
    fn a_removed_exclude_entry_leaves_the_other_lines() -> std::io::Result<()> {
        let repo = tempfile::tempdir()?;
        std::fs::write(repo.path().join("HEAD"), "ref: refs/heads/main\n")?;
        let info = repo.path().join("info");
        std::fs::create_dir(&info)?;
        let exclude = info.join("exclude");
        for before in ["", "*.log\n", "# mine\n/build\n"] {
            std::fs::write(&exclude, before)?;
            let added = ensure_git_info_exclude_entry_sync(repo.path(), "GEMINI.md")
                .filter(|res| res.added)
                .ok_or_else(|| std::io::Error::other("no entry added"))?;
            assert!(std::fs::read_to_string(&exclude)?.contains("/GEMINI.md"));
            remove_git_info_exclude_entry_sync(&added);
            assert_eq!(std::fs::read_to_string(&exclude)?, before);
        }
        Ok(())
    }

    #[test]
    fn a_removed_exclude_entry_leaves_the_other_managed_entries() -> std::io::Result<()> {
        let repo = tempfile::tempdir()?;
        std::fs::write(repo.path().join("HEAD"), "ref: refs/heads/main\n")?;
        let add = |path: &str| {
            ensure_git_info_exclude_entry_sync(repo.path(), path)
                .filter(|res| res.added)
                .ok_or_else(|| std::io::Error::other("no entry added"))
        };
        add("a/GEMINI.md")?;
        let second = add("b/GEMINI.md")?;
        remove_git_info_exclude_entry_sync(&second);
        let text = std::fs::read_to_string(&second.exclude_path)?;
        assert!(
            text.contains("/a/GEMINI.md") && !text.contains("/b/GEMINI.md"),
            "{text}"
        );
        Ok(())
    }
}

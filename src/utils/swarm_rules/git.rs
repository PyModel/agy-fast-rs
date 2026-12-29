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

use super::{
    ExcludeEntryResult, GIT_CHECK_TIMEOUT_MS, GITDIR_RE, SWARM_RULES_EXCLUDE_END,
    SWARM_RULES_EXCLUDE_START, SWARM_RULES_GIT_META_MAX_BYTES, SWARM_RULES_TARGET_MAX_BYTES,
    SwarmRulesTrackedEntry, find_marked_span, has_unsafe_control_chars, is_invalid_optional_entry,
    is_real_dir, is_valid_git_head, path_compare_key, strip_marked_block, upsert_marked_block,
};

pub(super) struct GitRepoInfo {
    pub(super) repo_root: PathBuf,
    pub(super) git_common_dir: PathBuf,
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
                let info_dir = common.join("info");
                if is_invalid_optional_entry(&info_dir, true) {
                    return None;
                }
                if is_real_dir(&info_dir)
                    && is_invalid_optional_entry(&info_dir.join("exclude"), false)
                {
                    return None;
                }
                return Some(GitRepoInfo {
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

pub(super) fn write_file_atomically_sync(file_path: &Path, content: &str) -> std::io::Result<()> {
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
    tmp.persist(file_path).map(|_| ()).map_err(|e| e.error)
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
    let entry = format!("/{}", rel_posix_path.trim_start_matches('/'));
    let info_dir = git_common_dir.join("info");
    let exclude_path = info_dir.join("exclude");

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
    let Some(si) = raw.find(SWARM_RULES_EXCLUDE_START) else {
        return (false, raw.to_string());
    };
    let body_start = si + SWARM_RULES_EXCLUDE_START.len();
    let Some(rel_ei) = raw[body_start..].find(SWARM_RULES_EXCLUDE_END) else {
        return (false, raw.to_string());
    };
    let ei = body_start + rel_ei;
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

fn is_safe_git_exclude_path(exclude_path: &Path) -> bool {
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

/// Takes back an entry that [`ensure_git_info_exclude_entry`] added.
pub(super) fn remove_git_info_exclude_entry_sync(added: &ExcludeEntryResult) {
    if !is_safe_git_exclude_path(&added.exclude_path) {
        return;
    }
    let Ok(bytes) = read_regular_file_nofollow_bounded(
        &added.exclude_path,
        SWARM_RULES_TARGET_MAX_BYTES,
        false,
    ) else {
        return;
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return;
    };
    let (changed, next) = strip_exclude_entry(&text, &added.entry);
    if changed && is_safe_git_exclude_path(&added.exclude_path) {
        // The entry is harmless, so a failure here needs no report.
        let _ = write_file_atomically_sync(&added.exclude_path, &next);
    }
}

fn is_missing_path(path: &str) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

fn path_present_or_unreadable(path: &Path) -> bool {
    !std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

fn has_live_worktree_using_exclude_entry(exclude_path: &Path, entry: &str) -> bool {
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
    if git_common_dir.file_name() == Some(OsStr::new(".git"))
        && let Some(main_root) = git_common_dir.parent()
        && path_present_or_unreadable(&main_root.join(rel))
    {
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
        if path_present_or_unreadable(&wt_root.join(rel)) {
            return true;
        }
    }
    false
}

/// Drops tracked entries whose workspace directory and rules file are both missing (`NotFound`)
/// and removes any managed `.git/info/exclude` lines that no surviving entry or
/// `protected_exclude` still references.
pub(super) fn prune_stale_tracked_entries_sync(
    entries: Vec<SwarmRulesTrackedEntry>,
    protected_exclude: Option<(&str, &str)>,
) -> Vec<SwarmRulesTrackedEntry> {
    let mut surviving = Vec::with_capacity(entries.len());
    let mut dead = Vec::new();
    for entry in entries {
        if is_missing_path(&entry.workspace_dir) && is_missing_path(&entry.file_path) {
            dead.push(entry);
        } else {
            surviving.push(entry);
        }
    }
    if dead.is_empty() {
        return surviving;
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
        let (Some(ep), Some(ee)) = (entry.exclude_path, entry.exclude_entry) else {
            continue;
        };
        let trimmed = ee.trim();
        if ep.is_empty() || trimmed.is_empty() {
            continue;
        }
        let key = (path_compare_key(&ep), trimmed.to_owned());
        if kept_excludes.insert(key) {
            let exclude_path = PathBuf::from(ep);
            if !has_live_worktree_using_exclude_entry(&exclude_path, trimmed) {
                remove_git_info_exclude_entry_sync(&ExcludeEntryResult {
                    exclude_path,
                    entry: trimmed.to_owned(),
                    added: false,
                });
            }
        }
    }
    surviving
}

/// Ensures `rel_posix_path` is listed inside `<git_common_dir>/info/exclude`.
pub async fn ensure_git_info_exclude_entry(
    git_common_dir: &Path,
    rel_posix_path: &str,
) -> Option<ExcludeEntryResult> {
    let common = git_common_dir.to_path_buf();
    let rel = rel_posix_path.to_owned();
    tokio::task::spawn_blocking(move || ensure_git_info_exclude_entry_sync(&common, &rel))
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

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

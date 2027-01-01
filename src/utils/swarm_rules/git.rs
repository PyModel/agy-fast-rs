//! The `.git/info/exclude` lines that hid the `GEMINI.md` files of earlier versions.

use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::phase2::installer::agy_cli::spawn_and_capture;
use crate::utils::exec_utils::with_non_interactive_git_env;
use crate::utils::fs_utils::{
    GITDIR_RE, HARDENED_GIT_CONFIG_ARGS, read_regular_file_nofollow_bounded, relative_path,
    resolve_path, to_posix_path,
};
use crate::utils::session_workspace::canonicalize_dir_sync;

use super::{
    ManagedExclusion, SWARM_RULES_END_MARKER, SWARM_RULES_EXCLUDE_END, SWARM_RULES_EXCLUDE_START,
    SWARM_RULES_GIT_META_MAX_BYTES, SWARM_RULES_START_MARKER, find_marked_span,
    has_unsafe_control_chars, is_real_dir, is_valid_git_head, path_compare_key, strip_marked_block,
};

struct GitRepoInfo {
    repo_root: PathBuf,
    git_common_dir: PathBuf,
    /// Not a linked worktree.
    is_main_worktree: bool,
}

fn resolve_git_repo_info_sync(workspace_dir: &Path) -> Option<GitRepoInfo> {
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

/// Whether the managed lines of the exclude file have the entry.
///
/// # Errors
///
/// Fails when the file cannot be read, or has managed lines that are not clear.
fn has_managed_line(target: &ManagedExclusion) -> std::io::Result<bool> {
    if !is_safe_git_exclude_path(&target.exclude_path) {
        return Ok(false);
    }
    let raw = read_regular_file_nofollow_bounded(
        &target.exclude_path,
        crate::phase2::installer::MAX_CONFIG_FILE_BYTES,
        false,
    );
    let raw = match raw {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        raw => raw?,
    };
    if memchr::memmem::find(&raw, SWARM_RULES_EXCLUDE_START.as_bytes()).is_none() {
        return Ok(false);
    }
    let text = std::str::from_utf8(&raw)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let span = find_marked_span(text, SWARM_RULES_EXCLUDE_START, SWARM_RULES_EXCLUDE_END);
    Ok(span.is_some_and(|(start, end)| {
        text[start..end]
            .lines()
            .any(|line| line.trim() == target.entry)
    }))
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

fn path_present_or_unreadable(path: &Path) -> bool {
    !std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

enum MainWorktree {
    At(PathBuf),
    /// A bare repository.
    None,
    Unknown,
}

/// Whether Git reads the value of a key in its configuration as true.
fn is_git_true(value: &str) -> bool {
    let value = value.split(['#', ';']).next().unwrap_or_default();
    let value = value.trim().trim_matches('"').to_ascii_lowercase();
    matches!(value.as_str(), "true" | "yes" | "on")
        || value.parse::<i64>().is_ok_and(|number| number != 0)
}

/// Where the main worktree of a Git folder is. A folder named `.git` sits in it. Another one can
/// name it in `core.worktree`, as the Git folder of a submodule does.
fn main_worktree_of(git_common_dir: &Path) -> MainWorktree {
    if git_common_dir.file_name() == Some(OsStr::new(".git")) {
        return git_common_dir
            .parent()
            .map_or(MainWorktree::Unknown, |root| MainWorktree::At(root.into()));
    }
    let (mut worktree, mut is_bare, mut has_second_file) = (None, false, false);
    // Git moves both keys to the second file when a worktree gets settings of its own, for example
    // with `git sparse-checkout`. A later value replaces an earlier one.
    for name in ["config", "config.worktree"] {
        if name == "config.worktree" && !has_second_file {
            break;
        }
        let raw = read_regular_file_nofollow_bounded(
            &git_common_dir.join(name),
            SWARM_RULES_GIT_META_MAX_BYTES,
            false,
        );
        let config = match raw {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            raw => raw.ok().and_then(|bytes| String::from_utf8(bytes).ok()),
        };
        let Some(config) = config else {
            return MainWorktree::Unknown;
        };
        let mut section = String::new();
        for line in config.lines().map(str::trim) {
            if line.starts_with('[') {
                section = line.to_ascii_lowercase();
            } else {
                // A key without a value is true.
                let (key, value) = line.split_once('=').unwrap_or((line, "true"));
                let value = value.trim().trim_matches('"');
                let is_true = is_git_true(value);
                match (section.as_str(), key.trim().to_ascii_lowercase().as_str()) {
                    ("[core]", "worktree")
                        if !value.is_empty() && !has_unsafe_control_chars(value) =>
                    {
                        worktree = Some(resolve_path(value, Some(git_common_dir)));
                    }
                    ("[core]", "bare") => is_bare = is_true,
                    ("[extensions]", "worktreeconfig") => has_second_file = is_true,
                    _ => {}
                }
            }
        }
    }
    match worktree {
        Some(root) => MainWorktree::At(root),
        None if is_bare => MainWorktree::None,
        None => MainWorktree::Unknown,
    }
}

/// How long a cleanup waits for Git: for each answer, and for all of them together.
#[derive(Clone, Copy)]
pub(crate) struct GitWait {
    each: Duration,
    until: Option<Instant>,
}

impl GitWait {
    pub(crate) const fn each(each: Duration) -> Self {
        Self { each, until: None }
    }

    /// Ends the wait after `total`, counted from now. Every later answer is unclear.
    pub(crate) fn within(self, total: Duration) -> Self {
        Self {
            until: Instant::now().checked_add(total),
            ..self
        }
    }

    fn left(self) -> Duration {
        self.until.map_or(self.each, |until| {
            self.each
                .min(until.saturating_duration_since(Instant::now()))
        })
    }
}

/// Whether a worktree still needs the exclusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExclusionNeed {
    No,
    Yes,
    /// Git or the Git folder does not say. The exclusion and its record have to stay.
    Unclear,
}

/// Whether the exclusion hides `file`, in the worktree at `root`, for agy-fast: the file has the
/// managed block and Git does not track it. The line may not hide a file of the user.
///
/// Version 0.18 added no exclusion for a worktree whose `.git` is a link, and no cleanup of a file in
/// it finds the line. So the line is never for that file.
fn need_of_file(root: &Path, file: &Path, git_wait: GitWait) -> ExclusionNeed {
    let is_linked_git = std::fs::symlink_metadata(root.join(".git"))
        .is_ok_and(|meta| meta.file_type().is_symlink());
    if is_linked_git || !path_present_or_unreadable(file) || is_file_of_user(file) {
        return ExclusionNeed::No;
    }
    match is_in_index(root, file, git_wait) {
        Some(true) => ExclusionNeed::No,
        Some(false) => ExclusionNeed::Yes,
        None => ExclusionNeed::Unclear,
    }
}

/// Whether the exclusion covers a file in a worktree. For `known_files`, see
/// [`main_worktree_with`].
pub(crate) fn exclusion_need(
    exclude_path: &Path,
    entry: &str,
    known_files: &[PathBuf],
    git_wait: GitWait,
) -> ExclusionNeed {
    need_of_worktrees(exclude_path, entry, known_files, |root, file| {
        need_of_file(root, file, git_wait)
    })
}

/// Whether another worktree needs the exclusion after the cleanup of `own`. The record of the other
/// file, of this Gemini home or of another one, then removes the line.
///
/// A worktree on a volume that is away counts, because its file comes back with the volume. Its root
/// is then missing, or an empty mount point without `.git`.
pub(crate) fn exclusion_need_after_cleanup(
    exclude_path: &Path,
    entry: &str,
    own: &Path,
    known_files: &[PathBuf],
    git_wait: GitWait,
) -> ExclusionNeed {
    let own = path_compare_key(&own.to_string_lossy());
    need_of_worktrees(exclude_path, entry, known_files, |root, file| {
        let is_away = || !path_present_or_unreadable(&root.join(".git")) && !is_deleted(root);
        if path_compare_key(&file.to_string_lossy()) == own {
            ExclusionNeed::No
        } else if is_away() {
            ExclusionNeed::Yes
        } else {
            need_of_file(root, file, git_wait)
        }
    })
}

/// The root of the main worktree of a Git folder, when one of `files` is in it. The Git folder does
/// not always name it, for example after `git init --separate-git-dir`.
fn main_worktree_with(files: &[PathBuf], git_common_dir: &Path) -> Option<PathBuf> {
    let git = std::fs::canonicalize(git_common_dir).ok()?;
    let is_git = |dir: &Path| std::fs::canonicalize(dir).is_ok_and(|dir| dir == git);
    files.iter().find_map(|file| {
        let mut dirs = file.parent()?.ancestors();
        let root = dirs.find(|dir| path_present_or_unreadable(&dir.join(".git")))?;
        // `.git` can also be a link to the Git folder, which agy-fast does not follow elsewhere.
        let is_main = is_git(&root.join(".git"))
            || resolve_git_repo_info_sync(root)
                .is_some_and(|info| info.is_main_worktree && is_git(&info.git_common_dir));
        is_main.then(|| root.to_path_buf())
    })
}

/// The first need that `need_of` finds for the root of a worktree and the path of `entry` in it.
fn need_of_worktrees(
    exclude_path: &Path,
    entry: &str,
    known_files: &[PathBuf],
    need_of: impl Fn(&Path, &Path) -> ExclusionNeed,
) -> ExclusionNeed {
    use ExclusionNeed::{No, Unclear};

    const MAX_WORKTREE_SCAN: usize = 256;
    let Some(info_dir) = exclude_path.parent() else {
        return No;
    };
    if info_dir.file_name() != Some(OsStr::new("info")) {
        return No;
    }
    let Some(git_common_dir) = info_dir.parent() else {
        return No;
    };
    if !is_real_dir(git_common_dir) || !is_valid_git_head(git_common_dir) {
        return No;
    }
    let rel = entry.trim().trim_start_matches('/');
    if rel.is_empty()
        || has_unsafe_control_chars(rel)
        || Path::new(rel)
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Unclear;
    }
    let need_in = |root: &Path| need_of(root, &root.join(rel));
    let (main_root, otherwise) = match main_worktree_of(git_common_dir) {
        MainWorktree::At(root) => (Some(root), No),
        MainWorktree::None => (None, No),
        MainWorktree::Unknown => match main_worktree_with(known_files, git_common_dir) {
            Some(root) => (Some(root), No),
            // The line may still cover a file in the main worktree.
            None => (None, Unclear),
        },
    };
    match main_root.map_or(No, |root| need_in(&root)) {
        No => {}
        need => return need,
    }
    let worktrees_dir = git_common_dir.join("worktrees");
    match std::fs::symlink_metadata(&worktrees_dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return otherwise,
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
        _ => return Unclear,
    }
    let Ok(read_dir) = std::fs::read_dir(&worktrees_dir) else {
        return Unclear;
    };
    for (idx, wt_res) in read_dir.enumerate() {
        if idx >= MAX_WORKTREE_SCAN {
            return Unclear;
        }
        let Ok(wt) = wt_res else {
            return Unclear;
        };
        let gitdir_file = wt.path().join("gitdir");
        let bytes = match read_regular_file_nofollow_bounded(
            &gitdir_file,
            SWARM_RULES_GIT_META_MAX_BYTES,
            false,
        ) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => return Unclear,
        };
        let Ok(raw) = std::str::from_utf8(&bytes) else {
            return Unclear;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || has_unsafe_control_chars(trimmed) {
            return Unclear;
        }
        let gitdir_path = resolve_path(trimmed, Some(&wt.path()));
        let Some(wt_root) = gitdir_path.parent() else {
            return Unclear;
        };
        match need_in(wt_root) {
            No => {}
            need => return need,
        }
    }
    otherwise
}

/// Whether `path` was deleted: it is missing, and its folder still holds something else. Without
/// that, the volume that holds `path` can be away.
pub(crate) fn is_deleted(path: &Path) -> bool {
    !path_present_or_unreadable(path)
        && path
            .parent()
            .and_then(|parent| std::fs::read_dir(parent).ok())
            .is_some_and(|mut listing| matches!(listing.next(), Some(Ok(_))))
}

/// The managed exclusion that covers `file` now. A record does not always name it, because another
/// worktree or another home can add the line after the last session of the record.
///
/// # Errors
///
/// Names the exclude file when it does not show whether the line is there.
pub(crate) fn managed_exclusion_of(
    file: &Path,
) -> Result<Option<ManagedExclusion>, (PathBuf, std::io::Error)> {
    let Some((parent, name)) = file.parent().zip(file.file_name()) else {
        return Ok(None);
    };
    let dir = canonicalize_dir_sync(parent);
    let Some(info) = resolve_git_repo_info_sync(&dir) else {
        return Ok(None);
    };
    let rel = relative_path(&info.repo_root, &dir.join(name));
    let target = ManagedExclusion {
        exclude_path: info.git_common_dir.join("info/exclude"),
        entry: format!("/{}", to_posix_path(&rel).trim_start_matches('/')),
    };
    match has_managed_line(&target) {
        Ok(is_there) => Ok(is_there.then_some(target)),
        Err(cause) => Err((target.exclude_path, cause)),
    }
}

/// Whether the repository around `file` tracks it. `None` when that is not clear, for example because
/// Git is missing, refuses the repository or takes too long.
pub(crate) fn is_tracked_by_git(file: &Path, git_wait: GitWait) -> Option<bool> {
    // Not `canonicalize_dir_sync`: it drops a space at the end, which is a valid part of a name.
    let dir = std::fs::canonicalize(file.parent()?).ok()?;
    let Some(info) = resolve_git_repo_info_sync(&dir) else {
        let has_git = |dir: &Path| path_present_or_unreadable(&dir.join(".git"));
        return (!dir.ancestors().any(has_git)).then_some(false);
    };
    is_in_index(&info.repo_root, &dir.join(file.file_name()?), git_wait)
}

/// Whether what is at `path` cannot be the file of agy-fast: no regular file, or no managed block.
fn is_file_of_user(path: &Path) -> bool {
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
/// `None` when Git gives no clear answer in time.
fn is_in_index(root: &Path, file: &Path, git_wait: GitWait) -> Option<bool> {
    let wait = git_wait.left();
    if wait.is_zero() {
        return None;
    }
    let rel = file.strip_prefix(root).ok()?;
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
    let out = spawn_and_capture(&mut git, None, wait, "git").ok()?;
    // 1 means that no tracked file matches. Any other failure says nothing about the file.
    match out.status.code() {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// Runs Git in `dir` without the Git settings of the developer, and says whether it succeeded.
#[cfg(test)]
pub(crate) fn run_git_in(dir: &Path, args: &[&str]) -> std::io::Result<bool> {
    let env = std::env::vars_os().filter(|(key, _)| {
        !key.to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
    });
    let mut git = Command::new("git");
    git.current_dir(dir).env_clear().envs(env).args(args);
    for home in ["HOME", "USERPROFILE", "XDG_CONFIG_HOME"] {
        git.env(home, dir);
    }
    Ok(git.env("GIT_CONFIG_NOSYSTEM", "1").status()?.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: GitWait = GitWait::each(Duration::from_secs(10));

    #[cfg(unix)]
    #[test]
    fn git_is_asked_about_a_folder_whose_name_ends_with_a_space() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        assert!(run_git_in(tmp.path(), &["init", "-q"])?);
        for dir in ["plugin", "plugin "] {
            std::fs::create_dir(tmp.path().join(dir))?;
            std::fs::write(tmp.path().join(dir).join("hooks.json"), "{}")?;
        }
        assert!(run_git_in(
            tmp.path(),
            &["add", "-f", "plugin /hooks.json"]
        )?);
        let is_tracked = |file: &str| is_tracked_by_git(&tmp.path().join(file), WAIT);
        assert_eq!(is_tracked("plugin /hooks.json"), Some(true));
        assert_eq!(is_tracked("plugin/hooks.json"), Some(false));
        let late = WAIT.within(Duration::ZERO);
        let file = tmp.path().join("plugin /hooks.json");
        assert_eq!(is_tracked_by_git(&file, late), None);
        Ok(())
    }

    #[test]
    fn a_separate_git_folder_still_guards_the_file_in_its_main_worktree() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let (git, main) = (tmp.path().join("metadata"), tmp.path().join("main"));
        std::fs::create_dir(&main)?;
        let folder = git.to_string_lossy();
        assert!(run_git_in(
            &main,
            &["init", "-q", "--separate-git-dir", &folder]
        )?);
        let exclude = git.join("info/exclude");
        let need = || exclusion_need(&exclude, "/GEMINI.md", &[], WAIT);
        let config = |text: String| std::fs::write(git.join("config"), text);

        // `core.worktree` names the main worktree, for example in a submodule.
        config(format!(
            "[core]\n\tbare = false\n\tworktree = {}\n",
            to_posix_path(&main)
        ))?;
        assert_eq!(need(), ExclusionNeed::No);
        let block = format!("{SWARM_RULES_START_MARKER}\ncli\n{SWARM_RULES_END_MARKER}\n");
        std::fs::write(main.join("GEMINI.md"), block)?;
        assert_eq!(need(), ExclusionNeed::Yes);
        // A bare repository has no main worktree.
        config("[core]\n\tbare = true\n".to_owned())?;
        assert_eq!(need(), ExclusionNeed::No);
        // `git init --separate-git-dir` leaves it out. Only a file in the main worktree shows it.
        config("[core]\n\tbare = false\n".to_owned())?;
        assert_eq!(need(), ExclusionNeed::Unclear);
        let known = main.join("GEMINI.md");
        assert_eq!(
            exclusion_need(&exclude, "/GEMINI.md", &[known], WAIT),
            ExclusionNeed::Yes
        );
        // Git reads the second file only with this extension, and its values come last.
        let second = git.join("config.worktree");
        std::fs::write(&second, "[core]\n\tbare = true\n")?;
        assert_eq!(need(), ExclusionNeed::Unclear);
        config("[core]\n\tbare = false\n[extensions]\n\tworktreeConfig = true\n".to_owned())?;
        assert_eq!(need(), ExclusionNeed::No);
        config("[core]\n\tbare = true\n[extensions]\n\tworktreeConfig = true\n".to_owned())?;
        std::fs::write(&second, "[core]\n\tbare = false\n")?;
        assert_eq!(need(), ExclusionNeed::Unclear);
        // Every spelling of a boolean that Git accepts.
        for (line, expected) in [
            ("bare", ExclusionNeed::No),
            ("bare = yes", ExclusionNeed::No),
            ("bare = On", ExclusionNeed::No),
            ("bare = 1", ExclusionNeed::No),
            ("bare = \"true\" # no worktree", ExclusionNeed::No),
            ("bare =", ExclusionNeed::Unclear),
            ("bare = no", ExclusionNeed::Unclear),
            ("bare = off ; yes", ExclusionNeed::Unclear),
            ("bare = 0", ExclusionNeed::Unclear),
        ] {
            config(format!("[core]\n\t{line}\n"))?;
            assert_eq!(need(), expected, "{line}");
        }
        std::fs::write(&second, "[core]\n\tbare = true\n")?;
        config("[core]\n\tbare = false\n[extensions]\n\tworktreeConfig = on\n".to_owned())?;
        assert_eq!(need(), ExclusionNeed::No);
        config("[core]\n\tbare = false\n".to_owned())?;
        // A file of another repository shows nothing about this one.
        let stranger = tmp.path().join("stranger");
        std::fs::create_dir(&stranger)?;
        assert!(run_git_in(&stranger, &["init", "-q"])?);
        assert_eq!(
            exclusion_need(&exclude, "/GEMINI.md", &[stranger.join("GEMINI.md")], WAIT),
            ExclusionNeed::Unclear
        );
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
        assert!(!outside.exists());
        Ok(())
    }

    #[test]
    fn strip_exclude_entry_ignores_end_marker_before_start() {
        let with_sibling = format!(
            "{SWARM_RULES_EXCLUDE_END}\n{SWARM_RULES_EXCLUDE_START}\nGEMINI.md\nOTHER.md\n{SWARM_RULES_EXCLUDE_END}\n"
        );
        let (changed, next) = strip_exclude_entry(&with_sibling, "GEMINI.md");
        assert!(changed);
        assert!(next.starts_with(&format!("{SWARM_RULES_EXCLUDE_END}\n")));
        assert!(next.contains("OTHER.md"));
        assert!(!next.contains("GEMINI.md"));

        let sole_entry = format!(
            "{SWARM_RULES_EXCLUDE_END}\n{SWARM_RULES_EXCLUDE_START}\nGEMINI.md\n{SWARM_RULES_EXCLUDE_END}\n"
        );
        let (changed_sole, next_sole) = strip_exclude_entry(&sole_entry, "GEMINI.md");
        assert!(changed_sole);
        assert!(!next_sole.contains("GEMINI.md"));
        assert!(!next_sole.contains(SWARM_RULES_EXCLUDE_START));
        assert_eq!(next_sole.trim(), SWARM_RULES_EXCLUDE_END);
    }

    #[test]
    fn a_removed_exclude_entry_leaves_the_other_lines() {
        let block = |entries: &str| {
            format!("{SWARM_RULES_EXCLUDE_START}\n{entries}{SWARM_RULES_EXCLUDE_END}\n")
        };
        for before in ["", "*.log\n", "# mine\n/build\n"] {
            let separator = if before.is_empty() { "" } else { "\n" };
            let raw = format!("{before}{separator}{}", block("/GEMINI.md\n"));
            assert_eq!(
                strip_exclude_entry(&raw, "/GEMINI.md"),
                (true, before.to_owned())
            );
        }
        let two = block("/a/GEMINI.md\n/b/GEMINI.md\n");
        assert_eq!(
            strip_exclude_entry(&two, "/b/GEMINI.md"),
            (true, block("/a/GEMINI.md\n"))
        );
        assert_eq!(
            strip_exclude_entry(&two, "/c/GEMINI.md"),
            (false, two.clone())
        );
    }
}

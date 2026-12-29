use super::{
    DEFAULT_IGNORE_DIRS, ExecOptions, GIT_STATUS_TRACKED_FALLBACK_MAX_MS, GITDIR_RE,
    HEAD_DETACHED_RE, HashMap, Path, PathBuf, PorcelainBranchHeader, SNAPSHOT_GIT_META_MAX_BYTES,
    UNBORN_BRANCH_RE, exec_binary_async, hardened_git_base_args, is_same_or_subdir,
    join_with_count, read_regular_file_nofollow_bounded, relative_path, resolve_path,
    slice_safe_chars, utf16_len, with_non_interactive_git_env,
};

// --- Git summary ---

const MAX_CHANGE_CHARS: usize = 100;

/// How many changes and commits, and how many characters of each commit subject, a rendering
/// shows, from the most to the least detail.
const GIT_DETAIL: &[(usize, usize, usize)] = &[
    (8, 3, 72),
    (8, 3, 56),
    (6, 3, 48),
    (6, 2, 56),
    (4, 2, 48),
    (3, 1, 56),
    (2, 1, 48),
    (1, 1, 40),
    (1, 0, 0),
    (0, 0, 0),
];

enum WorkingTree {
    Unknown(&'static str),
    Known {
        changes: Vec<String>,
        /// Git reported more changes than the snapshot read.
        has_more: bool,
        has_untracked: bool,
    },
}

/// The volatile part of a snapshot.
pub(crate) struct GitSummary {
    branch: String,
    working_tree: WorkingTree,
    commits: Vec<String>,
}

impl GitSummary {
    /// Renders the summary in as much detail as `budget` bytes allow. A rendering leaves out whole
    /// changes and commits only, and it always counts the changes.
    pub(crate) fn fit(&self, budget: usize) -> Option<String> {
        GIT_DETAIL
            .iter()
            .map(|&(changes, commits, subject)| self.render(changes, commits, subject))
            .find(|text| text.len() <= budget)
    }

    fn render(&self, max_changes: usize, max_commits: usize, max_subject: usize) -> String {
        let mut text = format!("Git: branch {}; ", self.branch);
        match &self.working_tree {
            WorkingTree::Unknown(reason) => {
                text.push_str("status unknown (");
                text.push_str(reason);
                text.push(')');
            }
            WorkingTree::Known {
                changes,
                has_more,
                has_untracked,
            } => {
                let plus = if *has_more { "+" } else { "" };
                let count = match changes.len() {
                    0 => "clean".to_owned(),
                    n => format!("{n}{plus} changed"),
                };
                text.push_str(&count);
                if !has_untracked {
                    text.push_str(" (tracked only; git timed out)");
                } else if !*has_more && max_changes > 0 {
                    text.push_str(" (fresh; skip git status)");
                }
                if !changes.is_empty() && max_changes > 0 {
                    text.push_str(": ");
                    text.push_str(&join_with_count(changes, max_changes));
                    text.push_str(plus);
                }
            }
        }
        if max_commits > 0 && !self.commits.is_empty() {
            let commits: Vec<&str> = self
                .commits
                .iter()
                .take(max_commits)
                .map(|commit| slice_safe_chars(commit, max_subject).trim_end())
                .collect();
            text.push_str("\nCommits: ");
            text.push_str(&commits.join("; "));
        }
        text
    }
}

pub(super) async fn find_git_entry(workspace_dir: &Path) -> Option<PathBuf> {
    let mut cur = resolve_path(&workspace_dir.to_string_lossy(), None);
    loop {
        let cand = cur.join(".git");
        if tokio::fs::symlink_metadata(&cand).await.is_ok() {
            return Some(cand);
        }
        let parent = cur.parent()?;
        if parent == cur {
            return None;
        }
        cur = parent.to_path_buf();
    }
}

fn read_branch_from_git_entry_sync(workspace_canon: &Path, entry: &Path) -> Option<String> {
    let file_name = entry.file_name()?;
    let entry_parent = entry.parent()?;
    let entry_parent_canon = std::fs::canonicalize(entry_parent).ok()?;
    let safe_entry = entry_parent_canon.join(file_name);
    let smeta = std::fs::symlink_metadata(&safe_entry).ok()?;
    let entry_inside_ws = is_same_or_subdir(&entry_parent_canon, workspace_canon);

    let git_dir = if smeta.file_type().is_symlink() {
        if !entry_inside_ws {
            return None;
        }
        let target_canon = std::fs::canonicalize(&safe_entry).ok()?;
        if !is_same_or_subdir(&target_canon, workspace_canon) {
            return None;
        }
        let target_meta = std::fs::symlink_metadata(&target_canon).ok()?;
        if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
            return None;
        }
        target_canon
    } else if smeta.is_file() {
        let bytes =
            read_regular_file_nofollow_bounded(&safe_entry, SNAPSHOT_GIT_META_MAX_BYTES, false)
                .ok()?;
        let ptr = std::str::from_utf8(&bytes).ok()?;
        let caps = GITDIR_RE.as_ref()?.captures(ptr.trim())?;
        let target = caps.get(1)?.as_str().trim();
        if target.is_empty() || target.chars().any(char::is_control) {
            return None;
        }
        let resolved = resolve_path(target, Some(&entry_parent_canon));
        let gd_meta = std::fs::symlink_metadata(&resolved).ok()?;
        if gd_meta.file_type().is_symlink() || !gd_meta.is_dir() {
            return None;
        }
        resolved
    } else if smeta.is_dir() {
        safe_entry
    } else {
        return None;
    };

    let git_dir_meta = std::fs::symlink_metadata(&git_dir).ok()?;
    if git_dir_meta.file_type().is_symlink() || !git_dir_meta.is_dir() {
        return None;
    }
    let git_dir_canon = std::fs::canonicalize(&git_dir).ok()?;
    let head_path = git_dir_canon.join("HEAD");
    let head_bytes =
        read_regular_file_nofollow_bounded(&head_path, SNAPSHOT_GIT_META_MAX_BYTES, false).ok()?;
    let head_raw = std::str::from_utf8(&head_bytes).ok()?;
    let trimmed = head_raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("ref:")
        .map(str::trim)
        .and_then(|r| r.strip_prefix("refs/heads/"))
    {
        let b = rest.trim();
        return Some(if b.is_empty() { "HEAD" } else { b }.to_owned());
    }
    Some("HEAD".to_owned())
}

async fn read_branch_from_git_entry(
    workspace_canon: &Path,
    git_entry: Option<&Path>,
) -> Option<String> {
    let entry = git_entry?.to_path_buf();
    let root = workspace_canon.to_path_buf();
    tokio::task::spawn_blocking(move || read_branch_from_git_entry_sync(&root, &entry))
        .await
        .ok()
        .flatten()
}

/// Parses the `## ...` header line emitted by `git status --porcelain=v1 --branch`.
pub fn parse_porcelain_branch_header(header_line: &str) -> PorcelainBranchHeader {
    let body = header_line.get(3..).unwrap_or("").trim();
    if let Some(caps) = UNBORN_BRANCH_RE.as_ref().and_then(|r| r.captures(body))
        && let Some(m) = caps.get(1)
    {
        let branch_only = m.as_str().split("...").next().unwrap_or("").trim();
        return PorcelainBranchHeader {
            branch: if branch_only.is_empty() {
                "HEAD".to_owned()
            } else {
                branch_only.to_owned()
            },
            is_unborn: true,
        };
    }
    if HEAD_DETACHED_RE.as_ref().is_some_and(|r| r.is_match(body)) {
        return PorcelainBranchHeader {
            branch: "HEAD".to_owned(),
            is_unborn: false,
        };
    }
    let branch_only = body.split("...").next().unwrap_or("").trim();
    PorcelainBranchHeader {
        branch: if branch_only.is_empty() {
            "HEAD".to_owned()
        } else {
            branch_only.to_owned()
        },
        is_unborn: false,
    }
}

async fn resolve_nested_repo_info(workspace_dir: &Path, git_entry: &Path) -> (usize, PathBuf) {
    let resolved_ws = resolve_path(&workspace_dir.to_string_lossy(), None);
    if git_entry.parent() == Some(resolved_ws.as_path()) {
        return (0, git_entry.to_path_buf());
    }
    let real_ws = tokio::fs::canonicalize(&resolved_ws)
        .await
        .unwrap_or(resolved_ws);
    let Some(real_entry) = find_git_entry(&real_ws).await else {
        return (0, git_entry.to_path_buf());
    };
    let Some(entry_parent) = real_entry.parent() else {
        return (0, real_entry);
    };
    let rel = relative_path(entry_parent, &real_ws);
    let rel_str = rel.to_string_lossy();
    if rel_str.is_empty() || rel_str.starts_with("..") || rel.is_absolute() {
        return (0, real_entry);
    }
    let depth = rel_str.split(['/', '\\']).filter(|s| !s.is_empty()).count();
    (depth, real_entry)
}

/// Rewrites one `git status --porcelain=v1` line of a nested workspace relative to the
/// workspace instead of the repository root. Returns `None` if an untracked/ignored
/// directory entry encloses the entire workspace.
#[must_use]
pub fn to_workspace_relative_status_line(line: &str, nesting_depth: usize) -> Option<String> {
    if nesting_depth == 0 || line.len() < 4 {
        return Some(line.to_owned());
    }
    let mut contains_ws = false;
    let mut strip = |p: &str| -> String {
        let quoted = p.starts_with('"');
        let inner = p.strip_prefix('"').unwrap_or(p);
        let segs: Vec<&str> = inner.split('/').collect();
        let last = segs.last().copied().unwrap_or("");
        let is_dir_entry = last.is_empty() || last == "\"";
        let name_count = if is_dir_entry {
            segs.len().saturating_sub(1)
        } else {
            segs.len()
        };
        if name_count <= nesting_depth {
            contains_ws = is_dir_entry;
            return p.to_owned();
        }
        let rest = segs.get(nesting_depth..).unwrap_or(&[]).join("/");
        if quoted { format!("\"{rest}") } else { rest }
    };

    let code = line.get(..2).unwrap_or("");
    let prefix = line.get(..3).unwrap_or("");
    let raw_body = line.get(3..).unwrap_or("");
    let is_rename_or_copy = code.starts_with('R') || code.starts_with('C');
    let rest = if is_rename_or_copy {
        raw_body
            .split(" -> ")
            .map(&mut strip)
            .collect::<Vec<_>>()
            .join(" -> ")
    } else {
        strip(raw_body)
    };
    if contains_ws && (code == "??" || code == "!!") {
        return None;
    }
    Some(format!("{prefix}{rest}"))
}

async fn run_git(
    workspace_dir: &Path,
    extra_args: &[&str],
    timeout_ms: u64,
    max_output_bytes: usize,
    git_env: &HashMap<String, String>,
) -> crate::utils::exec_utils::ExecResult {
    let mut args = hardened_git_base_args();
    args.extend(extra_args.iter().map(|&s| s.to_owned()));
    let opts = ExecOptions {
        cwd: Some(workspace_dir.to_path_buf()),
        timeout_ms: Some(timeout_ms),
        max_output_bytes: Some(max_output_bytes),
        env: Some(git_env.clone()),
        cancel: None,
    };
    exec_binary_async("git", &args, &opts).await
}

pub(super) async fn get_git_summary(
    workspace_dir: &Path,
    workspace_canon: &Path,
    timeout_ms: u64,
) -> Option<GitSummary> {
    let has_explicit_git_env = std::env::var("GIT_DIR").is_ok_and(|s| !s.is_empty())
        || std::env::var("GIT_WORK_TREE").is_ok_and(|s| !s.is_empty());
    let git_entry = if has_explicit_git_env {
        None
    } else {
        find_git_entry(workspace_dir).await
    };
    if !has_explicit_git_env && git_entry.is_none() {
        return None;
    }

    let (nesting_depth, effective_entry) = if let Some(ref entry) = git_entry {
        let (d, eff) = resolve_nested_repo_info(workspace_dir, entry).await;
        (d, Some(eff))
    } else {
        (0, None)
    };
    let is_nested = nesting_depth > 0;
    let git_env = with_non_interactive_git_env(None);

    let mut status_args = vec!["status", "--porcelain=v1", "--branch"];
    if is_nested {
        status_args.extend(["--", "."]);
    }
    let log_args = ["log", "-n", "3", "--format=%h %s"];
    let head_args = ["rev-parse", "--verify", "--quiet", "HEAD:./"];

    let (status_res, log_res, head_tree_res) = tokio::join!(
        run_git(workspace_dir, &status_args, timeout_ms, 32_768, &git_env),
        run_git(workspace_dir, &log_args, timeout_ms, 8192, &git_env),
        async {
            if is_nested {
                Some(run_git(workspace_dir, &head_args, timeout_ms, 256, &git_env).await)
            } else {
                None
            }
        }
    );

    let mut active_status = status_res;
    let mut status_ok = active_status.error.is_none()
        && !active_status.timed_out
        && active_status.exit_code == Some(0);
    let mut used_tracked_fallback = false;
    let log_ok = log_res.error.is_none() && !log_res.timed_out && log_res.exit_code == Some(0);
    let head_confirmed_missing = head_tree_res
        .as_ref()
        .is_some_and(|r| r.error.is_none() && !r.timed_out && r.exit_code != Some(0));
    let fallback_branch = if status_ok {
        None
    } else {
        read_branch_from_git_entry(workspace_canon, effective_entry.as_deref()).await
    };

    if is_nested && !status_ok && head_confirmed_missing {
        return None;
    }

    if !status_ok
        && active_status.timed_out
        && !log_res.timed_out
        && (has_explicit_git_env || log_ok || fallback_branch.is_some())
    {
        let fb_timeout = timeout_ms.clamp(1, GIT_STATUS_TRACKED_FALLBACK_MAX_MS);
        let mut fb_args = vec!["status", "--porcelain=v1", "--branch", "-uno"];
        if is_nested {
            fb_args.extend(["--", "."]);
        }
        let fb_res = run_git(workspace_dir, &fb_args, fb_timeout, 32_768, &git_env).await;
        if fb_res.error.is_none() && !fb_res.timed_out && fb_res.exit_code == Some(0) {
            active_status = fb_res;
            status_ok = true;
            used_tracked_fallback = true;
        }
    }

    if !(status_ok || log_ok || (active_status.timed_out && fallback_branch.is_some())) {
        return None;
    }

    let mut branch = "HEAD".to_owned();
    let mut is_unborn = false;
    let mut status_lines: Vec<String> = Vec::new();

    if status_ok {
        let mut raw_lines: Vec<String> = active_status
            .stdout
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l).to_owned())
            .collect();
        if active_status.truncated && raw_lines.len() > 1 {
            raw_lines.pop();
        }
        if let Some(header_idx) = raw_lines.iter().position(|l| l.starts_with("## ")) {
            let header = raw_lines.remove(header_idx);
            let parsed = parse_porcelain_branch_header(&header);
            branch = parsed.branch;
            is_unborn = parsed.is_unborn;
        } else {
            branch = read_branch_from_git_entry(workspace_canon, effective_entry.as_deref())
                .await
                .unwrap_or_else(|| "HEAD".to_owned());
        }
        if is_nested {
            let rel_lines: Vec<Option<String>> = raw_lines
                .iter()
                .map(|l| to_workspace_relative_status_line(l, nesting_depth))
                .collect();
            let ws_untracked = rel_lines.iter().any(Option::is_none);
            let has_tracked_change = rel_lines
                .iter()
                .flatten()
                .any(|l| !l.trim().is_empty() && !l.starts_with("?? ") && !l.starts_with("!! "));
            if (head_confirmed_missing || ws_untracked) && !has_tracked_change {
                return None;
            }
            raw_lines = rel_lines.into_iter().flatten().collect();
        }
        status_lines = raw_lines
            .into_iter()
            .filter(|l| {
                let trimmed = l.trim();
                if trimmed.is_empty() {
                    return false;
                }
                if let Some(rest) = trimmed.strip_prefix("?? ") {
                    let raw_path = rest.strip_prefix('"').unwrap_or(rest);
                    if let Some(top_seg) =
                        raw_path.split('/').next().map(|s| s.trim_end_matches('/'))
                        && DEFAULT_IGNORE_DIRS.contains(top_seg)
                    {
                        return false;
                    }
                }
                true
            })
            .collect();
    } else if let Some(fb) = fallback_branch {
        branch = fb;
    }

    let log_lines: Vec<&str> = if log_ok {
        log_res
            .stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect()
    } else {
        Vec::new()
    };

    let mut branch_notes: Vec<String> = Vec::new();
    if is_unborn {
        branch_notes.push("unborn".to_owned());
    }
    if is_nested {
        let up = vec![".."; nesting_depth].join("/");
        branch_notes.push(format!("repo root: {up}"));
    }
    let note_suffix = if branch_notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", branch_notes.join("; "))
    };
    let working_tree = if status_ok {
        WorkingTree::Known {
            changes: status_lines
                .iter()
                .map(|line| {
                    let raw = line.trim();
                    if utf16_len(raw) > MAX_CHANGE_CHARS {
                        format!("{}...", slice_safe_chars(raw, MAX_CHANGE_CHARS - 3))
                    } else {
                        raw.to_owned()
                    }
                })
                .collect(),
            has_more: active_status.truncated,
            has_untracked: !used_tracked_fallback,
        }
    } else if active_status.timed_out {
        WorkingTree::Unknown("git timed out")
    } else {
        WorkingTree::Unknown("git failed")
    };
    Some(GitSummary {
        branch: format!("{branch}{note_suffix}"),
        working_tree,
        commits: log_lines.into_iter().map(ToOwned::to_owned).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_summary_renders_compact_known_tracked_only_and_unknown_states() {
        let known = GitSummary {
            branch: "main".to_owned(),
            working_tree: WorkingTree::Known {
                changes: vec!["M src/lib.rs".to_owned()],
                has_more: false,
                has_untracked: true,
            },
            commits: vec!["a17fb51 init".to_owned()],
        };
        assert_eq!(
            known.fit(512).as_deref(),
            Some(
                "Git: branch main; 1 changed (fresh; skip git status): M src/lib.rs\nCommits: a17fb51 init"
            )
        );

        let tracked_only = GitSummary {
            branch: "main".to_owned(),
            working_tree: WorkingTree::Known {
                changes: vec!["M src/lib.rs".to_owned()],
                has_more: false,
                has_untracked: false,
            },
            commits: Vec::new(),
        };
        assert_eq!(
            tracked_only.fit(512).as_deref(),
            Some("Git: branch main; 1 changed (tracked only; git timed out): M src/lib.rs")
        );

        let truncated_known = GitSummary {
            branch: "main".to_owned(),
            working_tree: WorkingTree::Known {
                changes: vec!["M src/lib.rs".to_owned()],
                has_more: true,
                has_untracked: true,
            },
            commits: Vec::new(),
        };
        assert_eq!(
            truncated_known.fit(512).as_deref(),
            Some("Git: branch main; 1+ changed: M src/lib.rs+")
        );

        let unknown = GitSummary {
            branch: "main (unborn)".to_owned(),
            working_tree: WorkingTree::Unknown("git timed out"),
            commits: Vec::new(),
        };
        assert_eq!(
            unknown.fit(512).as_deref(),
            Some("Git: branch main (unborn); status unknown (git timed out)")
        );
    }
}

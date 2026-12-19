use super::{
    DEFAULT_IGNORE_DIRS, ExecOptions, GIT_STATUS_TRACKED_FALLBACK_MAX_MS, GITDIR_RE,
    HEAD_DETACHED_RE, HashMap, Path, PathBuf, PorcelainBranchHeader, SNAPSHOT_GIT_META_MAX_BYTES,
    UNBORN_BRANCH_RE, exec_binary_async, hardened_git_base_args, is_same_or_subdir,
    read_regular_file_nofollow_bounded, relative_path, resolve_path, slice_safe_chars, utf16_len,
    with_non_interactive_git_env,
};

// --- Git summary ---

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
) -> Option<String> {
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
        branch_notes.push("unborn, no commits yet".to_owned());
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
    let mut parts: Vec<String> = vec![format!("Git: branch `{branch}`{note_suffix}")];

    if !status_ok {
        parts.push(
            if active_status.timed_out {
                "Working tree: unknown (git status timed out)"
            } else {
                "Working tree: unknown (git status failed)"
            }
            .to_owned(),
        );
    } else if status_lines.is_empty() {
        parts.push(
            if used_tracked_fallback {
                "Working tree: clean (untracked omitted on timeout)"
            } else {
                "Working tree: clean"
            }
            .to_owned(),
        );
    } else {
        let count_label = if active_status.truncated {
            format!("{}+", status_lines.len())
        } else {
            status_lines.len().to_string()
        };
        let prefix = if used_tracked_fallback {
            format!("Modified ({count_label}, untracked omitted on timeout): ")
        } else {
            format!("Modified ({count_label}): ")
        };
        let max_modified_chars = 260usize;
        let max_items = 8usize;
        let mut shown: Vec<String> = Vec::new();
        let mut current_len = utf16_len(&prefix);
        for (i, line) in status_lines.iter().take(max_items).enumerate() {
            let raw = line.trim();
            let item = if utf16_len(raw) > 100 {
                format!("{}...", slice_safe_chars(raw, 97))
            } else {
                raw.to_owned()
            };
            let sep_len = if shown.is_empty() { 0 } else { 2 };
            let remaining_after = status_lines.len().saturating_sub(i + 1);
            let more_reserve = if remaining_after > 0 || active_status.truncated {
                utf16_len(&format!(" (+{remaining_after} more)"))
            } else {
                0
            };
            let item_len = utf16_len(&item);
            if !shown.is_empty()
                && current_len + sep_len + item_len + more_reserve > max_modified_chars
            {
                break;
            }
            shown.push(item);
            current_len += sep_len + item_len;
        }
        let more = if shown.len() < status_lines.len() {
            let plus = if active_status.truncated { "+" } else { "" };
            format!(" (+{}{plus} more)", status_lines.len() - shown.len())
        } else if active_status.truncated {
            " (+more)".to_owned()
        } else {
            String::new()
        };
        parts.push(format!("{prefix}{}{more}", shown.join(", ")));
    }

    if !log_lines.is_empty() {
        let formatted: Vec<String> = log_lines
            .iter()
            .map(|l| format!("  - {}", slice_safe_chars(l, 72)))
            .collect();
        parts.push(format!("Recent commits:\n{}", formatted.join("\n")));
    }
    Some(parts.join("\n"))
}

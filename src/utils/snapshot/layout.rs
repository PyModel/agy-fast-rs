use super::{
    DEFAULT_IGNORE_DIRS_LOWER, DirEntryInfo, GitignoreRule, HashMap, HashSet,
    MAX_NESTED_RULE_ANCHOR_CHARS, MAX_NESTED_RULE_ITEMS, Mutex, Path, PathBuf, RaceOutcome,
    SNAPSHOT_ALWAYS_SKIP_DIRS, SNAPSHOT_COLLAPSE_DIRS_LOWER, SNAPSHOT_HOME_ROOT_SKIP_DIRS,
    SNAPSHOT_PRIORITY_SUBDIRS, SNAPSHOT_SKIP_FILES, is_gitignored, nested_rule_priority,
    parse_gitignore_rules, race_with_deadline, read_bounded_text_file, read_dir_infos,
    slice_safe_chars, slice_utf8_bytes, utf16_len,
};

// --- Layout & filtering helpers ---

pub(super) fn is_always_skipped_dir_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SNAPSHOT_ALWAYS_SKIP_DIRS.contains(lower.as_str())
        || lower.starts_with("onedrive - ")
        || lower.starts_with("$recycle")
}

fn is_skipped_metadata_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SNAPSHOT_SKIP_FILES.contains(lower.as_str()) || lower.starts_with("ntuser.dat")
}

pub(super) fn should_skip_snapshot_entry(
    name: &str,
    is_dir: bool,
    is_symlink: bool,
    is_home_root: bool,
) -> bool {
    if is_skipped_metadata_file(name) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if is_dir || is_symlink {
        if is_always_skipped_dir_name(name) {
            return true;
        }
        if is_home_root && SNAPSHOT_HOME_ROOT_SKIP_DIRS.contains(lower.as_str()) {
            return true;
        }
    }
    is_dir
        && (name.starts_with('.')
            || DEFAULT_IGNORE_DIRS_LOWER.contains(&lower)
            || lower.starts_with("target-"))
}

pub(super) fn is_ignored_snapshot_subdir(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name.starts_with('.')
        || DEFAULT_IGNORE_DIRS_LOWER.contains(&lower)
        || is_always_skipped_dir_name(name)
        || lower == "playwright-report"
        || lower == "test-results"
        || lower.starts_with("dist-")
        || lower.starts_with("build-")
        || lower.starts_with("target-")
}

fn short_entry_name(name: &str, max_len: usize) -> String {
    if utf16_len(name) > max_len {
        format!("{}...", slice_safe_chars(name, max_len.saturating_sub(3)))
    } else {
        name.to_owned()
    }
}

pub(super) fn format_nested_rules_summary(rule_paths: &[String]) -> Option<String> {
    if rule_paths.is_empty() {
        return None;
    }
    let mut sorted: Vec<String> = rule_paths
        .iter()
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    sorted.sort_by(|a, b| {
        let a_base = a.rsplit('/').next().unwrap_or(a);
        let b_base = b.rsplit('/').next().unwrap_or(b);
        let a_prio = nested_rule_priority(a_base).unwrap_or(9);
        let b_prio = nested_rule_priority(b_base).unwrap_or(9);
        a_prio
            .cmp(&b_prio)
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
            .then_with(|| a.cmp(b))
    });

    let prefix = "Rules: ";
    let mut shown: Vec<String> = Vec::new();
    let mut line = prefix.to_owned();
    for (i, item) in sorted.iter().take(MAX_NESTED_RULE_ITEMS).enumerate() {
        let sep = if shown.is_empty() { "" } else { ", " };
        let remaining_after = sorted.len().saturating_sub(i + 1);
        let more_reserve = if remaining_after > 0 {
            format!(" (+{remaining_after} more)")
        } else {
            String::new()
        };
        let candidate = format!("{line}{sep}{item}");
        let with_reserve = format!("{candidate}{more_reserve}");
        let over = utf16_len(&with_reserve) > MAX_NESTED_RULE_ANCHOR_CHARS
            || with_reserve.len() > MAX_NESTED_RULE_ANCHOR_CHARS;
        if over {
            if shown.is_empty() {
                let avail = MAX_NESTED_RULE_ANCHOR_CHARS
                    .saturating_sub(prefix.len())
                    .saturating_sub(more_reserve.len());
                if avail < 8 {
                    return None;
                }
                let trunc = format!("{}...", slice_utf8_bytes(item, avail - 3));
                line = format!("{prefix}{trunc}");
                shown.push(trunc);
            }
            break;
        }
        shown.push(item.clone());
        line = candidate;
    }

    if shown.is_empty() {
        return None;
    }
    let omitted = sorted.len().saturating_sub(shown.len());
    let final_line = if omitted > 0 {
        format!("{line} (+{omitted} more)")
    } else {
        line
    };
    if final_line.len() <= MAX_NESTED_RULE_ANCHOR_CHARS {
        Some(final_line)
    } else {
        Some(slice_utf8_bytes(&final_line, MAX_NESTED_RULE_ANCHOR_CHARS).to_owned())
    }
}

pub(super) struct SubdirCache {
    workspace_dir: PathBuf,
    pub(super) workspace_canon: PathBuf,
    deadline: tokio::time::Instant,
    entries: Mutex<HashMap<String, RaceOutcome<Vec<DirEntryInfo>>>>,
}

impl SubdirCache {
    pub(super) fn new(
        workspace_dir: &Path,
        workspace_canon: PathBuf,
        deadline: tokio::time::Instant,
    ) -> Self {
        Self {
            workspace_dir: workspace_dir.to_path_buf(),
            workspace_canon,
            deadline,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub(super) async fn read(&self, dir_name: &str) -> RaceOutcome<Vec<DirEntryInfo>> {
        {
            let guard = self.entries.lock().await;
            if let Some(cached) = guard.get(dir_name) {
                return cached.clone();
            }
        }
        let outcome = race_with_deadline(
            read_dir_infos(&self.workspace_dir.join(dir_name)),
            self.deadline,
        )
        .await;
        let mut guard = self.entries.lock().await;
        guard.insert(dir_name.to_owned(), outcome.clone());
        outcome
    }
}

pub(super) async fn get_two_level_tree(
    workspace_dir: &Path,
    top_res: &RaceOutcome<Vec<DirEntryInfo>>,
    is_home_root: bool,
    cache: &SubdirCache,
    deadline: tokio::time::Instant,
    root_ignore_rules: &[GitignoreRule],
) -> (Option<String>, Option<String>) {
    let top_entries = match top_res {
        RaceOutcome::Ok(v) => v,
        RaceOutcome::TimedOut => {
            return (
                Some("Layout (2 levels):\n  ... (scan timed out)".to_owned()),
                None,
            );
        }
        RaceOutcome::Err => return (None, None),
    };

    let mut filtered_top: Vec<&DirEntryInfo> = top_entries
        .iter()
        .filter(|e| {
            !(should_skip_snapshot_entry(&e.name, e.is_dir, e.is_symlink, is_home_root)
                || (e.name != ".gitignore"
                    && e.name != ".gitattributes"
                    && nested_rule_priority(&e.name).is_none()
                    && !root_ignore_rules.is_empty()
                    && is_gitignored(
                        &e.name,
                        crate::utils::gitignore::EntryKind::from_is_dir(e.is_dir),
                        root_ignore_rules,
                        "",
                    )))
        })
        .collect();

    filtered_top.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| {
                let ac = a.is_dir
                    && SNAPSHOT_COLLAPSE_DIRS_LOWER.contains(a.name.to_ascii_lowercase().as_str());
                let bc = b.is_dir
                    && SNAPSHOT_COLLAPSE_DIRS_LOWER.contains(b.name.to_ascii_lowercase().as_str());
                ac.cmp(&bc)
            })
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    if filtered_top.is_empty() {
        return (None, None);
    }

    let max_top = 20usize;
    let shown_top = filtered_top.get(..max_top).unwrap_or(&filtered_top);

    if is_home_root {
        let mut lines: Vec<String> = shown_top
            .iter()
            .map(|e| {
                if e.is_dir {
                    format!("  {}/", e.name)
                } else {
                    format!("  {}", short_entry_name(&e.name, 28))
                }
            })
            .collect();
        if filtered_top.len() > max_top {
            lines.push(format!(
                "  ... (+{} more top-level entries)",
                filtered_top.len() - max_top
            ));
        }
        return (
            Some(format!("Layout (1 level):\n{}", lines.join("\n"))),
            None,
        );
    }

    let mut lines: Vec<String> = Vec::with_capacity(shown_top.len() + 2);
    let mut timed_out_dirs = 0usize;
    let mut all_nested_rules: Vec<String> = Vec::new();

    for entry in shown_top {
        if !entry.is_dir {
            lines.push(format!("  {}", short_entry_name(&entry.name, 28)));
            continue;
        }
        let sub_res = cache.read(&entry.name).await;
        let sub_entries = match sub_res {
            RaceOutcome::Ok(v) => v,
            RaceOutcome::TimedOut => {
                timed_out_dirs += 1;
                lines.push(format!("  {}/", entry.name));
                continue;
            }
            RaceOutcome::Err => {
                lines.push(format!("  {}/", entry.name));
                continue;
            }
        };

        let mut effective_rules = std::borrow::Cow::Borrowed(root_ignore_rules);
        for name in crate::utils::gitignore::IGNORE_FILENAMES {
            if sub_entries
                .iter()
                .any(|s| s.is_file && !s.is_symlink && s.name == name)
                && let Some(raw) = read_bounded_text_file(
                    &cache.workspace_canon,
                    &workspace_dir.join(&entry.name).join(name),
                    deadline,
                    crate::utils::gitignore::MAX_IGNORE_FILE_BYTES,
                )
                .await
            {
                let priority = crate::utils::gitignore::ignore_priority_for_filename(name);
                effective_rules
                    .to_mut()
                    .extend(parse_gitignore_rules(&raw, &entry.name, priority));
            }
        }

        let mut valid: Vec<&DirEntryInfo> = sub_entries
            .iter()
            .filter(|s| {
                !(is_skipped_metadata_file(&s.name)
                    || (s.is_dir && is_ignored_snapshot_subdir(&s.name))
                    || (s.is_symlink && is_always_skipped_dir_name(&s.name)))
                    && !(nested_rule_priority(&s.name).is_none()
                        && !effective_rules.is_empty()
                        && is_gitignored(
                            &format!("{}/{}", entry.name, s.name),
                            crate::utils::gitignore::EntryKind::from_is_dir(s.is_dir),
                            &effective_rules,
                            "",
                        ))
            })
            .collect();

        valid.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| {
                    if a.is_dir && b.is_dir {
                        let ap = SNAPSHOT_PRIORITY_SUBDIRS.contains(a.name.as_str());
                        let bp = SNAPSHOT_PRIORITY_SUBDIRS.contains(b.name.as_str());
                        bp.cmp(&ap)
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.name.cmp(&b.name))
        });

        if SNAPSHOT_COLLAPSE_DIRS_LOWER.contains(entry.name.to_ascii_lowercase().as_str()) {
            lines.push(format!("  {}/ ({} entries)", entry.name, valid.len()));
            continue;
        }
        for child in &valid {
            if child.is_file && nested_rule_priority(&child.name).is_some() {
                all_nested_rules.push(format!("{}/{}", entry.name, child.name));
            }
        }
        let max_sub = 6usize;
        let children: Vec<String> = valid
            .iter()
            .take(max_sub)
            .map(|s| {
                let base = short_entry_name(&s.name, 28);
                if s.is_dir { format!("{base}/") } else { base }
            })
            .collect();
        if children.is_empty() {
            lines.push(format!("  {}/", entry.name));
        } else {
            let more = if valid.len() > max_sub {
                format!(", +{}", valid.len() - max_sub)
            } else {
                String::new()
            };
            lines.push(format!("  {}/ ({}{more})", entry.name, children.join(", ")));
        }
    }

    if filtered_top.len() > max_top {
        lines.push(format!(
            "  ... (+{} more top-level entries)",
            filtered_top.len() - max_top
        ));
    }
    if timed_out_dirs > 0 {
        let s = if timed_out_dirs == 1 { "" } else { "s" };
        lines.push(format!(
            "  ... ({timed_out_dirs} dir{s} skipped; scan timed out)"
        ));
    }

    (
        Some(format!("Layout (2 levels):\n{}", lines.join("\n"))),
        format_nested_rules_summary(&all_nested_rules),
    )
}

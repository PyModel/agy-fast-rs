use super::{
    DEFAULT_IGNORE_DIRS_LOWER, DirEntryInfo, GitignoreRule, HashMap, HashSet,
    MAX_NESTED_RULE_ANCHOR_CHARS, MAX_NESTED_RULE_ITEMS, Mutex, Path, PathBuf, RaceOutcome,
    SNAPSHOT_ALWAYS_SKIP_DIRS, SNAPSHOT_COLLAPSE_DIRS_LOWER, SNAPSHOT_HOME_ROOT_SKIP_DIRS,
    SNAPSHOT_PRIORITY_SUBDIRS, SNAPSHOT_SKIP_FILES, is_gitignored, nested_rule_priority,
    parse_gitignore_rules, race_with_deadline, read_bounded_text_file, read_dir_infos,
    slice_safe_chars, slice_utf8_bytes, utf16_len,
};

// --- Layout & filtering helpers ---

const MAX_ENTRY_NAME: usize = 28;
const MAX_CHILDREN: usize = 8;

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

struct LayoutDir {
    name: String,
    /// The first children in display order.
    children: Vec<String>,
    /// How many children the directory shows or hides.
    entries: usize,
    is_generated: bool,
    is_primary: bool,
}

/// The first two levels of a workspace.
#[derive(Default)]
pub(super) struct Layout {
    dirs: Vec<LayoutDir>,
    files: Vec<String>,
    scan_timed_out: bool,
}

/// How many children of a primary directory, children of another directory, and top-level files a
/// rendering shows, from the most to the least detail.
const LAYOUT_DETAIL: &[(usize, usize, usize)] = &[
    (8, 6, 16),
    (6, 4, 12),
    (6, 2, 10),
    (6, 1, 8),
    (5, 0, 6),
    (4, 0, 5),
    (3, 0, 4),
    (2, 0, 3),
    (1, 0, 2),
    (0, 0, 1),
    (0, 0, 0),
];

impl LayoutDir {
    fn render(&self, max_children: usize) -> String {
        if self.is_generated {
            return format!("{}/ ({} entries)", self.name, self.entries);
        }
        if max_children == 0 || self.children.is_empty() {
            return format!("{}/", self.name);
        }
        let shown = self.children.iter().take(max_children);
        let hidden = self.entries - shown.len();
        let names: Vec<&str> = shown.map(String::as_str).collect();
        let more = if hidden > 0 {
            format!(", +{hidden}")
        } else {
            String::new()
        };
        format!("{}/ ({}{more})", self.name, names.join(", "))
    }
}

impl Layout {
    pub(super) const fn is_empty(&self) -> bool {
        self.dirs.is_empty() && self.files.is_empty()
    }

    pub(super) const fn scan_timed_out(&self) -> bool {
        self.scan_timed_out
    }

    #[cfg(test)]
    pub(super) fn from_test_parts(files: Vec<String>, scan_timed_out: bool) -> Self {
        Self {
            dirs: Vec::new(),
            files,
            scan_timed_out,
        }
    }

    /// Renders the layout in as much detail as `budget` bytes allow. A rendering leaves out whole
    /// names only, and each gap carries its count.
    pub(super) fn fit(&self, budget: usize) -> Option<String> {
        let total = self.dirs.len() + self.files.len();
        if total == 0 {
            return self
                .scan_timed_out
                .then(|| "Layout: unknown (scan timed out)".to_owned())
                .filter(|line| line.len() <= budget);
        }
        let has_primary = self.dirs.iter().any(|dir| dir.is_primary);
        let detail = LAYOUT_DETAIL.iter().map(|&(primary, other, files)| {
            let mut items: Vec<String> = self
                .dirs
                .iter()
                .map(|dir| {
                    dir.render(if dir.is_primary || !has_primary {
                        primary
                    } else {
                        other
                    })
                })
                .collect();
            items.extend(self.files.iter().take(files).cloned());
            items
        });
        detail
            .map(|items| self.render(&items, total))
            .find(|line| line.len() <= budget)
            .or_else(|| self.fit_first_dirs(total, budget))
    }

    /// As many directory names as fit, in order, without their contents.
    fn fit_first_dirs(&self, total: usize, budget: usize) -> Option<String> {
        let names: Vec<String> = self.dirs.iter().map(|dir| dir.render(0)).collect();
        // The length of each candidate line, from the lengths of its parts.
        let mut joined = 0;
        let mut best = None;
        for (count, name) in names.iter().enumerate().take(names.len().saturating_sub(1)) {
            joined += name.len() + if count == 0 { 0 } else { "; ".len() };
            let shown = count + 1;
            let tail = Self::more(total - shown, false).len() + self.note().len();
            if "Layout: ".len() + joined + tail <= budget {
                best = Some(shown);
            }
        }
        let line = self.render(names.get(..best?)?, total);
        (line.len() <= budget).then_some(line)
    }

    fn more(hidden: usize, alone: bool) -> String {
        match hidden {
            0 => String::new(),
            _ if alone => format!("{hidden} files"),
            _ => format!("; +{hidden} more"),
        }
    }

    const fn note(&self) -> &'static str {
        if self.scan_timed_out {
            " (scan timed out)"
        } else {
            ""
        }
    }

    fn render(&self, items: &[String], total: usize) -> String {
        let more = Self::more(total - items.len(), items.is_empty());
        format!("Layout: {}{more}{}", items.join("; "), self.note())
    }
}

/// Reads the first two levels of the workspace and the rule files in them.
pub(super) async fn read_layout(
    workspace_dir: &Path,
    top_res: &RaceOutcome<Vec<DirEntryInfo>>,
    is_home_root: bool,
    cache: &SubdirCache,
    deadline: tokio::time::Instant,
    root_ignore_rules: &[GitignoreRule],
) -> (Layout, Option<String>) {
    let mut layout = Layout::default();
    let top_entries = match top_res {
        RaceOutcome::Ok(v) => v,
        RaceOutcome::TimedOut => {
            layout.scan_timed_out = true;
            return (layout, None);
        }
        RaceOutcome::Err => return (layout, None),
    };

    let mut visible: Vec<&DirEntryInfo> = top_entries
        .iter()
        .filter(|e| {
            !(should_skip_snapshot_entry(&e.name, e.is_dir, e.is_symlink, is_home_root)
                || (nested_rule_priority(&e.name).is_none()
                    && is_gitignored(
                        &e.name,
                        crate::utils::gitignore::EntryKind::from_is_dir(e.is_dir),
                        root_ignore_rules,
                        "",
                    )))
        })
        .collect();
    visible.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    let (dirs, mut files): (Vec<&DirEntryInfo>, Vec<&DirEntryInfo>) =
        visible.into_iter().partition(|e| e.is_dir);
    // Tool configuration such as `.editorconfig` tells an agent the least.
    files.sort_by_key(|e| e.name.starts_with('.'));
    layout.files = files
        .iter()
        .map(|e| short_entry_name(&e.name, MAX_ENTRY_NAME))
        .collect();

    let mut nested_rules: Vec<String> = Vec::new();
    for entry in dirs {
        let lower = entry.name.to_ascii_lowercase();
        let mut dir = LayoutDir {
            name: entry.name.clone(),
            children: Vec::new(),
            entries: 0,
            is_generated: false,
            is_primary: SNAPSHOT_PRIORITY_SUBDIRS.contains(lower.as_str()),
        };
        if !is_home_root {
            match cache.read(&entry.name).await {
                RaceOutcome::Ok(sub_entries) => {
                    let children = visible_children(
                        workspace_dir,
                        entry,
                        &sub_entries,
                        cache,
                        deadline,
                        root_ignore_rules,
                    )
                    .await;
                    dir.entries = children.len();
                    dir.is_generated = SNAPSHOT_COLLAPSE_DIRS_LOWER.contains(lower.as_str());
                    if !dir.is_generated {
                        nested_rules.extend(
                            children
                                .iter()
                                .filter(|c| c.is_file && nested_rule_priority(&c.name).is_some())
                                .map(|c| format!("{}/{}", entry.name, c.name)),
                        );
                        dir.children = children
                            .iter()
                            .take(MAX_CHILDREN)
                            .map(|c| {
                                let base = short_entry_name(&c.name, MAX_ENTRY_NAME);
                                if c.is_dir { format!("{base}/") } else { base }
                            })
                            .collect();
                    }
                }
                RaceOutcome::TimedOut => layout.scan_timed_out = true,
                RaceOutcome::Err => {}
            }
        }
        layout.dirs.push(dir);
    }
    (layout, format_nested_rules_summary(&nested_rules))
}

/// The entries of a top-level directory that git does not ignore, in display order.
async fn visible_children<'a>(
    workspace_dir: &Path,
    parent: &DirEntryInfo,
    entries: &'a [DirEntryInfo],
    cache: &SubdirCache,
    deadline: tokio::time::Instant,
    root_ignore_rules: &[GitignoreRule],
) -> Vec<&'a DirEntryInfo> {
    let mut rules = std::borrow::Cow::Borrowed(root_ignore_rules);
    for name in crate::utils::gitignore::IGNORE_FILENAMES {
        if entries
            .iter()
            .any(|s| s.is_file && !s.is_symlink && s.name == name)
            && let Some(raw) = read_bounded_text_file(
                &cache.workspace_canon,
                &workspace_dir.join(&parent.name).join(name),
                deadline,
                crate::utils::gitignore::MAX_IGNORE_FILE_BYTES,
            )
            .await
        {
            let priority = crate::utils::gitignore::ignore_priority_for_filename(name);
            rules
                .to_mut()
                .extend(parse_gitignore_rules(&raw, &parent.name, priority));
        }
    }

    let mut visible: Vec<&DirEntryInfo> = entries
        .iter()
        .filter(|s| {
            !(is_skipped_metadata_file(&s.name)
                || (s.is_dir && is_ignored_snapshot_subdir(&s.name))
                || (s.is_symlink && is_always_skipped_dir_name(&s.name)))
                && !(nested_rule_priority(&s.name).is_none()
                    && is_gitignored(
                        &format!("{}/{}", parent.name, s.name),
                        crate::utils::gitignore::EntryKind::from_is_dir(s.is_dir),
                        &rules,
                        "",
                    ))
        })
        .collect();
    visible.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| {
                let a_primary = a.is_dir && SNAPSHOT_PRIORITY_SUBDIRS.contains(a.name.as_str());
                let b_primary = b.is_dir && SNAPSHOT_PRIORITY_SUBDIRS.contains(b.name.as_str());
                b_primary.cmp(&a_primary)
            })
            .then_with(|| a.name.starts_with('.').cmp(&b.name.starts_with('.')))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    visible
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(dirs: usize, children: usize, files: usize) -> Layout {
        Layout {
            dirs: (0..dirs)
                .map(|i| LayoutDir {
                    name: format!("dir_{i}"),
                    children: (0..children.min(MAX_CHILDREN))
                        .map(|c| format!("child_{c}"))
                        .collect(),
                    entries: children,
                    is_generated: i % 5 == 4,
                    is_primary: i % 3 == 0,
                })
                .collect(),
            files: (0..files).map(|i| format!("file_{i}")).collect(),
            scan_timed_out: false,
        }
    }

    #[test]
    fn fit_stays_in_budget_and_counts_every_hidden_entry() {
        for (dirs, children, files) in [(0, 0, 3), (1, 0, 0), (7, 12, 4), (40, 3, 60)] {
            let layout = layout(dirs, children, files);
            for budget in 0..2_000 {
                let Some(line) = layout.fit(budget) else {
                    assert!(budget < 80, "{dirs} dirs do not fit in {budget} bytes");
                    continue;
                };
                assert!(line.len() <= budget);
                let body = line.trim_start_matches("Layout: ");
                if body == format!("{files} files") && dirs == 0 {
                    continue;
                }
                let (items, hidden) = match body.rsplit_once("; +") {
                    Some((items, more)) if more.ends_with(" more") => {
                        (items, more.trim_end_matches(" more").parse().unwrap_or(0))
                    }
                    _ => (body, 0),
                };
                assert_eq!(items.split("; ").count() + hidden, dirs + files, "{line}");
            }
        }
    }

    #[test]
    fn many_directories_fit_in_linear_time_like_the_plain_search() {
        // The plain search: the longest list of first directories that fits.
        let plain = |layout: &Layout, budget: usize| {
            let total = layout.dirs.len() + layout.files.len();
            (1..layout.dirs.len())
                .rev()
                .map(|count| {
                    let names: Vec<String> = layout
                        .dirs
                        .iter()
                        .take(count)
                        .map(|d| d.render(0))
                        .collect();
                    layout.render(&names, total)
                })
                .find(|line| line.len() <= budget)
        };
        for (dirs, files) in [(2, 0), (12, 3), (120, 40)] {
            let layout = layout(dirs, 0, files);
            for budget in 0..1_200 {
                assert_eq!(
                    layout.fit_first_dirs(dirs + files, budget),
                    plain(&layout, budget)
                );
            }
        }
        let started = std::time::Instant::now();
        let line = layout(20_000, 0, 0).fit(800);
        assert!(line.is_some_and(|line| line.len() <= 800));
        // The quadratic search took 11 s in a release build.
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
}

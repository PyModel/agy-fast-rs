//! Pure unified-diff hunk parser and `@changed` / `@staged` blast-radius aggregation.
//!
//! Operates purely on diff stdout collected asynchronously via hardened `exec_binary_async`,
//! intersecting ONLY post-edit (`+new`) hunk coordinates against post-edit graph symbols so
//! upstream insertions or deletions never misattribute shifted lines to untouched functions.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use super::impact::{
    ContractScope, ImpactContract, ImpactNode, ImpactOptions, ImpactTarget, LinkedTest,
    LinkedTestSymbol, analyze_impact_id, push_node_section, sort_nodes,
};
use super::schema::{CallGraph, is_public_symbol};

/// One changed file and its post-edit (`+new`) hunk intervals from `git diff --unified=0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChangedFile {
    pub(crate) path: String,
    pub(crate) ranges: Vec<ChangedLineRange>,
}

/// One post-edit changed interval in a file.
///
/// When `deletion_anchor` is `true`, lines were removed strictly in the gap between
/// `start_line` and `start_line + 1` in the post-edit file (`+start_line,0`), so the hunk
/// intersects a surviving symbol only when `sym.start_line <= start_line && start_line < sym.end_line`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChangedLineRange {
    pub(crate) start_line: u32,
    pub(crate) end_line: u32,
    pub(crate) deletion_anchor: bool,
    removes_lines: bool,
}

impl ChangedLineRange {
    #[must_use]
    pub(crate) const fn intersects_symbol(&self, sym_start: u32, sym_end: u32) -> bool {
        if self.deletion_anchor {
            self.start_line > 0 && sym_start <= self.start_line && self.start_line < sym_end
        } else {
            sym_start <= self.end_line && sym_end >= self.start_line
        }
    }
}

/// Aggregated blast radius across all indexed symbols intersecting a git diff.
#[derive(Debug, Clone)]
pub(crate) struct ChangedImpactReport {
    pub(crate) staged: bool,
    pub(crate) diff_truncated: bool,
    pub(crate) diffusion_truncated: bool,
    pub(crate) files: Vec<ChangedFile>,
    unassessed_files: Vec<usize>,
    pub(crate) symbols: Vec<ImpactTarget>,
    pub(crate) callers: Vec<ImpactNode>,
    pub(crate) contracts: Vec<ImpactContract>,
    pub(crate) linked_tests: Vec<LinkedTest>,
}

impl ChangedImpactReport {
    pub(crate) fn notes(&self) -> String {
        let mut notes = String::new();
        if let Some(&first) = self.unassessed_files.first() {
            let count = self.unassessed_files.len();
            let noun = if count == 1 { "path" } else { "paths" };
            let _ = write!(
                notes,
                "\n[impact not assessed for {count} {noun} missing from call graph"
            );
            // Keep an example visible even when the output budget omits the file list.
            let path = &self.files[first].path;
            if path.len() <= 64 {
                let example = if count == 1 { " — " } else { ", including " };
                let _ = write!(notes, "{example}{path}");
            }
            notes.push(']');
        }
        if self.diff_truncated {
            notes.push_str("\n... [git diff output truncated at 2 MiB — narrow 'path']");
        }
        if self.diffusion_truncated {
            notes.push_str("\n... [diffusion truncated — some caller scores may be incomplete]");
        }
        // Git and the graph reader cannot atomically capture a shared snapshot.
        if self.staged {
            notes
                .push_str("\n[Git diff and graph read separately — concurrent index changes may misidentify symbols.]");
        } else {
            notes.push_str(
                "\n[Git diff and graph read separately — concurrent working tree edits may misidentify symbols.]",
            );
        }
        if self.files.iter().any(|file| {
            file.ranges.is_empty() || file.ranges.iter().any(|range| range.removes_lines)
        }) {
            notes.push_str(
                "\n[Post-edit graph only — removed symbols and their callers are not assessed.]",
            );
        }
        notes
    }
}

/// Parse a multi-file `git diff --unified=0 --no-renames` output into post-edit changed files.
#[must_use]
pub(crate) fn parse_unified_diff(diff: &str) -> Vec<ChangedFile> {
    let mut by_path: BTreeMap<String, Vec<ChangedLineRange>> = BTreeMap::new();
    let mut pending_old_path: Option<String> = None;
    let mut active_path: Option<String> = None;
    let mut active_deleted = false;

    for raw_line in diff.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.starts_with("diff --git ") {
            pending_old_path = None;
            active_path = None;
            active_deleted = false;
            continue;
        }
        if active_path.is_none()
            && let Some(rest) = line.strip_prefix("--- ")
        {
            pending_old_path = parse_diff_header_path(rest, "a/");
            continue;
        }
        if active_path.is_none()
            && let Some(rest) = line.strip_prefix("+++ ")
        {
            if rest.trim() == "/dev/null" {
                active_deleted = true;
                active_path.clone_from(&pending_old_path);
                if let Some(ref p) = active_path {
                    by_path.entry(p.clone()).or_default();
                }
            } else {
                active_deleted = false;
                active_path = parse_diff_header_path(rest, "b/");
                if let Some(ref p) = active_path {
                    by_path.entry(p.clone()).or_default();
                }
            }
            continue;
        }
        if active_deleted {
            continue;
        }
        if line.starts_with("@@ ")
            && let Some(ref path) = active_path
            && let Some(range) = parse_hunk_new_range(line)
        {
            by_path.entry(path.clone()).or_default().push(range);
        }
    }

    by_path
        .into_iter()
        .map(|(path, ranges)| ChangedFile { path, ranges })
        .collect()
}

fn parse_diff_header_path(raw: &str, prefix: &str) -> Option<String> {
    let token = raw.split('\t').next()?;
    if token.is_empty() || token == "/dev/null" {
        return None;
    }
    // Git still quotes control bytes, double quotes and backslashes with
    // core.quotePath=false. Decode them before stripping the forced a/ or b/ prefix.
    let path = if let Some(quoted) = token.strip_prefix('"') {
        unquote_git_path(quoted.strip_suffix('"')?)?
    } else {
        token.to_owned()
    };
    let path = path.strip_prefix(prefix).unwrap_or(&path);
    (!path.is_empty()).then(|| path.to_owned())
}

fn unquote_git_path(quoted: &str) -> Option<String> {
    let mut bytes = quoted.bytes();
    let mut out = Vec::with_capacity(quoted.len());
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        out.push(match bytes.next()? {
            b'\\' => b'\\',
            b'"' => b'"',
            b'a' => 7,
            b'b' => 8,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 11,
            b'f' => 12,
            b'r' => b'\r',
            high @ b'0'..=b'3' => {
                let (mid @ b'0'..=b'7', low @ b'0'..=b'7') = (bytes.next()?, bytes.next()?) else {
                    return None;
                };
                ((high - b'0') << 6) | ((mid - b'0') << 3) | (low - b'0')
            }
            _ => return None,
        });
    }
    String::from_utf8(out).ok()
}

fn parse_hunk_new_range(line: &str) -> Option<ChangedLineRange> {
    let header = line
        .strip_prefix("@@ ")
        .and_then(|rest| rest.split_once(" @@").map(|(range, _)| range))?;
    let mut sides = header.split_whitespace();
    let removes_lines = !sides.next()?.ends_with(",0");
    let new_side = sides.next()?;
    let value = new_side.strip_prefix('+')?;
    let (start, length) = match value.split_once(',') {
        Some((s, l)) => (s.parse::<u32>().ok()?, l.parse::<u32>().ok()?),
        None => (value.parse::<u32>().ok()?, 1),
    };
    if length == 0 {
        Some(ChangedLineRange {
            start_line: start,
            end_line: start,
            deletion_anchor: true,
            removes_lines,
        })
    } else {
        Some(ChangedLineRange {
            start_line: start,
            end_line: start.saturating_add(length - 1),
            deletion_anchor: false,
            removes_lines,
        })
    }
}

fn intersecting_symbols(
    graph: &CallGraph,
    files: &[ChangedFile],
    check_budget: &dyn Fn() -> Result<(), String>,
) -> Result<Vec<ImpactTarget>, String> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let ranges: BTreeMap<_, _> = files.iter().map(|f| (f.path.as_str(), &f.ranges)).collect();
    let mut targets = Vec::new();
    for symbol in &graph.symbols {
        check_budget()?;
        let Some(file) = graph.files.get(symbol.file_id as usize) else {
            continue;
        };
        let Some(changes) = ranges.get(file.path.as_str()) else {
            continue;
        };
        if changes
            .iter()
            .any(|range| range.intersects_symbol(symbol.start_line, symbol.end_line))
            && let Some(meta) = graph.symbol_meta(symbol.id)
        {
            targets.push(ImpactTarget {
                public: is_public_symbol(&meta),
                id: meta.id,
                name: meta.name,
                kind: meta.kind,
                path: meta.path,
                line: meta.start_line,
                end_line: meta.end_line,
            });
        }
    }
    Ok(targets)
}

/// Analyze pre-fetched git diff text against `graph`, optionally scoped to `path_scope`.
///
/// # Errors
/// Returns an error if `options.depth == 0` or inner impact analysis fails.
pub(crate) fn analyze_changed_diff(
    graph: &CallGraph,
    diff_text: &str,
    staged: bool,
    path_scope: Option<&str>,
    diff_truncated: bool,
    options: &ImpactOptions,
    check_budget: &dyn Fn() -> Result<(), String>,
) -> Result<ChangedImpactReport, String> {
    if options.depth == 0 {
        return Err("impact depth must be at least 1".to_owned());
    }
    // Both the scope and the Git paths are already relative to graph_root.
    // A backslash is part of a filename on Unix, never a separator.
    let files: Vec<ChangedFile> = parse_unified_diff(diff_text)
        .into_iter()
        .filter(|file| {
            path_scope.is_none_or(|scope| std::path::Path::new(&file.path).starts_with(scope))
        })
        .collect();

    check_budget()?;
    // A graph file with no declarations is still indexed. Deleted files have no
    // post-edit ranges and are already covered by the removals notice.
    let indexed: HashSet<_> = graph.files.iter().map(|file| file.path.as_str()).collect();
    let unassessed_files = files
        .iter()
        .enumerate()
        .filter(|(_, file)| !file.ranges.is_empty() && !indexed.contains(file.path.as_str()))
        .map(|(index, _)| index)
        .collect();
    let changed_symbols = intersecting_symbols(graph, &files, check_budget)?;
    let mut diffusion_truncated = false;
    let mut callers = BTreeMap::<u32, ImpactNode>::new();
    let mut scope = ContractScope::default();
    let mut tests = BTreeMap::<String, BTreeMap<(u32, String, String), LinkedTestSymbol>>::new();

    for target in &changed_symbols {
        check_budget()?;
        let report = analyze_impact_id(graph, target.id, options, &mut scope)?;
        check_budget()?;
        diffusion_truncated |= report.diffusion.truncated;
        for node in report
            .direct_callers
            .iter()
            .chain(report.transitive_callers.iter())
        {
            check_budget()?;
            callers
                .entry(node.id)
                .and_modify(|existing| {
                    existing.distance = existing.distance.min(node.distance);
                    existing.score = existing.score.max(node.score);
                })
                .or_insert_with(|| node.clone());
        }
        for linked_test in report.linked_tests {
            check_budget()?;
            let symbols = tests.entry(linked_test.path).or_default();
            for sym in linked_test.symbols {
                check_budget()?;
                symbols
                    .entry((sym.line, sym.name.clone(), sym.kind.clone()))
                    .and_modify(|existing| {
                        existing.distance = existing.distance.min(sym.distance);
                        existing.direct |= sym.direct;
                    })
                    .or_insert(sym);
            }
        }
    }

    check_budget()?;
    let mut callers: Vec<ImpactNode> = callers.into_values().collect();
    sort_nodes(&mut callers);
    let linked_tests = tests
        .into_iter()
        .map(|(path, symbols)| LinkedTest {
            path,
            symbols: symbols.into_values().collect(),
        })
        .collect();

    Ok(ChangedImpactReport {
        staged,
        diff_truncated,
        diffusion_truncated,
        unassessed_files,
        files,
        symbols: changed_symbols,
        callers,
        contracts: scope.collect(graph, false, check_budget)?,
        linked_tests,
    })
}

/// Render a git diff changed-symbols impact report as concise human-readable text.
#[must_use]
pub(crate) fn render_changed_human(report: &ChangedImpactReport, limit: usize) -> String {
    let mut out = String::new();
    let mode = if report.staged { "staged" } else { "unstaged" };
    let _ = writeln!(out, "changed files ({}, {mode}):", report.files.len());
    for (index, file) in report.files.iter().take(limit).enumerate() {
        let _ = write!(out, "  {}", file.path);
        if !file.ranges.is_empty() {
            let ranges = file
                .ranges
                .iter()
                .take(8)
                .map(|r| {
                    if r.deletion_anchor {
                        format!("del@{}", r.start_line)
                    } else if r.start_line == r.end_line {
                        format!("new:{}", r.start_line)
                    } else {
                        format!("new:{}-{}", r.start_line, r.end_line)
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(out, " ({ranges})");
        }
        if report.unassessed_files.binary_search(&index).is_ok() {
            out.push_str(" [impact not assessed]");
        }
        out.push('\n');
    }
    let _ = writeln!(out, "touched symbols ({}):", report.symbols.len());
    for target in report.symbols.iter().take(limit) {
        let _ = writeln!(
            out,
            "  {} ({}) {}:{}-{}",
            target.name, target.kind, target.path, target.line, target.end_line
        );
    }
    push_node_section(&mut out, "impacted callers", &report.callers, limit);
    let _ = writeln!(out, "contracts ({}):", report.contracts.len());
    for contract in report.contracts.iter().take(limit) {
        let _ = writeln!(
            out,
            "  {} {}:{} {}",
            contract.kind.as_str(),
            contract.path,
            contract.line,
            contract.signature
        );
    }
    let _ = writeln!(out, "linked tests ({}):", report.linked_tests.len());
    for test in report.linked_tests.iter().take(limit) {
        let _ = writeln!(out, "  {}", test.path);
        for sym in test.symbols.iter().take(limit) {
            let _ = writeln!(out, "    {} L{}", sym.name, sym.line);
        }
    }
    out.pop();
    out.push_str(&report.notes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_diff_uses_only_new_coordinates_and_accurate_deletion_gaps() {
        // 1. Insertion at top of file shifts lines down: untouched symbol at post-edit 30..35
        //    must NOT intersect `+1,20`.
        let ins_diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -0,0 +1,20 @@
+// header comment
";
        let files = parse_unified_diff(ins_diff);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/lib.rs");
        assert!(files[0].ranges[0].intersects_symbol(1, 5));
        assert!(!files[0].ranges[0].intersects_symbol(30, 35));

        // 2. Pure deletion of lines 1..20 shifts untouched symbol from 30..35 up to 10..15.
        //    Git emits `@@ -1,20 +0,0 @@`; post-edit 10..15 must NOT intersect!
        let del_top = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,20 +0,0 @@
-old
";
        let files = parse_unified_diff(del_top);
        assert!(!files[0].ranges[0].intersects_symbol(10, 15));

        // 3. Pure deletion inside a function body (post-edit 10..14, deleted after line 12 -> +12,0)
        //    intersects 10..14, while pure deletion after `}` at line 14 (+14,0) does NOT!
        let del_mid = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -13,1 +12,0 @@
-removed_stmt();
@@ -16,3 +14,0 @@
-fn removed_next() {}
";
        let files = parse_unified_diff(del_mid);
        assert_eq!(files[0].ranges.len(), 2);
        assert!(files[0].ranges[0].intersects_symbol(10, 14));
        assert!(!files[0].ranges[1].intersects_symbol(10, 14));

        // 4. Deleted file (`+++ /dev/null`) records file with zero post-edit ranges.
        let del_file = "\
diff --git a/src/gone.rs b/src/gone.rs
--- a/src/gone.rs
+++ /dev/null
@@ -1,5 +0,0 @@
-pub fn gone() {}
";
        let files = parse_unified_diff(del_file);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/gone.rs");
        assert_eq!(files[0].ranges, Vec::new());
    }

    #[test]
    fn hunk_body_cannot_change_active_path() {
        let files = parse_unified_diff(
            "diff --git a/lib.rs b/lib.rs\n--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 @@\n-old\n+++ b/wrong.rs\n@@ -8 +8 @@\n-old\n+new\n",
        );
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "lib.rs");
        assert_eq!(files[0].ranges.len(), 2);
    }
}

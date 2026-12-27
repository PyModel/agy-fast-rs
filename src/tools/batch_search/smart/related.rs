use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant as StdInstant};

use indexmap::IndexMap;
use regex::{Regex, RegexBuilder};

use crate::utils::exec_utils::{ExecOptions, exec_binary_async};
use crate::utils::fs_utils::{DEFAULT_IGNORE_DIRS, relative_path, resolve_path, to_posix_path};
use crate::utils::utf16::{cmp_utf16, js_trim, utf16_len};
use crate::utils::workspace_cache::format_did_you_mean_suffix_sync;

use super::super::content::{
    ContentSearchResult, FileMatches, run_content_search_in_process,
    run_fused_content_searches_in_process,
};
use super::super::git::non_interactive_git_env;
use super::super::{
    ExecutedQuerySection, OutputMode, QueryBudgetContext, SearchQuery, SearchQueryType,
};
use super::imports::{
    ImportWorkspace, SCAN_BUDGET_GAP, extract_relative_specifiers, find_ancestor_manifest,
    find_local_imports_sync, resolve_local_import_sync,
};
use super::{
    COCHANGE_LOCKFILES, IMPORT_LINE_RE, PY_FROM_LINE_RE, QUOTED_ANY_RE, QUOTED_REL_RE,
    STRIP_SRC_PREFIX_RE, is_comment_line, is_inside_dir, posix_basename, posix_dirname,
    posix_extname,
};

fn reverse_importer_needle(rel_target: &str) -> &str {
    let ext = posix_extname(rel_target);
    let stem = posix_basename(rel_target, &ext);
    let parent_dir = posix_dirname(rel_target);
    let parent = posix_basename(parent_dir, "");
    if (stem == "index" || stem == "__init__") && !parent.is_empty() && parent != "." {
        parent
    } else {
        stem
    }
}

fn build_reverse_importer_query(needle: &str) -> SearchQuery {
    SearchQuery {
        query_type: SearchQueryType::Text,
        pattern: needle.to_string(),
        path: None,
        cwd: None,
        glob: None,
        file_type: None,
        multiline: None,
        enclosing: None,
        dedup: None,
        group_noisy: None,
        output_mode: OutputMode::Content,
        sort_by: None,
        case_sensitive: None,
        context_lines: Some(serde_json::Value::from(0)),
        max_results: Some(serde_json::Value::from(200)),
    }
}

async fn filter_reverse_importers(
    files: Vec<FileMatches>,
    target_abs: &Path,
    rel_target: &str,
    cwd: &Path,
    needle: &str,
) -> Vec<String> {
    if files.is_empty() || needle.is_empty() {
        return Vec::new();
    }
    let seg_pat = format!(
        r"(?:^|[./:'\x22\\\s(]){}(?:$|[./:'\x22\\\s;,)])",
        regex::escape(needle)
    );
    let Ok(seg_re) = Regex::new(&seg_pat) else {
        return Vec::new();
    };
    let target_owned = target_abs.to_path_buf();
    let rel_owned = rel_target.to_string();
    let cwd_owned = cwd.to_path_buf();

    tokio::task::spawn_blocking(move || {
        let ws = ImportWorkspace::new(&cwd_owned);
        let mut importers = HashSet::new();
        for fm in files {
            if fm.file == rel_owned {
                continue;
            }
            let file_abs = resolve_path(&fm.file, Some(&cwd_owned));
            let from_dir = file_abs.parent().unwrap_or(&cwd_owned);
            for line in &fm.lines {
                if !line.is_match {
                    continue;
                }
                let t = js_trim(&line.text);
                if t.is_empty()
                    || is_comment_line(t, Some(&fm.file))
                    || !IMPORT_LINE_RE.as_ref().is_some_and(|re| re.is_match(t))
                {
                    continue;
                }
                let rel_specs: Vec<&str> = QUOTED_REL_RE
                    .as_ref()
                    .map(|re| {
                        re.captures_iter(t)
                            .filter_map(|c| c.get(1).map(|m| m.as_str()))
                            .collect()
                    })
                    .unwrap_or_default();
                if !rel_specs.is_empty() {
                    if rel_specs.iter().any(|sp| {
                        resolve_local_import_sync(sp, from_dir, &ws)
                            .is_some_and(|p| p == target_owned)
                    }) {
                        importers.insert(fm.file.clone());
                        break;
                    }
                    continue;
                }
                if PY_FROM_LINE_RE.as_ref().is_some_and(|re| re.is_match(t)) {
                    let py_specs = extract_relative_specifiers(t, ".py");
                    if py_specs.iter().any(|sp| {
                        resolve_local_import_sync(sp, from_dir, &ws)
                            .is_some_and(|p| p == target_owned)
                    }) {
                        importers.insert(fm.file.clone());
                        break;
                    }
                    continue;
                }
                let quoted: Vec<&str> = QUOTED_ANY_RE
                    .as_ref()
                    .map(|re| {
                        re.captures_iter(t)
                            .filter_map(|c| c.get(1).map(|m| m.as_str()))
                            .collect()
                    })
                    .unwrap_or_default();
                if !quoted.is_empty() {
                    if quoted.iter().any(|q| seg_re.is_match(q)) {
                        importers.insert(fm.file.clone());
                        break;
                    }
                    continue;
                }
                if seg_re.is_match(t) {
                    importers.insert(fm.file.clone());
                    break;
                }
            }
        }
        let mut list: Vec<String> = importers.into_iter().collect();
        list.sort_by(|a, b| cmp_utf16(a, b));
        list
    })
    .await
    .unwrap_or_default()
}

async fn find_reverse_importers(
    target_abs: &Path,
    rel_target: &str,
    cwd: &Path,
    base_cwd: &Path,
    search_root: &Path,
    budget: &QueryBudgetContext,
) -> (Vec<String>, Option<String>) {
    let needle = reverse_importer_needle(rel_target);
    if needle.is_empty() {
        return (Vec::new(), None);
    }
    let query = build_reverse_importer_query(needle);
    let found = run_content_search_in_process(&query, search_root, base_cwd, budget).await;
    let (files, note) = split_importer_search(found);
    let importers = filter_reverse_importers(files, target_abs, rel_target, cwd, needle).await;
    (importers, note)
}

/// Returns the matches of an importer search and a note on what the search does not cover.
fn split_importer_search(
    found: Result<ContentSearchResult, String>,
) -> (Vec<FileMatches>, Option<String>) {
    match found {
        Ok(found) if !found.incomplete() && !found.truncated => (found.files, None),
        Ok(found) => {
            let mut note = found.unsearched_note();
            if found.budget_exceeded {
                note.push_str("\n... [importer scan incomplete - scan budget reached]");
            } else if found.truncated && !found.reached_file_limit {
                note.push_str("\n... [importer scan incomplete - match limit reached]");
            }
            (found.files, Some(note))
        }
        Err(err) => (
            Vec::new(),
            Some(format!("\n[warning: importers not searched: {err}]")),
        ),
    }
}

fn find_matching_tests_sync(rel_target: &str, cwd: &Path) -> Vec<String> {
    let dir_raw = posix_dirname(rel_target);
    let dir = if dir_raw == "." { "" } else { dir_raw };
    let ext = posix_extname(rel_target);
    let stem = posix_basename(rel_target, &ext);
    if stem.is_empty() {
        return Vec::new();
    }
    let esc = regex::escape(stem);
    let common_alts =
        format!(r"{esc}\.(?:test|spec)\.[^.]+|test_{esc}\.py|{esc}_test\.py|{esc}_test\.go");
    let Ok(std_re) = RegexBuilder::new(&format!(r"^(?:{common_alts})$"))
        .case_insensitive(true)
        .build()
    else {
        return Vec::new();
    };
    let Ok(test_dir_re) = RegexBuilder::new(&format!(r"^(?:{common_alts}|{esc}[^/]*\.rs)$"))
        .case_insensitive(true)
        .build()
    else {
        return Vec::new();
    };
    let Ok(dunder_re) = RegexBuilder::new(&format!(r"^{esc}(?:\.(?:test|spec))?\.[^.]+$"))
        .case_insensitive(true)
        .build()
    else {
        return Vec::new();
    };
    let is_test_dir = |d: &str| -> bool {
        d.split('/')
            .any(|seg| matches!(seg, "test" | "tests" | "__tests__" | "spec" | "specs"))
    };
    let stripped = STRIP_SRC_PREFIX_RE
        .as_ref()
        .map_or_else(|| dir.to_string(), |re| re.replace(dir, "").into_owned());

    let mut dirs: IndexMap<String, bool> = IndexMap::new(); // true = dunder_re
    let mut add = |d: String, is_dunder: bool| {
        let c = d.trim_matches('/').to_string();
        dirs.entry(c).or_insert(is_dunder);
    };
    add(dir.to_string(), false);
    add(
        if dir.is_empty() {
            "__tests__".to_string()
        } else {
            format!("{dir}/__tests__")
        },
        true,
    );
    for root in ["test", "tests", "__tests__", "spec", "specs"] {
        let is_dunder = root == "__tests__";
        add(root.to_string(), is_dunder);
        if !stripped.is_empty() && stripped != dir {
            add(format!("{root}/{stripped}"), is_dunder);
        }
        if !dir.is_empty() {
            add(format!("{root}/{dir}"), is_dunder);
        }
    }
    let ws = ImportWorkspace::new(cwd);
    if let Some(crate_root) = find_ancestor_manifest(&ws.cwd.join(dir), &ws, "Cargo.toml")
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        let rel = to_posix_path(&relative_path(cwd, &crate_root));
        let tests_dir = if rel.is_empty() {
            "tests".to_string()
        } else {
            format!("{rel}/tests")
        };
        add(tests_dir, false);
    }

    let mut found: HashSet<String> = HashSet::new();
    let mut scan = |rel_dir: &str, re: &Regex| -> Vec<String> {
        let abs_dir = if rel_dir.is_empty() {
            cwd.to_path_buf()
        } else {
            resolve_path(rel_dir, Some(cwd))
        };
        if ws.contained_dir(&abs_dir).is_none() {
            return Vec::new();
        }
        let Ok(entries) = std::fs::read_dir(abs_dir) else {
            return Vec::new();
        };
        let mut subs = Vec::new();
        for ent in entries.flatten() {
            let Ok(ft) = ent.file_type() else {
                continue;
            };
            let name = ent.file_name().to_string_lossy().into_owned();
            if ft.is_file() && re.is_match(&name) {
                let rf = if rel_dir.is_empty() {
                    name
                } else {
                    format!("{rel_dir}/{name}")
                };
                if rf != rel_target {
                    found.insert(rf);
                }
            } else if ft.is_dir()
                && (rel_dir == "test" || rel_dir == "tests")
                && !name.starts_with('.')
            {
                subs.push(format!("{rel_dir}/{name}"));
            }
        }
        subs
    };

    let mut extra: Vec<String> = Vec::new();
    for (d, &is_dunder) in &dirs {
        let re = if is_dunder {
            &dunder_re
        } else if is_test_dir(d) {
            &test_dir_re
        } else {
            &std_re
        };
        for sub in scan(d, re) {
            if !dirs.contains_key(&sub) && extra.len() < 12 {
                extra.push(sub);
            }
        }
    }
    for d in extra {
        let re = if is_test_dir(&d) {
            &test_dir_re
        } else {
            &std_re
        };
        scan(&d, re);
    }

    let mut list: Vec<String> = found.into_iter().collect();
    list.sort_by(|a, b| cmp_utf16(a, b));
    list
}

fn is_ignored_cochange_path(
    rel_file: &str,
    target_ignored_dirs: &HashSet<String>,
    target_is_lockfile: bool,
) -> bool {
    let segs: Vec<&str> = rel_file.split('/').collect();
    let base = segs.last().copied().unwrap_or("").to_ascii_lowercase();
    if !target_is_lockfile && COCHANGE_LOCKFILES.contains(&base.as_str()) {
        return true;
    }
    for seg in segs.iter().take(segs.len().saturating_sub(1)) {
        let lower = seg.to_ascii_lowercase();
        if (DEFAULT_IGNORE_DIRS.contains(seg) || DEFAULT_IGNORE_DIRS.contains(lower.as_str()))
            && !target_ignored_dirs.contains(&lower)
        {
            return true;
        }
    }
    false
}

fn has_git_history_candidate(cwd: &Path) -> bool {
    if std::env::var_os("GIT_DIR").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    let mut cur = cwd;
    loop {
        let dot_git = cur.join(".git");
        if let Ok(meta) = std::fs::symlink_metadata(&dot_git) {
            if meta.is_file() {
                return true;
            }
            if meta.is_dir() && dot_git.join("HEAD").is_file() {
                return true;
            }
            return false;
        }
        let Some(parent) = cur.parent() else {
            return false;
        };
        if parent == cur {
            return false;
        }
        cur = parent;
    }
}

async fn find_git_cochanges(rel_target: &str, cwd: &Path, remaining_ms: u64) -> Vec<String> {
    if remaining_ms == 0 || !has_git_history_candidate(cwd) {
        return Vec::new();
    }
    let args: Vec<String> = crate::utils::fs_utils::HARDENED_GIT_CONFIG_ARGS
        .iter()
        .copied()
        .chain([
            "--no-pager",
            "log",
            "--no-ext-diff",
            "--no-textconv",
            "--relative",
            "--full-diff",
            "-n",
            "50",
            "--name-only",
            "--format=%x1e",
            "--",
            rel_target,
        ])
        .map(str::to_string)
        .collect();
    let opts = ExecOptions {
        cwd: Some(cwd.to_path_buf()),
        timeout_ms: Some(remaining_ms.min(1_500)),
        max_output_bytes: Some(512 * 1024),
        env: Some(non_interactive_git_env()),
        cancel: None,
    };
    let res = exec_binary_async("git", &args, &opts).await;
    if res.error.is_some() || res.timed_out || res.exit_code != Some(0) || res.stdout.is_empty() {
        return Vec::new();
    }
    let chunks: Vec<&str> = res.stdout.split('\x1e').skip(1).collect();
    if chunks.is_empty() {
        return Vec::new();
    }
    let target_segs: Vec<&str> = rel_target.split('/').collect();
    let target_is_lockfile = COCHANGE_LOCKFILES.contains(
        &target_segs
            .last()
            .copied()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
    );
    let target_ignored_dirs: HashSet<String> = target_segs
        .iter()
        .take(target_segs.len().saturating_sub(1))
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| DEFAULT_IGNORE_DIRS.contains(s.as_str()))
        .collect();

    let mut counts: HashMap<String, usize> = HashMap::new();
    for chunk in &chunks {
        let mut seen: HashSet<&str> = HashSet::new();
        for raw in chunk.split('\n') {
            let f = raw.strip_suffix('\r').unwrap_or(raw);
            if f.is_empty() || f == rel_target || seen.contains(f) {
                continue;
            }
            if is_ignored_cochange_path(f, &target_ignored_dirs, target_is_lockfile) {
                continue;
            }
            seen.insert(f);
            *counts.entry(f.to_string()).or_insert(0) += 1;
        }
    }

    let mut ranked: Vec<(String, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| cmp_utf16(&a.0, &b.0)));
    let chunk_count = chunks.len();
    let mut out = Vec::new();
    for (f, cnt) in ranked {
        if out.len() >= 5 {
            break;
        }
        let abs = resolve_path(&f, Some(cwd));
        if is_inside_dir(cwd, &abs) && std::fs::metadata(&abs).is_ok_and(|m| m.is_file()) {
            out.push(format!("{f} ({cnt}/{chunk_count})"));
        }
    }
    out
}

struct ResolvedRelatedTarget {
    cwd: PathBuf,
    target_abs: PathBuf,
    rel_target: String,
}

async fn resolve_related_target(
    pattern: &str,
    base_cwd: &Path,
) -> Result<ResolvedRelatedTarget, String> {
    let trimmed = js_trim(pattern);
    if trimmed.is_empty() {
        return Err("Related query 'pattern' must be a non-empty file path".to_string());
    }

    let raw_target = resolve_path(trimmed, Some(base_cwd));
    let raw_cwd = base_cwd.to_path_buf();
    let lexically_inside = is_inside_dir(&raw_cwd, &raw_target);

    let stat = match tokio::fs::metadata(&raw_target).await {
        Ok(s) => s,
        Err(err) => {
            if !lexically_inside {
                return Err(format!(
                    "Target file does not exist or is outside cwd: {trimmed}"
                ));
            }
            if err.kind() == std::io::ErrorKind::NotFound {
                let ta = raw_target.clone();
                let c = raw_cwd.clone();
                let call_stats = crate::utils::telemetry::current_call_stats();
                let hint = tokio::task::spawn_blocking(move || {
                    crate::utils::telemetry::with_sync_call_stats(call_stats, || {
                        format_did_you_mean_suffix_sync(&ta, &c, false)
                    })
                })
                .await
                .unwrap_or_default();
                return Err(format!("Target file does not exist: {trimmed}{hint}"));
            }
            return Err(format!("Cannot access target file '{trimmed}': {err}"));
        }
    };
    if !stat.is_file() {
        return Err(format!(
            "Target path is a directory, expected a file: {trimmed}"
        ));
    }

    // Always verify canonical containment so symlinks inside cwd cannot escape outside cwd.
    let rc = tokio::fs::canonicalize(base_cwd).await.ok();
    let rt = tokio::fs::canonicalize(&raw_target).await.ok();
    let (Some(rc), Some(rt)) = (rc, rt) else {
        return Err(format!(
            "Target file does not exist or is outside cwd: {trimmed}"
        ));
    };
    if !is_inside_dir(&rc, &rt) {
        return Err(format!("Target file must be inside cwd: {trimmed}"));
    }

    let (cwd, target_abs) = if lexically_inside {
        (raw_cwd, raw_target)
    } else {
        (rc, rt)
    };
    let rel_target = to_posix_path(&relative_path(&cwd, &target_abs));
    Ok(ResolvedRelatedTarget {
        cwd,
        target_abs,
        rel_target,
    })
}

fn render_related_section(
    header: String,
    (imports, imports_gap): (Vec<String>, Option<&'static str>),
    (imported_by, importers_note): (Vec<String>, Option<String>),
    tests: Vec<String>,
    co_changes: Vec<String>,
) -> ExecutedQuerySection {
    let secs: Vec<(&'static str, Vec<String>)> = vec![
        ("Imports:", imports),
        ("Imported by:", imported_by),
        ("Tests:", tests),
        ("Git co-change:", co_changes),
    ];

    let incomplete_empty = (imports_gap.is_some() || importers_note.is_some())
        && secs.iter().all(|(_, items)| items.is_empty());
    let importers_note = importers_note.unwrap_or_default();
    let render_fn = move |cb: usize, bb: usize| -> Option<String> {
        let bounded = cb < usize::MAX || bb < usize::MAX;
        let fmt = |cnts: &[usize]| -> String {
            let mut out = vec![header.clone()];
            for (i, (label, items)) in secs.iter().enumerate() {
                if items.is_empty() {
                    if let (0, Some(gap)) = (i, imports_gap) {
                        out.push(format!("{label} (incomplete - {gap})"));
                    } else {
                        out.push(format!("{label} (none)"));
                    }
                    continue;
                }
                let take_n = cnts.get(i).copied().unwrap_or(0);
                out.push((*label).to_string());
                for item in items.iter().take(take_n) {
                    out.push(format!("  {item}"));
                }
                if let (0, Some(gap)) = (i, imports_gap) {
                    out.push(format!("  ... (import scan incomplete - {gap})"));
                }
                if items.len() > take_n {
                    out.push(format!("  ... (+{} more)", items.len() - take_n));
                }
            }
            format!("{}{importers_note}", out.join("\n"))
        };

        let all_cnts: Vec<usize> = secs.iter().map(|(_, items)| items.len()).collect();
        let full = fmt(&all_cnts);
        if !bounded || (utf16_len(&full) <= cb && full.len() <= bb) {
            return Some(full);
        }
        let mut cnts = vec![0usize; secs.len()];
        let mut best = fmt(&cnts);
        if utf16_len(&best) > cb || best.len() > bb {
            return None;
        }
        loop {
            let mut moved = false;
            for i in 0..secs.len() {
                let len_i = secs.get(i).map_or(0, |(_, items)| items.len());
                let cur = cnts.get(i).copied().unwrap_or(0);
                if cur >= len_i {
                    continue;
                }
                if let Some(slot) = cnts.get_mut(i) {
                    *slot = cur + 1;
                }
                let cand = fmt(&cnts);
                if utf16_len(&cand) <= cb && cand.len() <= bb {
                    best = cand;
                    moved = true;
                } else if let Some(slot) = cnts.get_mut(i) {
                    *slot = cur;
                }
            }
            if !moved {
                break;
            }
        }
        Some(best)
    };

    let text = render_fn(usize::MAX, usize::MAX).unwrap_or_default();
    ExecutedQuerySection::with_custom_fit(text, Some(Box::new(render_fn)))
        .empty_scan(incomplete_empty)
}

pub(in super::super) async fn run_related_query(
    header: String,
    pattern: &str,
    base_cwd: &Path,
    search_root: &Path,
    budget: &QueryBudgetContext,
) -> Result<ExecutedQuerySection, String> {
    let resolved = resolve_related_target(pattern, base_cwd).await?;
    let remaining_ms = budget.remaining_ms();
    let imports_deadline = StdInstant::now() + Duration::from_millis(remaining_ms);

    let ta1 = resolved.target_abs.clone();
    let cwd1 = resolved.cwd.clone();
    let imports_fut =
        tokio::task::spawn_blocking(move || find_local_imports_sync(&ta1, &cwd1, imports_deadline));

    let rt3 = resolved.rel_target.clone();
    let cwd3 = resolved.cwd.clone();
    let tests_fut = tokio::task::spawn_blocking(move || find_matching_tests_sync(&rt3, &cwd3));

    let (imports_res, imported_by, tests_res, co_changes) = tokio::join!(
        imports_fut,
        find_reverse_importers(
            &resolved.target_abs,
            &resolved.rel_target,
            &resolved.cwd,
            base_cwd,
            search_root,
            budget
        ),
        tests_fut,
        find_git_cochanges(&resolved.rel_target, &resolved.cwd, remaining_ms),
    );
    let imports = imports_res.unwrap_or((Vec::new(), Some(SCAN_BUDGET_GAP)));
    let tests = tests_res.unwrap_or_default();
    Ok(render_related_section(
        header,
        imports,
        imported_by,
        tests,
        co_changes,
    ))
}

/// Fuses multiple `related` queries sharing one directory `search_root` so their
/// reverse-importer text scans share a single file walk and single file read pass.
pub(in super::super) async fn run_related_queries_fused(
    entries: Vec<(usize, String, String)>,
    base_cwd: &Path,
    search_root: &Path,
    budget: &QueryBudgetContext,
) -> Vec<(usize, Result<ExecutedQuerySection, String>)> {
    let mut out: Vec<Option<(usize, Result<ExecutedQuerySection, String>)>> =
        (0..entries.len()).map(|_| None).collect();
    let mut resolved_items: Vec<(usize, usize, String, ResolvedRelatedTarget)> = Vec::new();
    let mut reverse_queries: Vec<SearchQuery> = Vec::new();
    let mut query_slots: Vec<Option<usize>> = Vec::new();

    for (pos, (idx, header, pattern)) in entries.into_iter().enumerate() {
        match resolve_related_target(&pattern, base_cwd).await {
            Ok(target) => {
                let needle = reverse_importer_needle(&target.rel_target);
                let q_slot = if needle.is_empty() {
                    None
                } else {
                    let s = reverse_queries.len();
                    reverse_queries.push(build_reverse_importer_query(needle));
                    Some(s)
                };
                query_slots.push(q_slot);
                resolved_items.push((pos, idx, header, target));
            }
            Err(err) => {
                if let Some(slot) = out.get_mut(pos) {
                    *slot = Some((idx, Err(err)));
                }
            }
        }
    }

    if resolved_items.is_empty() {
        return out.into_iter().flatten().collect();
    }

    let remaining_ms = budget.remaining_ms();
    let imports_deadline = StdInstant::now() + Duration::from_millis(remaining_ms);

    let local_jobs: Vec<(PathBuf, PathBuf, String)> = resolved_items
        .iter()
        .map(|(_, _, _, t)| (t.target_abs.clone(), t.cwd.clone(), t.rel_target.clone()))
        .collect();
    let local_fut = tokio::task::spawn_blocking(move || {
        local_jobs
            .into_iter()
            .map(|(ta, c, rt)| {
                let imports = find_local_imports_sync(&ta, &c, imports_deadline);
                let tests = find_matching_tests_sync(&rt, &c);
                (imports, tests)
            })
            .collect::<Vec<_>>()
    });

    let reverse_fut = async {
        if reverse_queries.is_empty() {
            Vec::new()
        } else {
            run_fused_content_searches_in_process(
                &reverse_queries,
                search_root,
                base_cwd,
                false,
                budget,
            )
            .await
        }
    };

    let cochange_fut = async {
        let mut results = Vec::with_capacity(resolved_items.len());
        for (_, _, _, t) in &resolved_items {
            results.push(find_git_cochanges(&t.rel_target, &t.cwd, remaining_ms).await);
        }
        results
    };

    let (local_res, mut raw_reverse, all_cochanges) =
        tokio::join!(local_fut, reverse_fut, cochange_fut);
    let local_results = local_res.unwrap_or_default();

    for (i, (pos, idx, header, target)) in resolved_items.into_iter().enumerate() {
        let (imports, tests) = local_results
            .get(i)
            .cloned()
            .unwrap_or(((Vec::new(), Some(SCAN_BUDGET_GAP)), Vec::new()));
        let co_changes = all_cochanges.get(i).cloned().unwrap_or_default();
        let (files, note) = query_slots
            .get(i)
            .copied()
            .flatten()
            .and_then(|s| raw_reverse.get_mut(s))
            .map(|r| split_importer_search(std::mem::replace(r, Err(String::new()))))
            .unwrap_or_default();
        let needle = reverse_importer_needle(&target.rel_target);
        let imported_by = filter_reverse_importers(
            files,
            &target.target_abs,
            &target.rel_target,
            &target.cwd,
            needle,
        )
        .await;
        if let Some(slot) = out.get_mut(pos) {
            *slot = Some((
                idx,
                Ok(render_related_section(
                    header,
                    imports,
                    (imported_by, note),
                    tests,
                    co_changes,
                )),
            ));
        }
    }

    out.into_iter().flatten().collect()
}

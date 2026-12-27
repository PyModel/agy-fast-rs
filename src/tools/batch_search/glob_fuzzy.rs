//! `glob` and `fuzzy` query execution (`src/tools/batch-search.ts`).

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use crate::utils::fs_utils::{
    WalkOptions, WalkResult, glob_to_regex, relative_path, to_posix_path, walk_files_sync,
};
use crate::utils::fuzzy_match::rank_fuzzy_paths;
use crate::utils::utf16::{cmp_utf16, js_trim};

use super::content::{
    FileTypeMatcher, glob_targets_dir, relative_file, resolve_file_type_globs,
    should_include_hidden,
};
use super::{
    ExecutedQuerySection, ListedPath, PathListing, QueryBudgetContext, SearchQuery, clamp_usize_opt,
};

/// How many files a glob collects.
const MAX_GLOB_FILES: usize = 2_000;
/// The maximum that stands in for a `maxResults` that is not a number.
const DEFAULT_REQUESTED_FILES: usize = 80;
const OUT_OF_BUDGET: &str =
    "(no files matched before scan budget reached — narrow 'path' or 'glob')";
const REGEX_GLOB_HINT: &str = "(no files matched; hint: glob uses *, **, {a,b}, and ./pattern for top-level only — not regex syntax)";

type GlobMatcher = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

struct GlobFallbackPlan {
    match_fn: GlobMatcher,
    matched_note: String,
    empty_message: String,
}

fn has_glob_meta(s: &str) -> bool {
    s.contains(['*', '?', '[', ']', '{', '}'])
}

fn is_bare_keyword(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn has_regex_shorthand_escape(pattern: &str) -> bool {
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            continue;
        }
        if matches!(chars.peek(), Some('d' | 'w' | 's' | 'b')) {
            let _ = chars.next();
            // Treat `\d`/`\w`/`\s`/`\b` as regex only when followed by unambiguous regex syntax:
            // `+`, `)`, `]`, `$`, or a numeric `{n}`/`{n,m}` quantifier — never valid Windows path
            // segments or globs such as `.\src\*.ts`, `.\s*.ts`, `src\d?.rs`, or `src\s{a,b}.ts`.
            match chars.peek().copied() {
                Some('+' | ')' | ']' | '$') => return true,
                Some('{') => {
                    let _ = chars.next();
                    if chars.peek().is_some_and(char::is_ascii_digit) {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// True when `|` appears inside balanced parentheses (e.g. `*.(ts|tsx)` or `^[^/]+\.(ts|tsx)$`),
/// while allowing literal parenthesized path segments separated by top-level `|` (e.g. Next.js
/// route groups `app/(auth)/*.tsx|app/(public)/*.tsx`).
fn has_parenthesized_alternation(pattern: &str) -> bool {
    let mut depth = 0usize;
    let mut saw_pipe_at_depth: Vec<bool> = Vec::new();
    for ch in pattern.chars() {
        match ch {
            '(' => {
                depth += 1;
                saw_pipe_at_depth.push(false);
            }
            '|' if depth > 0 => {
                if let Some(last) = saw_pipe_at_depth.last_mut() {
                    *last = true;
                }
            }
            ')' if depth > 0 => {
                depth -= 1;
                if saw_pipe_at_depth.pop().unwrap_or(false) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn looks_like_regex_glob_pattern(pattern: &str) -> bool {
    if pattern.starts_with('^') || pattern.ends_with('$') {
        return true;
    }
    // Exclude `\?`, `\+`, and `\(` because on Windows `\` is a path separator before valid
    // glob/framework segments such as `src\?.rs`, `src\routes\+page.svelte`, and `app\(auth)`.
    if [".+", ".*\\.", "]+", ")+", "\\)"]
        .iter()
        .any(|tok| pattern.contains(tok))
    {
        return true;
    }
    has_regex_shorthand_escape(pattern) || has_parenthesized_alternation(pattern)
}

fn empty_glob_message(pattern: &str, is_negated: bool) -> &'static str {
    if !is_negated && looks_like_regex_glob_pattern(pattern) {
        REGEX_GLOB_HINT
    } else {
        "(no files matched)"
    }
}

fn glob_walk_max_depth(effective_pattern: &str, is_negated: bool, match_basename: bool) -> usize {
    let default_depth = WalkOptions::default().max_depth;
    if is_negated || match_basename {
        return default_depth;
    }
    let trimmed = effective_pattern.trim().replace('\\', "/");
    let normalized = trimmed.strip_prefix("./").unwrap_or(&trimmed);
    // Any `**` or character class (e.g. `[.-0]` or `[/]`) can match across directory separators.
    if normalized.contains("**") || normalized.contains('[') {
        return default_depth;
    }
    normalized.matches('/').count().min(default_depth)
}

fn pipe_alternation_terms(pattern: &str) -> Option<Vec<&str>> {
    if pattern.contains('{') || !pattern.contains('|') || looks_like_regex_glob_pattern(pattern) {
        return None;
    }
    let terms: Vec<&str> = pattern
        .split('|')
        .map(js_trim)
        .filter(|p| !p.is_empty())
        .collect();
    (terms.len() >= 2).then_some(terms)
}

pub(crate) fn has_glob_fallback_candidate(pattern: &str) -> bool {
    pipe_alternation_terms(pattern).is_some() || is_bare_keyword(pattern)
}

fn build_glob_fallback_plan(pattern: &str) -> Option<GlobFallbackPlan> {
    // Case 1: Simple alternation (`a|b|c`) accidentally passed to a glob query (skip full regex
    // patterns such as `^[^/]+\.(ts|tsx)$` so they get the direct glob-syntax hint instead).
    if let Some(terms) = pipe_alternation_terms(pattern) {
        let mut matchers: Vec<GlobMatcher> = Vec::new();
        for &term in &terms {
            if (has_glob_meta(term) || term.contains(['/', '\\']))
                && let Ok(re) = glob_to_regex(term)
            {
                let match_base = !term.contains(['/', '\\']);
                matchers.push(Arc::new(move |full_rel: &str, rel_posix: &str| {
                    glob_matches_candidate(&re, match_base, full_rel, rel_posix)
                }));
                continue;
            }
            let needle = term.to_lowercase();
            matchers.push(Arc::new(move |_full_rel: &str, rel_posix: &str| {
                rel_posix.to_lowercase().contains(&needle)
            }));
        }
        let all_bare = terms
            .iter()
            .all(|t| !has_glob_meta(t) && !t.contains(['/', '\\']));
        let joined = terms.join(",");
        let label = if all_bare {
            format!("**/*{{{joined}}}*")
        } else {
            format!("{{{joined}}}")
        };
        return Some(GlobFallbackPlan {
            match_fn: Arc::new(move |full_rel: &str, rel_posix: &str| {
                matchers.iter().any(|fn_ref| fn_ref(full_rel, rel_posix))
            }),
            matched_note: format!(
                "[note: exact glob matched 0 files; auto-expanded regex '|' to \"{label}\" (glob uses * and {{a,b}}, not |)]"
            ),
            empty_message: "(no files matched; hint: glob uses * and {a,b}, not regex |)"
                .to_string(),
        });
    }

    // Case 2: Bare keyword without glob wildcards, slashes, or extension dot (e.g. "proxy")
    if is_bare_keyword(pattern) {
        let needle = pattern.to_lowercase();
        return Some(GlobFallbackPlan {
            match_fn: Arc::new(move |_full_rel: &str, rel_posix: &str| {
                rel_posix.to_lowercase().contains(&needle)
            }),
            matched_note: format!(
                "[note: exact glob \"{pattern}\" matched 0 files; showing case-insensitive path matches for \"*{pattern}*\"]"
            ),
            empty_message: "(no files matched)".to_string(),
        });
    }

    None
}

fn lstat_mtime_ns(path: &Path) -> Option<i128> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => Some(i128::try_from(d.as_nanos()).unwrap_or(i128::MAX)),
        Err(err) => Some(-i128::try_from(err.duration().as_nanos()).unwrap_or(i128::MAX)),
    }
}

async fn list_walked_files(
    header: String,
    note: Option<&str>,
    walked: &WalkResult,
    search_root: &Path,
    base_cwd: &Path,
    requested_max: Option<usize>,
    sort_by: Option<&str>,
) -> PathListing {
    let rel_prefix = to_posix_path(&relative_path(base_cwd, search_root));
    let sorted_files: Vec<String> = if sort_by == Some("mtime") {
        let root_owned = search_root.to_path_buf();
        let files_owned = walked.files.clone();
        tokio::task::spawn_blocking(move || {
            let mut with_mtime: Vec<(String, Option<i128>)> = files_owned
                .into_iter()
                .map(|file| {
                    let mt = lstat_mtime_ns(&root_owned.join(&file));
                    (file, mt)
                })
                .collect();
            with_mtime.sort_by(|a, b| {
                let ord = match (a.1, b.1) {
                    (Some(va), Some(vb)) => vb.cmp(&va),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => Ordering::Equal,
                };
                ord.then_with(|| cmp_utf16(&a.0, &b.0))
            });
            with_mtime.into_iter().map(|(f, _)| f).collect()
        })
        .await
        .unwrap_or_else(|_| {
            let mut fallback = walked.files.clone();
            fallback.sort_by(|a, b| cmp_utf16(a, b));
            fallback
        })
    } else {
        let mut files = walked.files.clone();
        files.sort_by(|a, b| cmp_utf16(a, b));
        files
    };

    let shown = requested_max.unwrap_or(usize::MAX).min(sorted_files.len());
    let mut listing = PathListing {
        header: note.map_or_else(|| header.clone(), |note| format!("{header}\n{note}")),
        paths: sorted_files
            .iter()
            .take(shown)
            .map(|file| ListedPath {
                path: if rel_prefix.is_empty() || rel_prefix == "." {
                    file.clone()
                } else {
                    format!("{rel_prefix}/{file}")
                },
                count: None,
            })
            .collect(),
        count_unit: "",
        is_ranked: sort_by == Some("mtime"),
        is_requested: requested_max.is_some(),
        footer: String::new(),
    };
    if !walked.truncated && shown == sorted_files.len() {
        return listing;
    }

    let mut dir_counts: HashMap<String, usize> = HashMap::new();
    for f in sorted_files.iter().skip(shown) {
        let bucket = match f.find('/') {
            Some(slash) => format!("{}/", f.get(..slash).unwrap_or(f)),
            None => "(root)".to_string(),
        };
        *dir_counts.entry(bucket).or_insert(0) += 1;
    }
    let mut top_dirs: Vec<(String, usize)> = dir_counts.into_iter().collect();
    top_dirs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| cmp_utf16(&a.0, &b.0)));
    let top_dirs_str: Vec<String> = top_dirs
        .into_iter()
        .take(6)
        .map(|(dir, cnt)| format!("{dir} ({cnt})"))
        .collect();
    let total_label = if walked.truncated {
        format!("{}+", walked.files.len())
    } else {
        walked.files.len().to_string()
    };
    let dir_summary = if top_dirs_str.is_empty() {
        String::new()
    } else {
        format!("; omitted dirs: {}", top_dirs_str.join(", "))
    };
    let budget_note = if walked.timed_out || walked.dirs_truncated {
        "; scan budget reached — narrow 'path' or 'glob'"
    } else {
        ""
    };
    listing.footer =
        format!("\n... [truncated at {shown} of {total_label} files{dir_summary}{budget_note}]");
    listing
}

fn glob_matches_candidate(
    matcher: &regex::Regex,
    match_basename: bool,
    full_rel: &str,
    rel_from_root: &str,
) -> bool {
    if matcher.is_match(full_rel) || (rel_from_root != full_rel && matcher.is_match(rel_from_root))
    {
        return true;
    }
    if match_basename {
        let base = full_rel.rsplit('/').next().unwrap_or(full_rel);
        return matcher.is_match(base);
    }
    false
}

pub(super) async fn run_glob_query(
    header: String,
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    is_file_target: bool,
    budget: &QueryBudgetContext,
) -> Result<ExecutedQuerySection, String> {
    let incomplete = |header| {
        ExecutedQuerySection::from(PathListing::empty(header, OUT_OF_BUDGET)).empty_scan(true)
    };
    let requested_max = query
        .max_results
        .as_ref()
        .map(|max| clamp_usize_opt(Some(max), 1, 300, DEFAULT_REQUESTED_FILES));
    let trimmed = js_trim(&query.pattern);
    let pattern = if trimmed.is_empty() { "**/*" } else { trimmed };
    let is_negated = pattern.starts_with('!');
    let effective_pattern = if is_negated {
        let stripped = pattern.strip_prefix('!').unwrap_or(pattern);
        if stripped.is_empty() {
            return Err("Negated glob pattern must not be empty".to_string());
        }
        stripped
    } else {
        pattern
    };
    let matcher = glob_to_regex(effective_pattern)?;
    let type_globs = resolve_file_type_globs(query.file_type.as_deref())?;
    let matches_type = FileTypeMatcher::new(type_globs.as_deref())?;
    let match_basename = !effective_pattern.contains(['/', '\\']);
    let max_depth = glob_walk_max_depth(effective_pattern, is_negated, match_basename);
    let include_hidden = should_include_hidden(search_root, base_cwd, &[Some(pattern)]);

    if is_file_target {
        if !matches_type.matches_path(search_root) {
            return Ok(PathListing::empty(header, "(no files matched)").into());
        }
        let rel = relative_file(base_cwd, search_root);
        let hit = glob_matches_candidate(&matcher, match_basename, &rel, &rel);
        if if is_negated { !hit } else { hit } {
            return Ok(PathListing::single(header, rel).into());
        }
        if !is_negated && let Some(fallback) = build_glob_fallback_plan(pattern) {
            return Ok(if (fallback.match_fn)(&rel, &rel) {
                PathListing::single(format!("{header}\n{}", fallback.matched_note), rel)
            } else {
                PathListing::empty(header, &fallback.empty_message)
            }
            .into());
        }
        return Ok(
            PathListing::empty(header, empty_glob_message(effective_pattern, is_negated)).into(),
        );
    }

    let walk_remaining_ms = budget.effective_walk_timeout_ms();
    if walk_remaining_ms == 0 {
        return Ok(incomplete(header));
    }

    let pattern_owned = effective_pattern.to_string();
    let literal_override =
        !is_negated && !match_basename && !effective_pattern.contains(['*', '?', '[', '{', '}']);
    let root_owned = search_root.to_path_buf();
    let cwd_owned = base_cwd.to_path_buf();
    let dir_cache = budget.dir_cache.clone();
    let ignore_cache = budget.ignore_cache.clone();
    let max_dirs = budget.walk_max_dirs;
    let matches_type_arc = Arc::new(matches_type);
    let mt_clone = Arc::clone(&matches_type_arc);
    let pat_for_unignore = pattern_owned.clone();
    let rel_prefix = to_posix_path(&relative_path(base_cwd, search_root));
    let rel_prefix = if rel_prefix == "." {
        String::new()
    } else {
        rel_prefix
    };
    let rel_prefix_primary = rel_prefix.clone();

    let walked = tokio::task::spawn_blocking(move || {
        let filter = move |rel_posix: &str| -> bool {
            if !mt_clone.matches_rel(rel_posix) {
                return false;
            }
            let full_rel = if rel_prefix_primary.is_empty() {
                rel_posix.to_string()
            } else {
                format!("{rel_prefix_primary}/{rel_posix}")
            };
            let hit = glob_matches_candidate(&matcher, match_basename, &full_rel, rel_posix);
            if is_negated { !hit } else { hit }
        };
        let unignore = move |dir_name: &str, _rel: &str| -> bool {
            glob_targets_dir(&pat_for_unignore, dir_name)
        };
        walk_files_sync(
            &root_owned,
            &WalkOptions {
                max_files: MAX_GLOB_FILES,
                max_depth,
                include_hidden,
                timeout_ms: Some(walk_remaining_ms),
                max_dirs: Some(max_dirs),
                dir_cache: dir_cache.as_deref(),
                respect_gitignore: true,
                require_git_for_gitignore: false,
                ignore_cache: ignore_cache.as_deref(),
                ignore_boundary_root: Some(&cwd_owned),
                unignore_gitignore_dir: if is_negated { None } else { Some(&unignore) },
                file_filter_overrides_ignore: literal_override,
                file_filter: Some(&filter),
                ..WalkOptions::default()
            },
        )
    })
    .await
    .map_err(|e| format!("glob walk task failed: {e}"))?;
    walked.record_reuse();

    if !walked.files.is_empty() {
        return Ok(list_walked_files(
            header,
            None,
            &walked,
            search_root,
            base_cwd,
            requested_max,
            query.sort_by.as_deref(),
        )
        .await
        .into());
    }
    if walked.timed_out || walked.dirs_truncated {
        return Ok(incomplete(header));
    }

    if !is_negated && let Some(fallback) = build_glob_fallback_plan(&pattern_owned) {
        let fallback_remaining_ms = budget.effective_walk_timeout_ms();
        if fallback_remaining_ms == 0 {
            return Ok(incomplete(header));
        }
        let root_owned = search_root.to_path_buf();
        let cwd_owned = base_cwd.to_path_buf();
        let dir_cache = budget.dir_cache.clone();
        let ignore_cache = budget.ignore_cache.clone();
        let fb_match = Arc::clone(&fallback.match_fn);
        let mt_clone = Arc::clone(&matches_type_arc);
        let pat_for_unignore = pattern_owned;
        let fallback_walked = tokio::task::spawn_blocking(move || {
            let filter = move |rel_posix: &str| -> bool {
                if !mt_clone.matches_rel(rel_posix) {
                    return false;
                }
                let full_rel = if rel_prefix.is_empty() {
                    rel_posix.to_string()
                } else {
                    format!("{rel_prefix}/{rel_posix}")
                };
                fb_match(&full_rel, rel_posix)
            };
            let unignore = move |dir_name: &str, _rel: &str| -> bool {
                glob_targets_dir(&pat_for_unignore, dir_name)
            };
            walk_files_sync(
                &root_owned,
                &WalkOptions {
                    max_files: MAX_GLOB_FILES,
                    include_hidden,
                    timeout_ms: Some(fallback_remaining_ms),
                    max_dirs: Some(max_dirs),
                    dir_cache: dir_cache.as_deref(),
                    respect_gitignore: true,
                    require_git_for_gitignore: false,
                    ignore_cache: ignore_cache.as_deref(),
                    ignore_boundary_root: Some(&cwd_owned),
                    unignore_gitignore_dir: if is_negated { None } else { Some(&unignore) },
                    file_filter: Some(&filter),
                    ..WalkOptions::default()
                },
            )
        })
        .await
        .map_err(|e| format!("glob fallback walk task failed: {e}"))?;
        fallback_walked.record_reuse();

        if !fallback_walked.files.is_empty() {
            return Ok(list_walked_files(
                header,
                Some(&fallback.matched_note),
                &fallback_walked,
                search_root,
                base_cwd,
                requested_max,
                query.sort_by.as_deref(),
            )
            .await
            .into());
        }
        if fallback_walked.timed_out || fallback_walked.dirs_truncated {
            return Ok(incomplete(header));
        }
        return Ok(
            ExecutedQuerySection::from(PathListing::empty(header, &fallback.empty_message))
                .empty_scan(
                    walked.permission_denied_count > 0
                        || fallback_walked.permission_denied_count > 0,
                ),
        );
    }

    Ok(ExecutedQuerySection::from(PathListing::empty(
        header,
        empty_glob_message(effective_pattern, is_negated),
    ))
    .empty_scan(walked.permission_denied_count > 0))
}

pub(super) async fn run_fuzzy_query(
    header: String,
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    is_file_target: bool,
    budget: &QueryBudgetContext,
) -> Result<ExecutedQuerySection, String> {
    let section = |body: &str| ExecutedQuerySection::fixed(format!("{header}\n{body}"));
    let incomplete = || {
        section("(no files matched before scan budget reached — narrow 'path')").empty_scan(true)
    };
    let pattern = js_trim(&query.pattern);
    if pattern.is_empty() {
        return Err("Fuzzy pattern must not be blank".to_string());
    }
    let type_globs = resolve_file_type_globs(query.file_type.as_deref())?;
    let matches_type = FileTypeMatcher::new(type_globs.as_deref())?;
    let glob_negated = query.glob.as_deref().is_some_and(|g| g.starts_with('!'));
    let raw_glob = query
        .glob
        .as_deref()
        .map(|g| if glob_negated { &g[1..] } else { g });
    let glob_re = match raw_glob {
        Some(g) => Some(glob_to_regex(g)?),
        None => None,
    };
    let raw_glob_has_slash = raw_glob.is_some_and(|g| g.contains(['/', '\\']));
    let raw_glob_owned = raw_glob.map(str::to_string);
    let matches_candidate = Arc::new(move |rel_posix: &str| -> bool {
        if !matches_type.matches_rel(rel_posix) {
            return false;
        }
        let Some(re) = &glob_re else {
            return true;
        };
        let hit = re.is_match(rel_posix)
            || (!raw_glob_has_slash
                && re.is_match(rel_posix.rsplit('/').next().unwrap_or(rel_posix)));
        if glob_negated { !hit } else { hit }
    });

    let include_hidden = should_include_hidden(
        search_root,
        base_cwd,
        &[Some(pattern), query.glob.as_deref()],
    );
    let max_results = clamp_usize_opt(query.max_results.as_ref(), 1, 200, 30);
    let walk_remaining_ms = budget.effective_walk_timeout_ms();
    if !is_file_target && walk_remaining_ms == 0 {
        return Ok(incomplete());
    }

    let walked = if is_file_target {
        WalkResult {
            files: vec![search_root.to_string_lossy().into_owned()],
            ..WalkResult::default()
        }
    } else {
        let root_owned = search_root.to_path_buf();
        let cwd_owned = base_cwd.to_path_buf();
        let dir_cache = budget.dir_cache.clone();
        let ignore_cache = budget.ignore_cache.clone();
        let max_dirs = budget.walk_max_dirs;
        let mc_clone = Arc::clone(&matches_candidate);
        let pos_glob = if glob_negated { None } else { raw_glob_owned };
        let has_pos_glob = pos_glob.is_some();
        tokio::task::spawn_blocking(move || {
            let filter = move |rel_posix: &str| mc_clone(rel_posix);
            let unignore = move |dir_name: &str, _rel: &str| {
                pos_glob
                    .as_deref()
                    .is_some_and(|g| glob_targets_dir(g, dir_name))
            };
            walk_files_sync(
                &root_owned,
                &WalkOptions {
                    max_files: 8000,
                    include_hidden,
                    file_filter: Some(&filter),
                    file_filter_overrides_ignore: has_pos_glob,
                    timeout_ms: Some(walk_remaining_ms),
                    max_dirs: Some(max_dirs),
                    dir_cache: dir_cache.as_deref(),
                    respect_gitignore: true,
                    require_git_for_gitignore: false,
                    ignore_cache: ignore_cache.as_deref(),
                    ignore_boundary_root: Some(&cwd_owned),
                    unignore_gitignore_dir: if has_pos_glob { Some(&unignore) } else { None },
                    ..WalkOptions::default()
                },
            )
        })
        .await
        .map_err(|e| format!("fuzzy walk task failed: {e}"))?
    };
    walked.record_reuse();

    let candidates: Vec<String> = if !is_file_target && search_root == base_cwd {
        walked.files
    } else {
        walked
            .files
            .into_iter()
            .map(|file| {
                let abs = if is_file_target {
                    search_root.to_path_buf()
                } else {
                    search_root.join(&file)
                };
                relative_file(base_cwd, &abs)
            })
            .filter(|rel| !is_file_target || matches_candidate(rel))
            .collect()
    };

    let ranked = rank_fuzzy_paths(pattern, &candidates, max_results);
    let budget_hit = walked.timed_out || walked.dirs_truncated;
    if ranked.matches.is_empty() {
        if budget_hit {
            return Ok(incomplete());
        }
        let message = if walked.truncated {
            "(no files matched in first 8000 scanned files; narrow 'path' or 'fileType')"
        } else {
            "(no files matched)"
        };
        return Ok(
            section(message).empty_scan(walked.truncated || walked.permission_denied_count > 0)
        );
    }

    let body: Vec<&str> = ranked.matches.iter().map(|m| m.path.as_str()).collect();
    let budget_note = if budget_hit {
        "; scan budget reached — narrow 'path'"
    } else {
        ""
    };
    let footer = if walked.truncated || ranked.total_matched > max_results {
        format!(
            "\n... [truncated; showing {} files{budget_note}]",
            ranked.matches.len()
        )
    } else {
        String::new()
    };
    Ok(ExecutedQuerySection::fixed(format!(
        "{header}\n{}{footer}",
        body.join("\n")
    )))
}

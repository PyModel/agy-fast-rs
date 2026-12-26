use std::collections::{HashMap, HashSet};
use std::path::{Component, Path};
use std::sync::LazyLock;

use crate::utils::fs_utils::{
    DEFAULT_IGNORE_DIRS, WalkOptions, relative_path, resolve_path, to_posix_path, walk_files_sync,
};
use crate::utils::fuzzy_match::fuzzy_score_path;
use crate::utils::utf16::utf16_len;

const GENERIC_TOKENS: &[&str] = &[
    "index", "main", "test", "tests", "spec", "types", "utils", "util", "common", "helper",
    "helpers",
];

const AGENTS_DIR: &str = ".agents";
/// The walker lists `.agents` first, and in some repositories it alone uses up a whole walk.
static IGNORED_WITH_AGENTS_DIR: LazyLock<HashSet<String>> = LazyLock::new(|| {
    DEFAULT_IGNORE_DIRS
        .iter()
        .copied()
        .chain([AGENTS_DIR])
        .map(str::to_owned)
        .collect()
});

const SAME_NAME_SCORE: i64 = 2000;
const SAME_STEM_SCORE: i64 = 1850;

fn strip_ext(name: &str) -> &str {
    match name.rfind('.') {
        Some(idx) if idx > 0 => name.get(..idx).unwrap_or(name),
        _ => name,
    }
}

fn ext_of(name: &str) -> String {
    match name.rfind('.') {
        Some(idx) if idx > 0 => name.get(idx..).unwrap_or("").to_ascii_lowercase(),
        _ => String::new(),
    }
}

fn split_identifier_tokens(name: &str) -> Vec<String> {
    let stem = strip_ext(name);
    let chars: Vec<char> = stem.chars().collect();
    let mut spaced = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if i > 0 {
            let prev = chars.get(i - 1).copied().unwrap_or(' ');
            let next = chars.get(i + 1).copied().unwrap_or(' ');
            if ((prev.is_ascii_lowercase() || prev.is_ascii_digit()) && c.is_ascii_uppercase())
                || (prev.is_ascii_uppercase()
                    && c.is_ascii_uppercase()
                    && next.is_ascii_lowercase())
            {
                spaced.push(' ');
            }
        }
        spaced.push(c.to_ascii_lowercase());
    }
    spaced
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= 2)
        .map(str::to_string)
        .collect()
}

#[must_use]
pub fn bounded_edit_distance(a: &str, b: &str, max_dist: usize) -> usize {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let m = ac.len();
    let n = bc.len();
    if m.abs_diff(n) > max_dist {
        return max_dist + 1;
    }
    if ac == bc {
        return 0;
    }
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut prev2 = vec![0usize; n + 1];
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];
    for i in 1..=m {
        if let Some(c0) = curr.first_mut() {
            *c0 = i;
        }
        let mut row_min = i;
        let ai = ac.get(i - 1).copied().unwrap_or('\0');
        for j in 1..=n {
            let bj = bc.get(j - 1).copied().unwrap_or('\0');
            let cost = usize::from(ai != bj);
            let mut val = (prev.get(j).copied().unwrap_or(max_dist) + 1)
                .min(curr.get(j - 1).copied().unwrap_or(max_dist) + 1)
                .min(prev.get(j - 1).copied().unwrap_or(max_dist) + cost);
            if i > 1
                && j > 1
                && ai == bc.get(j - 2).copied().unwrap_or('\0')
                && ac.get(i - 2).copied().unwrap_or('\0') == bj
            {
                val = val.min(prev2.get(j - 2).copied().unwrap_or(max_dist) + 1);
            }
            if let Some(slot) = curr.get_mut(j) {
                *slot = val;
            }
            row_min = row_min.min(val);
        }
        if row_min > max_dist {
            return max_dist + 1;
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut curr);
    }
    prev.get(n).copied().unwrap_or(max_dist + 1)
}

fn score_basename_similarity(query_base: &str, cand_base: &str) -> i64 {
    let ql = query_base.to_lowercase();
    let cl = cand_base.to_lowercase();
    if ql == cl {
        return SAME_NAME_SCORE;
    }
    let q_stem = strip_ext(&ql);
    let c_stem = strip_ext(&cl);
    let q_ext = ext_of(&ql);
    let c_ext = ext_of(&cl);
    if utf16_len(q_stem) >= 2 && q_stem == c_stem {
        return SAME_STEM_SCORE;
    }
    let mut best = -1i64;
    let max_len = utf16_len(&ql).max(utf16_len(&cl));
    if (3..=64).contains(&max_len) {
        let allowed = (max_len * 35 / 100).clamp(1, 3);
        let dist = bounded_edit_distance(&ql, &cl, allowed);
        if dist <= allowed && max_len.saturating_sub(dist) >= 2 {
            best = best.max(1750 - i64::try_from(dist).unwrap_or(10) * 160);
        }
    }
    let max_stem = utf16_len(q_stem).max(utf16_len(c_stem));
    if (3..=64).contains(&max_stem) {
        let allowed = (max_stem * 35 / 100).clamp(1, 3);
        let dist = bounded_edit_distance(q_stem, c_stem, allowed);
        if dist <= allowed && max_stem.saturating_sub(dist) >= 2 {
            let ext_bonus = if !q_ext.is_empty() && q_ext == c_ext {
                60
            } else {
                0
            };
            best = best.max(1620 - i64::try_from(dist).unwrap_or(10) * 160 + ext_bonus);
        }
    }
    if utf16_len(&ql) >= 3 {
        let sub = fuzzy_score_path(query_base, cand_base);
        if sub >= 980 {
            best = best.max(sub + 200);
        }
        if utf16_len(q_stem) >= 3 {
            let stem_score = fuzzy_score_path(q_stem, c_stem);
            if stem_score >= 1020 {
                let ext_bonus = if !q_ext.is_empty() && q_ext == c_ext {
                    60
                } else {
                    0
                };
                best = best.max(stem_score + 140 + ext_bonus);
            }
        }
    }
    let qt = split_identifier_tokens(query_base);
    let ct = split_identifier_tokens(cand_base);
    if !qt.is_empty() && !ct.is_empty() {
        let cset: HashSet<&str> = ct.iter().map(String::as_str).collect();
        let shared: Vec<&str> = qt
            .iter()
            .map(String::as_str)
            .filter(|t| cset.contains(t))
            .collect();
        let meaningful: Vec<&str> = shared
            .iter()
            .copied()
            .filter(|t| t.len() >= 3 && !GENERIC_TOKENS.contains(t))
            .collect();
        let mut union = cset;
        for t in &qt {
            union.insert(t.as_str());
        }
        let same_ext = !q_ext.is_empty() && q_ext == c_ext;
        #[expect(clippy::cast_precision_loss, reason = "Jaccard ratio calculation")]
        let jaccard = if union.is_empty() {
            0.0
        } else {
            shared.len() as f64 / union.len() as f64
        };
        if meaningful.len() >= 2
            || (meaningful.len() == 1
                && meaningful.first().is_some_and(|m| m.len() >= 4)
                && same_ext
                && jaccard >= 0.34)
        {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "bounded 0..=200 Jaccard score"
            )]
            let j_pts = (jaccard * 200.0).round() as i64;
            best = best.max(
                1050 + i64::try_from(meaningful.len()).unwrap_or(0) * 90
                    + j_pts
                    + if same_ext { 50 } else { 0 },
            );
        }
    }
    best
}

/// A file or a directory of the workspace that a missing path could mean.
struct Candidate {
    rel: String,
    is_dir: bool,
}

/// Lists the files below `root`, and with `include_dirs` also the directories that hold them.
/// `prefix` is the path of `root` in the workspace.
fn list_candidates(
    root: &Path,
    prefix: &str,
    ignore_dirs: Option<&HashSet<String>>,
    include_hidden: bool,
    include_dirs: bool,
) -> Vec<Candidate> {
    let index = walk_files_sync(
        root,
        &WalkOptions {
            max_files: 20_000,
            max_dirs: Some(5_000),
            include_hidden,
            ignore_dirs,
            respect_gitignore: true,
            require_git_for_gitignore: true,
            timeout_ms: Some(40),
            ..WalkOptions::default()
        },
    );
    index.record_reuse();
    let mut dirs: HashSet<&str> = HashSet::new();
    if include_dirs {
        for file in &index.files {
            let mut rest = file.as_str();
            while let Some((parent, _)) = rest.rsplit_once('/') {
                if !dirs.insert(parent) {
                    break;
                }
                rest = parent;
            }
        }
    }
    let in_workspace = |rel: &str| {
        if prefix.is_empty() {
            rel.to_owned()
        } else {
            format!("{prefix}/{rel}")
        }
    };
    let dirs = dirs.into_iter().map(|rel| (rel, true));
    let files = index.files.iter().map(|rel| (rel.as_str(), false));
    dirs.chain(files)
        .map(|(rel, is_dir)| Candidate {
            rel: in_workspace(rel),
            is_dir,
        })
        .collect()
}

fn merge_best(best: &mut HashMap<String, i64>, scored: Vec<(String, i64)>) {
    for (path, score) in scored {
        best.entry(path)
            .and_modify(|e| *e = (*e).max(score))
            .or_insert(score);
    }
}

/// Whether a path without a file extension, which usually names a directory, could mean this
/// file: `src/lib` can mean `src/lib.rs`, but not `docs/library.md`.
fn may_name_file(target_base: &str, cand_base: &str) -> bool {
    !ext_of(target_base).is_empty()
        || ext_of(cand_base).is_empty()
        || strip_ext(cand_base).eq_ignore_ascii_case(target_base)
}

/// Scores `candidate` as a correction of `target_rel`. Returns `None` when they are not alike.
///
/// `likely_only` leaves out files that a path without an extension rarely means.
fn score_candidate(target_rel: &str, candidate: &Candidate, likely_only: bool) -> Option<i64> {
    let file_rel = candidate.rel.as_str();
    if file_rel == target_rel || file_rel.split('/').any(|s| s.eq_ignore_ascii_case(".git")) {
        return None;
    }
    let (query_dir, target_base) = target_rel.rsplit_once('/').unwrap_or(("", target_rel));
    let (cand_dir, cand_base) = file_rel.rsplit_once('/').unwrap_or(("", file_rel));
    if likely_only && !candidate.is_dir && !may_name_file(target_base, cand_base) {
        return None;
    }
    let base_score = score_basename_similarity(target_base, cand_base);
    if base_score < 0 {
        return (target_rel.contains('/') && utf16_len(target_rel) >= 6)
            .then(|| fuzzy_score_path(target_rel, file_rel))
            .filter(|&score| score >= 1030);
    }
    let has_whole_target = file_rel
        .strip_suffix(target_rel)
        .is_some_and(|parent| parent.ends_with('/'));
    let dir_bonus = if has_whole_target {
        // The path is right, but relative to another directory.
        240
    } else if query_dir.is_empty() || cand_dir.is_empty() {
        0
    } else if query_dir.eq_ignore_ascii_case(cand_dir) {
        220
    } else if fuzzy_score_path(query_dir, cand_dir) >= 950 {
        110
    } else if bounded_edit_distance(&query_dir.to_lowercase(), &cand_dir.to_lowercase(), 2) <= 2 {
        140
    } else {
        0
    };
    Some(base_score + dir_bonus)
}

/// Scores every candidate on several threads. The order of the result is not significant.
fn score_candidates(
    target_rel: &str,
    files: &[Candidate],
    likely_only: bool,
) -> Vec<(String, i64)> {
    let score = |files: &[Candidate]| -> Vec<(String, i64)> {
        files
            .iter()
            .filter_map(|file| {
                Some((
                    file.rel.clone(),
                    score_candidate(target_rel, file, likely_only)?,
                ))
            })
            .collect()
    };
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    let share = files.len().div_ceil(workers).max(250);
    std::thread::scope(|scope| {
        let mut shares = files.chunks(share);
        let own = shares.next().unwrap_or_default();
        let others: Vec<_> = shares.map(|part| scope.spawn(|| score(part))).collect();
        let mut scored = score(own);
        // A worker that failed only leaves its share out of the suggestions.
        scored.extend(
            others
                .into_iter()
                .flat_map(|w| w.join().unwrap_or_default()),
        );
        scored
    })
}

fn is_within_dir(root: &Path, cand: &Path) -> bool {
    let rel = relative_path(root, cand);
    !rel.as_os_str().is_empty()
        && !rel.is_absolute()
        && !rel.components().any(|c| matches!(c, Component::ParentDir))
}

pub(crate) fn suggest_similar_paths_sync(
    abs_target: &Path,
    base_cwd: &Path,
    max_suggestions: usize,
    allow_dirs: bool,
) -> Vec<String> {
    let resolved_cwd = resolve_path(&base_cwd.to_string_lossy(), None);
    let resolved_target = resolve_path(&abs_target.to_string_lossy(), None);
    if !is_within_dir(&resolved_cwd, &resolved_target) {
        return Vec::new();
    }
    let rel_posix = to_posix_path(&relative_path(&resolved_cwd, &resolved_target));
    if rel_posix.is_empty() || rel_posix.split('/').any(|s| s.eq_ignore_ascii_case(".git")) {
        return Vec::new();
    }
    let Some(target_base) = resolved_target.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    if target_base.is_empty() || target_base == "." || target_base == ".." {
        return Vec::new();
    }
    let include_hidden = target_base.starts_with('.')
        || rel_posix
            .split('/')
            .any(|s| s.starts_with('.') && s != ".agents");

    let mut tier1: Vec<(String, i64)> = Vec::new();
    if let Some(parent) = resolved_target.parent()
        && let Ok(entries) = std::fs::read_dir(parent)
    {
        let parent_rel = to_posix_path(&relative_path(&resolved_cwd, parent));
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.eq_ignore_ascii_case(".git") {
                continue;
            }
            if !include_hidden && name.starts_with('.') && name != ".agents" {
                continue;
            }
            let Ok(ft) = ent.file_type() else {
                continue;
            };
            if ft.is_dir() && (!allow_dirs || DEFAULT_IGNORE_DIRS.contains(name.as_str())) {
                continue;
            }
            if !ft.is_dir() && !ft.is_file() {
                continue;
            }
            let rel_cand = if parent_rel.is_empty() {
                name.clone()
            } else {
                format!("{parent_rel}/{name}")
            };
            if rel_cand == rel_posix {
                continue;
            }
            let score = score_basename_similarity(target_base, &name);
            if score >= 0 {
                tier1.push((rel_cand, score + 220));
            }
        }
    }
    if !tier1.is_empty() {
        tier1.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.0.len().cmp(&b.0.len()))
                .then_with(|| a.0.cmp(&b.0))
        });
        if tier1.first().is_some_and(|x| x.1 >= 1650) {
            return tier1
                .into_iter()
                .take(max_suggestions)
                .map(|(p, _)| p)
                .collect();
        }
    }

    let mut merged: HashMap<String, i64> = tier1.into_iter().collect();
    let in_agents_dir = rel_posix.split('/').any(|s| s == AGENTS_DIR);
    let ignored = (!in_agents_dir).then_some(&*IGNORED_WITH_AGENTS_DIR);
    let nearby = list_candidates(&resolved_cwd, "", ignored, include_hidden, allow_dirs);
    // A caller that does not take directories always means a file.
    merge_best(
        &mut merged,
        score_candidates(&rel_posix, &nearby, allow_dirs),
    );
    if merged.is_empty() && allow_dirs {
        merge_best(&mut merged, score_candidates(&rel_posix, &nearby, false));
    }
    if merged.is_empty() && !in_agents_dir {
        // Agent files are rarely what a project path means, so only the same name counts there.
        let agents_root = resolved_cwd.join(AGENTS_DIR);
        // A link can lead out of the workspace, and other walks do not follow links either.
        let is_real_dir = std::fs::symlink_metadata(&agents_root).is_ok_and(|meta| meta.is_dir());
        let agents = if is_real_dir {
            list_candidates(&agents_root, AGENTS_DIR, None, false, allow_dirs)
        } else {
            Vec::new()
        };
        let mut same_name = score_candidates(&rel_posix, &agents, allow_dirs);
        same_name.retain(|(_, score)| *score >= SAME_STEM_SCORE);
        merge_best(&mut merged, same_name);
    }
    let mut list: Vec<(String, i64)> = merged.into_iter().collect();
    list.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.len().cmp(&b.0.len()))
            .then_with(|| a.0.cmp(&b.0))
    });
    list.into_iter()
        .take(max_suggestions)
        .map(|(p, _)| p)
        .collect()
}

#[must_use]
pub(crate) fn format_did_you_mean_suffix_sync(
    abs_target: &Path,
    base_cwd: &Path,
    allow_dirs: bool,
) -> String {
    let suggestions = suggest_similar_paths_sync(abs_target, base_cwd, 3, allow_dirs);
    if suggestions.is_empty() {
        String::new()
    } else {
        format!(" (did you mean: {}?)", suggestions.join(", "))
    }
}

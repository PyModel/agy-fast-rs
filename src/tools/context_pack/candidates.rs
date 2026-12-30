//! Candidate discovery, RRF fusion (BM25 + CSR symbol match), and `hk-relax`
//! neighborhood expansion for `context_pack`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::tools::batch_search::content::{NoiseExcludeFlags, is_noise_excluded_basename};
use crate::tools::batch_search::dedup::{
    is_generated_path, is_low_entropy, is_noisy_path, tokenize_code_snippet,
};
use crate::utils::bm25::{
    Bm25Corpus, Bm25Hit, DEFAULT_RRF_K, fuse_rrf, prune_missing_files, score_bm25_chunk_groups,
    tokenize_code_terms,
};
use crate::utils::fs_utils::{
    DecodeTextBufferOptions, TextFileEncoding, WalkOptions, decode_text_buffer,
    read_regular_file_nofollow_bounded, relative_path, resolve_path, to_posix_path,
    walk_files_sync,
};
use crate::utils::revision::content_rev;
use crate::utils::utf16::is_js_whitespace;
use crate::utils::workspace_cache::call_graph::hk::{
    DEFAULT_DIFFUSION_TIME, DEFAULT_EPSILON, DiffusionConfig, DiffusionDirection, diffuse,
};
use crate::utils::workspace_cache::call_graph::schema::{
    CallGraph, is_type_declaration, normalize_path_filter,
};
use crate::utils::workspace_cache::{call_graph, content_sha256, norm_cache_path};

use super::scoring::{
    build_file_symbol_index, extract_identifier_tokens, extract_query_terms,
    match_hit_to_graph_symbol, score_symbol_direct_with_path_terms,
};

/// Maximum number of candidates passed into the QUBO matrix (`<= 200`).
pub(crate) const MAX_CANDIDATES: usize = 200;

const MAX_PRIMARY_CANDIDATES: usize = 160;
const MAX_SIGNATURE_FALLBACKS: usize = 40;
const MAX_LEXICAL_CANDIDATES: usize = 80;
const MAX_DIFFUSION_SEEDS: usize = 3;
const MAX_DIFFUSION_CANDIDATES: usize = 40;
const MAX_FULL_SNIPPET_LINES: usize = 120;
const SIGNATURE_FALLBACK_MIN_LINES: usize = 16;
const TYPE_DECL_FULL_MAX_LINES: usize = 60;
const MAX_WALK_FILES: usize = 8_000;
const MAX_WALK_DIRS: usize = 16_000;
const MAX_SOURCE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const GRAPH_BUILD_TIMEOUT_MS: u64 = 6_000;
const WALK_TIMEOUT_MS: u64 = 4_000;

const PACK_NOISE_EXCLUDES: NoiseExcludeFlags = NoiseExcludeFlags {
    exclude_lockfiles: true,
    exclude_minified: true,
    exclude_sourcemaps: true,
};

/// How a candidate snippet is rendered inside the packed output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnippetMode {
    Full,
    Signature,
}

impl SnippetMode {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Signature => "signature",
        }
    }
}

/// One scored context snippet candidate entering the QUBO packer.
#[derive(Debug, Clone)]
pub(crate) struct PackCandidate {
    pub(crate) symbol_id: Option<u32>,
    pub(crate) path: String,
    pub(crate) abs_path: PathBuf,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) signature: String,
    pub(crate) start_line: usize,
    pub(crate) end_line: usize,
    pub(crate) rev: String,
    pub(crate) read_only_utf16: bool,
    pub(crate) lines: Vec<String>,
    pub(crate) mode: SnippetMode,
    pub(crate) tokens: BTreeSet<String>,
    pub(crate) type_ref_tokens: BTreeSet<String>,
    pub(crate) relevance: f64,
    pub(crate) noisy: bool,
    pub(crate) generated: bool,
    pub(crate) low_entropy: bool,
}

/// Result of collecting and scoring candidates before QUBO solving.
pub(crate) struct CandidateCollection {
    pub(crate) candidates: Vec<PackCandidate>,
    pub(crate) graph: Arc<CallGraph>,
    pub(crate) dropped_boilerplate: usize,
    pub(crate) diffusion_visited: usize,
    pub(crate) scan: ScanStatus,
}

#[derive(Default)]
pub(crate) struct ScanStatus {
    pub(crate) truncated: bool,
    pub(crate) skipped_trailing_whitespace: bool,
    pub(crate) skipped_candidates: usize,
    pub(crate) permission_denied: bool,
}

struct CachedSourceFile {
    content_hash: [u8; 32],
    lines: Vec<String>,
    rev: String,
    read_only_utf16: bool,
}

struct SourceLoader {
    root: PathBuf,
    files: HashMap<String, Option<CachedSourceFile>>,
}

impl SourceLoader {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            files: HashMap::new(),
        }
    }

    fn load(&mut self, rel_path: &str) -> Option<&CachedSourceFile> {
        if !self.files.contains_key(rel_path) {
            let loaded = read_source_file(&self.root, rel_path);
            self.files.insert(rel_path.to_owned(), loaded);
        }
        self.files.get(rel_path).and_then(Option::as_ref)
    }
}

fn read_source_file(root: &Path, rel_path: &str) -> Option<CachedSourceFile> {
    // Indexed paths are literal. User-input resolution trims spaces and expands tildes.
    let abs_path = root.join(rel_path);
    let raw = read_regular_file_nofollow_bounded(&abs_path, MAX_SOURCE_FILE_BYTES, false).ok()?;
    let label = abs_path.display().to_string();
    let decoded = decode_text_buffer(
        &raw,
        &DecodeTextBufferOptions {
            decode_utf16: true,
            allow_legacy_encoding: true,
            file_path: Some(&label),
        },
    )
    .ok()?;
    let read_only_utf16 = matches!(
        decoded.encoding,
        TextFileEncoding::Utf16Le | TextFileEncoding::Utf16Be
    );
    let rev = if read_only_utf16 {
        String::new()
    } else {
        content_rev(&decoded.content)
    };
    let lines = decoded
        .content
        .split('\n')
        .map(|seg| seg.strip_suffix('\r').unwrap_or(seg).to_owned())
        .collect();
    Some(CachedSourceFile {
        content_hash: content_sha256(&raw),
        lines,
        rev,
        read_only_utf16,
    })
}

fn is_inside_dir(root: &Path, cand: &Path) -> bool {
    let rel = relative_path(root, cand);
    let s = to_posix_path(&rel);
    s != ".." && !s.starts_with("../") && !rel.is_absolute()
}

fn resolve_pack_root_and_scope(
    base_cwd: &Path,
    search_root: &Path,
    is_single_file: bool,
) -> (PathBuf, Option<String>) {
    if is_inside_dir(base_cwd, search_root) {
        let rel = normalize_path_filter(&to_posix_path(&relative_path(base_cwd, search_root)));
        let scope = if rel.is_empty() || rel == "." {
            None
        } else {
            Some(rel)
        };
        return (base_cwd.to_path_buf(), scope);
    }
    if is_single_file {
        let parent = search_root.parent().unwrap_or(base_cwd).to_path_buf();
        let scope = search_root
            .file_name()
            .map(|n| normalize_path_filter(&n.to_string_lossy()));
        (parent, scope)
    } else {
        (search_root.to_path_buf(), None)
    }
}

// Preserve the selected file when callers reuse a snippet path in apply_edits.
fn snippet_path(base_cwd: &Path, absolute: &Path) -> String {
    let path = to_posix_path(&relative_path(base_cwd, absolute));
    if path.starts_with(is_js_whitespace) || path.starts_with('~') {
        format!("./{path}")
    } else {
        path
    }
}

fn should_skip_noise_file(rel_posix: &str) -> bool {
    let base = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
    is_noise_excluded_basename(base, PACK_NOISE_EXCLUDES)
}

fn path_matches_scope(rel_path: &str, scope_prefix: Option<&str>) -> bool {
    let Some(prefix) = scope_prefix else {
        return true;
    };
    if prefix.is_empty() || prefix == "." {
        return true;
    }
    rel_path == prefix
        || rel_path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Collect and score up to `MAX_CANDIDATES` context snippets from BM25 + RRF + CSR `hk-relax`.
///
/// # Errors
/// Returns an error if `path_filter` does not exist or call-graph assembly fails.
pub(crate) fn collect_candidates(
    base_cwd: &Path,
    query: &str,
    path_filter: Option<&str>,
) -> Result<CandidateCollection, String> {
    let search_root = match path_filter {
        Some(raw) => {
            let resolved = resolve_path(raw, Some(base_cwd));
            if std::fs::metadata(&resolved).is_err() {
                return Err(format!("Error: pack path does not exist: {raw}"));
            }
            resolved
        }
        None => base_cwd.to_path_buf(),
    };
    let is_single_file = std::fs::metadata(&search_root).is_ok_and(|meta| meta.is_file());
    let (graph_root, scope_rel) =
        resolve_pack_root_and_scope(base_cwd, &search_root, is_single_file);

    let loaded_graph = call_graph::get_or_build(&graph_root, GRAPH_BUILD_TIMEOUT_MS)?;
    let graph = loaded_graph.graph;
    let mut truncated = loaded_graph.truncated;

    // Channel A: BM25 lexical scoring over walked workspace files (respecting .gitignore).
    let mut corpus = Bm25Corpus::default();
    let mut live_abs_keys: HashSet<String> = HashSet::new();
    if is_single_file {
        let rel = normalize_path_filter(&to_posix_path(&relative_path(&graph_root, &search_root)));
        if !should_skip_noise_file(&rel) {
            corpus.ingest_file(&graph_root, &search_root, &rel);
        }
    } else {
        let walked = walk_files_sync(
            &search_root,
            &WalkOptions {
                max_files: MAX_WALK_FILES,
                max_dirs: Some(MAX_WALK_DIRS),
                respect_gitignore: true,
                require_git_for_gitignore: true,
                ignore_boundary_root: Some(&graph_root),
                include_hidden: false,
                timeout_ms: Some(WALK_TIMEOUT_MS),
                ..WalkOptions::default()
            },
        );
        corpus.permission_denied = walked.permission_denied_count > 0;
        let walk_complete = !walked.timed_out && !walked.truncated && !walked.dirs_truncated;
        if !walk_complete {
            truncated = true;
        }
        let track_live = walk_complete && !corpus.permission_denied && scope_rel.is_none();
        if track_live {
            live_abs_keys.reserve(walked.files.len());
        }
        for rel_from_root in walked.files {
            let abs = search_root.join(&rel_from_root);
            if track_live {
                live_abs_keys.insert(norm_cache_path(&abs));
            }
            let rel_display =
                normalize_path_filter(&to_posix_path(&relative_path(&graph_root, &abs)));
            if should_skip_noise_file(&rel_display) {
                continue;
            }
            if !corpus.ingest_file(&graph_root, &abs, &rel_display) {
                break;
            }
        }
        if track_live && !corpus.budget_exceeded {
            prune_missing_files(&graph_root, &live_abs_keys);
        }
    }
    let scan = ScanStatus {
        truncated: truncated || corpus.budget_exceeded,
        skipped_trailing_whitespace: false,
        skipped_candidates: corpus.skipped_candidates,
        permission_denied: corpus.permission_denied,
    };
    let bm25_hits = score_bm25_chunk_groups(&corpus.chunk_groups, query, MAX_LEXICAL_CANDIDATES);
    drop(corpus);

    Ok(rank_candidates(
        query,
        base_cwd,
        &graph_root,
        scope_rel.as_deref(),
        graph,
        &bm25_hits,
        scan,
    ))
}

fn rank_candidates(
    query: &str,
    base_cwd: &Path,
    graph_root: &Path,
    scope_rel: Option<&str>,
    graph: Arc<CallGraph>,
    bm25_hits: &[Bm25Hit],
    mut scan: ScanStatus,
) -> CandidateCollection {
    let query_terms = extract_query_terms(query);
    // Channel B: Direct symbol matching over CSR CallGraph symbols.
    let by_file = build_file_symbol_index(&graph);
    let mut bm25_sym_ids: Vec<u32> = Vec::new();
    let mut seen_bm25_syms: HashSet<u32> = HashSet::new();
    let mut standalone_bm25_hits: Vec<Bm25Hit> = Vec::new();
    for hit in bm25_hits {
        if let Some(sym_id) = match_hit_to_graph_symbol(hit, &graph, &by_file) {
            if seen_bm25_syms.insert(sym_id) {
                bm25_sym_ids.push(sym_id);
            }
        } else {
            standalone_bm25_hits.push(hit.clone());
        }
    }

    let mut direct_scored: Vec<(u32, f64)> = Vec::new();
    if !query_terms.is_empty() {
        let mut path_terms_by_file: Vec<Option<Vec<String>>> = vec![None; graph.files.len()];
        for sym in &graph.symbols {
            let Some(file_idx) = usize::try_from(sym.file_id).ok() else {
                continue;
            };
            let Some(file) = graph.files.get(file_idx) else {
                continue;
            };
            if !path_matches_scope(&file.path, scope_rel) {
                continue;
            }
            let Some(slot) = path_terms_by_file.get_mut(file_idx) else {
                continue;
            };
            let path_terms = slot.get_or_insert_with(|| tokenize_code_terms(&file.path));
            let score = score_symbol_direct_with_path_terms(sym, path_terms, &query_terms);
            if score > 0.0 {
                direct_scored.push((sym.id, score));
            }
        }
    }
    direct_scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    direct_scored.truncate(MAX_LEXICAL_CANDIDATES);
    let direct_sym_ids: Vec<u32> = direct_scored.iter().map(|&(id, _)| id).collect();

    // Fuse BM25 + direct graph symbol rankings via Reciprocal Rank Fusion (RRF).
    let fused_syms = fuse_rrf(
        &[bm25_sym_ids.as_slice(), direct_sym_ids.as_slice()],
        DEFAULT_RRF_K,
        MAX_LEXICAL_CANDIDATES,
    );
    let max_fused = fused_syms
        .first()
        .map_or(1.0, |&(_, score)| score.max(1e-9));
    let mut lexical_by_sym: HashMap<u32, f64> = HashMap::with_capacity(fused_syms.len());
    for &(sym_id, score) in &fused_syms {
        lexical_by_sym.insert(sym_id, (score / max_fused).clamp(0.0, 1.0));
    }

    // Channel C: Local hk-relax diffusion from top <=3 non-generated lexical seeds.
    let mut seed_ids: Vec<u32> = Vec::new();
    for &(sym_id, _) in &fused_syms {
        if seed_ids.len() >= MAX_DIFFUSION_SEEDS {
            break;
        }
        let Some(meta) = graph.symbol_meta(sym_id) else {
            continue;
        };
        if !is_generated_path(&meta.path) && !is_noisy_path(&meta.path) {
            seed_ids.push(sym_id);
        }
    }
    if seed_ids.is_empty() {
        for &(sym_id, _) in &fused_syms {
            if seed_ids.len() >= MAX_DIFFUSION_SEEDS {
                break;
            }
            seed_ids.push(sym_id);
        }
    }

    let hk_cfg = DiffusionConfig::new(DiffusionDirection::Both)
        .with_time(DEFAULT_DIFFUSION_TIME)
        .with_epsilon(DEFAULT_EPSILON);
    let mut diffusion_by_sym: HashMap<u32, f64> = HashMap::new();
    let mut diffusion_visited = 0usize;
    for seed_id in seed_ids {
        if let Ok(diff) = diffuse(&graph, seed_id, &hk_cfg) {
            diffusion_visited = diffusion_visited.saturating_add(diff.visited);
            if diff.truncated {
                scan.truncated = true;
            }
            for (neighbor_id, score) in diff.scores {
                let Some(meta) = graph.symbol_meta(neighbor_id) else {
                    continue;
                };
                if !path_matches_scope(&meta.path, scope_rel) {
                    continue;
                }
                diffusion_by_sym
                    .entry(neighbor_id)
                    .and_modify(|cur| {
                        if score > *cur {
                            *cur = score;
                        }
                    })
                    .or_insert(score);
            }
        }
    }

    let mut ranked_diffusion: Vec<(u32, f64)> = diffusion_by_sym.into_iter().collect();
    ranked_diffusion.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked_diffusion.truncate(MAX_DIFFUSION_CANDIDATES);
    let max_diff = ranked_diffusion
        .first()
        .map_or(1.0, |&(_, score)| score.max(1e-9));
    let mut norm_diffusion: HashMap<u32, f64> = HashMap::with_capacity(ranked_diffusion.len());
    for &(sym_id, score) in &ranked_diffusion {
        norm_diffusion.insert(sym_id, (score / max_diff).clamp(0.0, 1.0));
    }

    // Materialize primary candidates first so signature fallbacks never evict distinct symbols.
    let mut source_cache = SourceLoader::new(graph_root);
    let mut primary_candidates: Vec<PackCandidate> = Vec::new();
    let mut dropped_boilerplate = 0usize;
    let mut all_sym_ids: Vec<u32> = fused_syms.iter().map(|&(id, _)| id).collect();
    for &(sym_id, _) in &ranked_diffusion {
        if !lexical_by_sym.contains_key(&sym_id) {
            all_sym_ids.push(sym_id);
        }
    }

    for sym_id in all_sym_ids {
        let Some(meta) = graph.symbol_meta(sym_id) else {
            continue;
        };
        let lexical = lexical_by_sym.get(&sym_id).copied().unwrap_or(0.0);
        let diffusion = norm_diffusion.get(&sym_id).copied().unwrap_or(0.0);
        let relevance = (0.75 * lexical + 0.55 * diffusion).max(0.05);
        let start_line = usize::try_from(meta.start_line).unwrap_or(1).max(1);
        let end_line = usize::try_from(meta.end_line)
            .unwrap_or(start_line)
            .max(start_line);
        let span_len = end_line.saturating_sub(start_line).saturating_add(1);
        // The graph and lexical index can each predate this source read.
        let Some(loaded) = source_cache.load(&meta.path).filter(|file| {
            usize::try_from(meta.file_id)
                .ok()
                .and_then(|idx| graph.files.get(idx))
                .is_some_and(|indexed| indexed.hash == hex::encode(file.content_hash))
        }) else {
            scan.truncated = true;
            continue;
        };
        let (lines, rev, read_only_utf16) = extract_lines_and_rev(
            loaded,
            start_line,
            end_line,
            span_len <= MAX_FULL_SNIPPET_LINES,
        );
        let body_text = if lines.is_empty() {
            meta.signature.clone()
        } else {
            lines.join("\n")
        };
        let low_entropy = is_low_entropy(&body_text);
        if low_entropy && lexical == 0.0 {
            dropped_boilerplate += 1;
            continue;
        }
        let noisy = is_noisy_path(&meta.path);
        let generated = is_generated_path(&meta.path);
        let tokens = tokenize_code_snippet(&body_text);
        let type_ref_tokens = extract_identifier_tokens(&body_text);
        let abs_path = graph_root.join(&meta.path);

        let primary_mode = if lexical > 0.0 {
            if span_len <= MAX_FULL_SNIPPET_LINES && !lines.is_empty() {
                SnippetMode::Full
            } else {
                SnippetMode::Signature
            }
        } else if is_type_declaration(&meta.kind)
            && span_len <= TYPE_DECL_FULL_MAX_LINES
            && !lines.is_empty()
        {
            SnippetMode::Full
        } else {
            SnippetMode::Signature
        };

        primary_candidates.push(PackCandidate {
            symbol_id: Some(sym_id),
            path: snippet_path(base_cwd, &abs_path),
            abs_path,
            name: meta.name,
            kind: meta.kind,
            signature: meta.signature,
            start_line,
            end_line,
            rev,
            read_only_utf16,
            lines,
            mode: primary_mode,
            tokens,
            type_ref_tokens,
            relevance,
            noisy,
            generated,
            low_entropy,
        });
    }

    // Add standalone BM25 chunks (e.g. YAML/TOML/Markdown or non-symbol windows).
    let max_standalone = standalone_bm25_hits
        .first()
        .map_or(1.0, |h| h.score.max(1e-9));
    for hit in standalone_bm25_hits.into_iter().take(24) {
        let lexical = (hit.score / max_standalone).clamp(0.0, 1.0) * 0.85;
        let relevance = (0.75 * lexical).max(0.05);
        let start_line = hit.start_line.max(1);
        let end_line = hit.end_line.max(start_line);
        let span_len = end_line.saturating_sub(start_line).saturating_add(1);
        let Some(loaded) = source_cache
            .load(&hit.rel_path)
            .filter(|file| file.content_hash == hit.content_hash)
        else {
            scan.truncated = true;
            continue;
        };
        let (lines, rev, read_only_utf16) = extract_lines_and_rev(
            loaded,
            start_line,
            end_line,
            span_len <= MAX_FULL_SNIPPET_LINES,
        );
        let body_text = if lines.is_empty() {
            hit.preview.clone()
        } else {
            lines.join("\n")
        };
        let low_entropy = is_low_entropy(&body_text);
        if low_entropy {
            dropped_boilerplate += 1;
            continue;
        }
        let abs_path = graph_root.join(&hit.rel_path);
        let mode = if span_len <= MAX_FULL_SNIPPET_LINES && !lines.is_empty() {
            SnippetMode::Full
        } else {
            SnippetMode::Signature
        };
        primary_candidates.push(PackCandidate {
            symbol_id: None,
            path: snippet_path(base_cwd, &abs_path),
            abs_path,
            name: hit
                .symbol_name
                .unwrap_or_else(|| format!("L{start_line}-{end_line}")),
            kind: hit.symbol_kind.unwrap_or_else(|| "chunk".to_owned()),
            signature: hit.preview,
            start_line,
            end_line,
            rev,
            read_only_utf16,
            lines,
            mode,
            tokens: tokenize_code_snippet(&body_text),
            type_ref_tokens: extract_identifier_tokens(&body_text),
            relevance,
            noisy: hit.is_noisy,
            generated: is_generated_path(&hit.rel_path),
            low_entropy,
        });
    }

    // Unlike leading whitespace, trailing whitespace cannot be protected by
    // a ./ prefix when the next tool trims its path argument.
    primary_candidates.retain(|candidate| {
        let trailing = candidate.path.ends_with(is_js_whitespace);
        scan.skipped_trailing_whitespace |= trailing;
        !trailing
    });
    sort_candidates(&mut primary_candidates);
    primary_candidates.truncate(MAX_PRIMARY_CANDIDATES);

    // Add capped signature fallback variants for large top-ranked Full candidates.
    let mut sig_fallbacks: Vec<PackCandidate> = Vec::new();
    for cand in &primary_candidates {
        if sig_fallbacks.len() >= MAX_SIGNATURE_FALLBACKS {
            break;
        }
        let span_len = cand
            .end_line
            .saturating_sub(cand.start_line)
            .saturating_add(1);
        if cand.mode == SnippetMode::Full && span_len >= SIGNATURE_FALLBACK_MIN_LINES {
            let mut variant = cand.clone();
            variant.mode = SnippetMode::Signature;
            sig_fallbacks.push(variant);
        }
    }

    let mut candidates = primary_candidates;
    candidates.extend(sig_fallbacks);
    sort_candidates(&mut candidates);
    candidates.truncate(MAX_CANDIDATES);

    CandidateCollection {
        candidates,
        graph,
        dropped_boilerplate,
        diffusion_visited,
        scan,
    }
}

fn sort_candidates(candidates: &mut [PackCandidate]) {
    candidates.sort_by(|a, b| {
        b.relevance
            .total_cmp(&a.relevance)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.start_line.cmp(&b.start_line))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| {
                u8::from(a.mode == SnippetMode::Signature)
                    .cmp(&u8::from(b.mode == SnippetMode::Signature))
            })
    });
}

fn extract_lines_and_rev(
    file: &CachedSourceFile,
    start_line: usize,
    end_line: usize,
    want_lines: bool,
) -> (Vec<String>, String, bool) {
    let lines = if want_lines {
        let start_idx = start_line.saturating_sub(1);
        let end_idx = end_line.min(file.lines.len());
        if start_idx < end_idx {
            file.lines
                .get(start_idx..end_idx)
                .map_or_else(Vec::new, ToOwned::to_owned)
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    (lines, file.rev.clone(), file.read_only_utf16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_sources_do_not_inherit_old_graph_or_lexical_labels()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let rust = root.join("billing.rs");
        let plain = root.join("notes.txt");
        std::fs::write(&rust, "pub fn billing_total() -> usize { 42 }\n")?;
        std::fs::write(&plain, "billing total is calculated from the item price")?;
        let graph = call_graph::get_or_build(root, GRAPH_BUILD_TIMEOUT_MS)?.graph;
        assert!(graph.symbols.iter().any(|s| s.name == "billing_total"));
        let mut corpus = Bm25Corpus::default();
        assert!(corpus.ingest_file(root, &plain, "notes.txt"));
        let hits = score_bm25_chunk_groups(&corpus.chunk_groups, "billing total", 1);
        assert_eq!(hits.len(), 1);
        std::fs::write(&rust, "pub fn other_function() -> usize { 17 }\n")?;
        std::fs::write(&plain, "unrelated notes about another project")?;
        let result = rank_candidates(
            "billing total",
            root,
            root,
            None,
            graph,
            &hits,
            ScanStatus::default(),
        );
        assert!(result.candidates.is_empty(), "{:?}", result.candidates);
        assert!(result.scan.truncated);
        Ok(())
    }
}

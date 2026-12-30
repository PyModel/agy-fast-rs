//! Pure-Rust code-aware BM25 lexical ranking, Reciprocal Rank Fusion (RRF),
//! and bounded (`<= 16 MiB`) fingerprint-validated workspace chunk caching.
//!
//! Uses standard Robertson/Zaragoza BM25 (`k1 = 1.2`, `b = 0.75`) with
//! identifier-aware tokenization (`snake_case`, `camelCase`, acronym splits),
//! exact 3x symbol-name boosting, 1.5x path-stem boosting, unweighted raw
//! document-length normalization, and 40-line sliding-window fallback.

mod cache;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::Hash;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use crate::outliners::SymbolEntry;
use crate::tools::batch_search::dedup::{is_noisy_path, tokenize_code_snippet};
pub use crate::utils::code_tokens::tokenize_code_terms;

use cache::{Bm25LoadOutcome, load_or_index_file_chunks_detailed};
pub(crate) use cache::{clear_cache, invalidate_paths, prune_missing_files};

/// Robertson/Zaragoza BM25 term-frequency saturation parameter.
pub const BM25_K1: f64 = 1.2;
/// Robertson/Zaragoza BM25 document-length normalization parameter.
pub const BM25_B: f64 = 0.75;
/// Cormack et al. Reciprocal Rank Fusion smoothing constant.
pub const DEFAULT_RRF_K: f64 = 60.0;

const SYMBOL_NAME_BOOST: f32 = 3.0;
const PATH_STEM_BOOST: f32 = 1.5;
const FALLBACK_WINDOW_LINES: usize = 40;
const FALLBACK_WINDOW_STRIDE: usize = 30;

#[expect(
    clippy::cast_precision_loss,
    reason = "bounded corpus/rank counts fit cleanly in f64 mantissa"
)]
const fn usize_to_f64(value: usize) -> f64 {
    value as f64
}

#[expect(
    clippy::cast_precision_loss,
    reason = "bounded chunk token counts fit cleanly in f32 mantissa"
)]
const fn usize_to_f32(value: usize) -> f32 {
    value as f32
}

/// Generalized Reciprocal Rank Fusion over one or more ranked ID lists.
/// Each list contributes `1.0 / (k + rank_1based)` per occurrence (first rank per list wins).
#[must_use]
pub fn fuse_rrf<K: Eq + Hash + Clone + Ord>(
    rankings: &[&[K]],
    k: f64,
    limit: usize,
) -> Vec<(K, f64)> {
    if limit == 0 || rankings.is_empty() {
        return Vec::new();
    }
    let smoothing = if k.is_finite() && k > 0.0 {
        k
    } else {
        DEFAULT_RRF_K
    };
    let mut scores: HashMap<K, f64> = HashMap::new();
    for list in rankings {
        let mut seen = std::collections::HashSet::with_capacity(list.len());
        for (idx, key) in list.iter().enumerate() {
            if !seen.insert(key) {
                continue;
            }
            let contribution = 1.0 / (smoothing + usize_to_f64(idx + 1));
            *scores.entry(key.clone()).or_insert(0.0) += contribution;
        }
    }
    let mut ranked: Vec<(K, f64)> = scores.into_iter().collect();
    ranked.sort_by(|(ka, sa), (kb, sb)| sb.total_cmp(sa).then_with(|| ka.cmp(kb)));
    ranked.truncate(limit);
    ranked
}

const MAX_BM25_QUERY_CORPUS_BYTES: usize = 16 * 1024 * 1024;

/// Per-query retention is bounded independently of workspace cache eviction.
#[derive(Default)]
pub(crate) struct Bm25Corpus {
    pub(crate) chunk_groups: Vec<Arc<[CachedBm25Chunk]>>,
    live_corpus_bytes: usize,
    pub(crate) budget_exceeded: bool,
    pub(crate) permission_denied: bool,
    pub(crate) skipped_candidates: usize,
    pub(crate) skipped_binary: bool,
}

impl Bm25Corpus {
    fn admit(&mut self, chunks: Arc<[CachedBm25Chunk]>, approx_bytes: usize) -> bool {
        let total = self.live_corpus_bytes.saturating_add(approx_bytes);
        if total > MAX_BM25_QUERY_CORPUS_BYTES {
            self.budget_exceeded = true;
            return false;
        }
        self.live_corpus_bytes = total;
        self.chunk_groups.push(chunks);
        true
    }

    pub(crate) fn ingest_file(&mut self, root: &Path, abs: &Path, rel: &str) -> bool {
        match load_or_index_file_chunks_detailed(root, abs, rel) {
            Bm25LoadOutcome::Loaded {
                chunks,
                approx_bytes,
            } => {
                return self.admit(chunks, approx_bytes);
            }
            Bm25LoadOutcome::Binary => self.skipped_binary = true,
            Bm25LoadOutcome::SkippedPermissionDenied => {
                self.permission_denied = true;
            }
            Bm25LoadOutcome::SkippedOversized
            | Bm25LoadOutcome::SkippedSymlink
            | Bm25LoadOutcome::SkippedUnreadable => {
                self.skipped_candidates = self.skipped_candidates.saturating_add(1);
            }
        }
        true
    }
}

/// One indexed symbol or sliding-window chunk stored in the BM25 cache.
#[derive(Debug, Clone)]
pub(crate) struct CachedBm25Chunk {
    pub(crate) content_hash: [u8; 32],
    pub(crate) rel_path: String,
    pub(crate) symbol_name: Option<String>,
    pub(crate) symbol_kind: Option<String>,
    pub(crate) start_line: usize,
    pub(crate) end_line: usize,
    pub(crate) preview: String,
    pub(crate) snippet_lines: Vec<String>,
    /// Sorted unique code-snippet tokens derived from the complete chunk body for dedup.
    pub(crate) dedup_tokens: Arc<[String]>,
    pub(crate) is_noisy: bool,
    /// Strictly ascending by term (populated from a `BTreeMap`).
    pub(crate) term_weights: Vec<(String, f32)>,
    /// Unweighted raw body token count used for BM25 length normalization (`dl`).
    pub(crate) doc_len: f32,
}

impl CachedBm25Chunk {
    pub(super) fn approx_bytes(&self) -> usize {
        let snippet_bytes: usize = self
            .snippet_lines
            .iter()
            .map(|s| s.len().saturating_add(std::mem::size_of::<String>()))
            .sum();
        let dedup_bytes: usize = self
            .dedup_tokens
            .iter()
            .map(|s| s.len().saturating_add(std::mem::size_of::<String>()))
            .sum();
        let terms: usize = self
            .term_weights
            .iter()
            .map(|(t, _)| t.len().saturating_add(std::mem::size_of::<(String, f32)>()))
            .sum();
        std::mem::size_of::<Self>()
            .saturating_add(self.rel_path.len())
            .saturating_add(self.symbol_name.as_ref().map_or(0, String::len))
            .saturating_add(self.symbol_kind.as_ref().map_or(0, String::len))
            .saturating_add(self.preview.len())
            .saturating_add(snippet_bytes)
            .saturating_add(dedup_bytes)
            .saturating_add(terms)
    }
}

/// Ranked BM25 hit returned to `batch_search` (`type: "bm25"`) and `context_pack`.
#[derive(Debug, Clone)]
pub(crate) struct Bm25Hit {
    pub(crate) content_hash: [u8; 32],
    pub(crate) rel_path: String,
    pub(crate) symbol_name: Option<String>,
    pub(crate) symbol_kind: Option<String>,
    pub(crate) start_line: usize,
    pub(crate) end_line: usize,
    pub(crate) preview: String,
    pub(crate) snippet_lines: Vec<String>,
    pub(crate) dedup_tokens: Arc<[String]>,
    pub(crate) is_noisy: bool,
    pub(crate) score: f64,
}

/// Outcome of deadline-aware BM25 chunk scoring.
#[derive(Debug, Clone)]
pub(crate) struct Bm25ScoreResult {
    pub(crate) hits: Vec<Bm25Hit>,
    pub(crate) timed_out: bool,
}

fn path_stem_terms(rel_path: &str) -> Vec<String> {
    let without_ext = Path::new(rel_path)
        .with_extension("")
        .to_string_lossy()
        .into_owned();
    tokenize_code_terms(&without_ext)
}

struct ChunkFileCtx<'a> {
    content_hash: [u8; 32],
    rel_path: &'a str,
    path_terms: &'a [String],
    lines: &'a [String],
    noisy: bool,
}

fn build_chunk(
    ctx: &ChunkFileCtx<'_>,
    symbol_name: Option<String>,
    symbol_kind: Option<String>,
    start_line: usize,
    end_line: usize,
) -> CachedBm25Chunk {
    let slice_start = start_line.saturating_sub(1).min(ctx.lines.len());
    let slice_end = end_line.min(ctx.lines.len());
    let body_slice = ctx.lines.get(slice_start..slice_end).unwrap_or(&[]);

    // Track unweighted raw body token count so field boosts never inflate BM25 `dl`.
    let mut tf: BTreeMap<String, f32> = BTreeMap::new();
    let mut raw_body_tokens = 0usize;
    for line in body_slice {
        for term in tokenize_code_terms(line) {
            raw_body_tokens = raw_body_tokens.saturating_add(1);
            *tf.entry(term).or_insert(0.0) += 1.0;
        }
    }

    // A symbol span can begin with decorators. Replace the weight already counted
    // for each name token, leaving any additional body occurrences at 1x.
    if let Some(ref sym) = symbol_name {
        let mut name_counts = BTreeMap::new();
        for term in tokenize_code_terms(sym) {
            *name_counts.entry(term).or_insert(0.0) += 1.0;
        }
        for (term, count) in name_counts {
            let weight = tf.entry(term).or_default();
            *weight = (*weight - count).max(0.0) + count * SYMBOL_NAME_BOOST;
        }
    }

    for term in ctx.path_terms {
        *tf.entry(term.clone()).or_insert(0.0) += PATH_STEM_BOOST;
    }

    let preview = body_slice
        .iter()
        .find(|line| !line.trim().is_empty())
        .map_or_else(String::new, |line| line.trim().to_owned());
    let snippet_lines: Vec<String> = body_slice
        .iter()
        .take(8)
        .map(|line| line.trim_end().to_owned())
        .collect();
    let mut dedup_set = BTreeSet::new();
    for line in body_slice {
        dedup_set.extend(tokenize_code_snippet(line));
    }
    let dedup_tokens: Arc<[String]> = dedup_set.into_iter().collect::<Vec<_>>().into();
    let doc_len = usize_to_f32(raw_body_tokens.max(1));
    let term_weights: Vec<(String, f32)> = tf.into_iter().collect();

    CachedBm25Chunk {
        content_hash: ctx.content_hash,
        rel_path: ctx.rel_path.to_owned(),
        symbol_name,
        symbol_kind,
        start_line,
        end_line,
        preview,
        snippet_lines,
        dedup_tokens,
        is_noisy: ctx.noisy,
        term_weights,
        doc_len,
    }
}

fn push_window_chunks(
    ctx: &ChunkFileCtx<'_>,
    range_start: usize,
    range_end: usize,
    chunks: &mut Vec<CachedBm25Chunk>,
) {
    let mut start = range_start;
    while start <= range_end {
        let end = start
            .saturating_add(FALLBACK_WINDOW_LINES - 1)
            .min(range_end);
        chunks.push(build_chunk(ctx, None, None, start, end));
        if end == range_end {
            break;
        }
        start = start.saturating_add(FALLBACK_WINDOW_STRIDE);
    }
}

pub(super) fn chunk_file_for_bm25_with_symbols(
    rel_path: &str,
    lines: &[String],
    symbols: Vec<SymbolEntry>,
    generated_header: bool,
    content_hash: [u8; 32],
) -> Vec<CachedBm25Chunk> {
    let path_terms = path_stem_terms(rel_path);
    let ctx = ChunkFileCtx {
        content_hash,
        rel_path,
        path_terms: &path_terms,
        lines,
        noisy: generated_header || is_noisy_path(rel_path),
    };
    let mut chunks = Vec::new();
    let mut covered = vec![false; lines.len()];
    for sym in symbols {
        let start = sym.start_line.max(1);
        let end = sym.end_line.max(start).min(lines.len());
        if start > lines.len() {
            continue;
        }
        if let Some(span) = covered.get_mut(start.saturating_sub(1)..end) {
            span.fill(true);
        }
        chunks.push(build_chunk(
            &ctx,
            Some(sym.name),
            Some(sym.kind),
            start,
            end,
        ));
    }

    if chunks.is_empty() {
        if !lines.is_empty() {
            push_window_chunks(&ctx, 1, lines.len(), &mut chunks);
        }
        return chunks;
    }

    // Index contiguous lines outside extracted symbols (file headers, imports, module docs,
    // top-level comments) so symbols keep 3x boosting without hiding surrounding lines.
    let mut idx = 0usize;
    while idx < covered.len() {
        if covered[idx] {
            idx += 1;
            continue;
        }
        let run_start = idx;
        while idx < covered.len() && !covered[idx] {
            idx += 1;
        }
        let has_content = lines
            .get(run_start..idx)
            .is_some_and(|slice| slice.iter().any(|line| !line.trim().is_empty()));
        if has_content {
            push_window_chunks(&ctx, run_start + 1, idx, &mut chunks);
        }
    }
    chunks.sort_by(|a, b| {
        a.start_line
            .cmp(&b.start_line)
            .then_with(|| a.end_line.cmp(&b.end_line))
            .then_with(|| a.symbol_name.is_none().cmp(&b.symbol_name.is_none()))
    });
    chunks
}

/// Chunk one decoded file into symbol-aligned chunks, falling back to 40-line sliding windows
/// when the outliner produces no symbols (e.g., Markdown, YAML, plain text).
#[cfg(test)]
pub(crate) fn chunk_file_for_bm25(
    abs_label: &str,
    rel_path: &str,
    lines: &[String],
) -> Vec<CachedBm25Chunk> {
    let symbols = crate::outliners::extract_symbols_from_lines(abs_label, lines);
    let content_hash = crate::utils::workspace_cache::content_sha256(lines.join("\n").as_bytes());
    chunk_file_for_bm25_with_symbols(rel_path, lines, symbols, false, content_hash)
}

/// Score chunk slices (avoiding deep per-chunk clones on warm queries) against `query`
/// using Robertson/Zaragoza BM25.
#[must_use]
pub(crate) fn score_bm25_chunk_groups(
    groups: &[Arc<[CachedBm25Chunk]>],
    query: &str,
    limit: usize,
) -> Vec<Bm25Hit> {
    score_bm25_chunk_groups_with_deadline(groups, query, limit, None).hits
}

/// Score chunk slices against `query` while respecting an optional call deadline.
#[must_use]
pub(crate) fn score_bm25_chunk_groups_with_deadline(
    groups: &[Arc<[CachedBm25Chunk]>],
    query: &str,
    limit: usize,
    deadline: Option<Instant>,
) -> Bm25ScoreResult {
    let refs: Vec<&CachedBm25Chunk> = groups.iter().flat_map(|g| g.iter()).collect();
    score_bm25_chunk_refs_with_deadline(&refs, query, limit, deadline)
}

/// Score a flat slice of pre-tokenized chunks against `query` using Robertson/Zaragoza BM25.
#[cfg(test)]
#[must_use]
pub(crate) fn score_bm25_chunks(
    chunks: &[CachedBm25Chunk],
    query: &str,
    limit: usize,
) -> Vec<Bm25Hit> {
    let refs: Vec<&CachedBm25Chunk> = chunks.iter().collect();
    score_bm25_chunk_refs_with_deadline(&refs, query, limit, None).hits
}

fn deadline_reached(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|dl| Instant::now() >= dl)
}

fn score_bm25_chunk_refs_with_deadline(
    chunks: &[&CachedBm25Chunk],
    query: &str,
    limit: usize,
    deadline: Option<Instant>,
) -> Bm25ScoreResult {
    if chunks.is_empty() || limit == 0 {
        return Bm25ScoreResult {
            hits: Vec::new(),
            timed_out: false,
        };
    }
    if deadline_reached(deadline) {
        return Bm25ScoreResult {
            hits: Vec::new(),
            timed_out: true,
        };
    }
    let mut q_terms = tokenize_code_terms(query);
    if q_terms.is_empty() {
        return Bm25ScoreResult {
            hits: Vec::new(),
            timed_out: false,
        };
    }
    q_terms.sort();
    q_terms.dedup();

    let mut postings: Vec<Vec<(usize, f64)>> = vec![Vec::new(); q_terms.len()];
    let mut total_len = 0.0_f64;
    let mut timed_out = false;
    for (idx, chunk) in chunks.iter().enumerate() {
        if idx.trailing_zeros() >= 8 && deadline_reached(deadline) {
            timed_out = true;
            break;
        }
        total_len += f64::from(chunk.doc_len);
        let tw = &chunk.term_weights;
        if tw.is_empty() {
            continue;
        }
        debug_assert!(tw.is_sorted_by(|a, b| a.0 < b.0));
        if q_terms.len() <= tw.len() {
            let mut lo = 0usize;
            for (q_idx, q_term) in q_terms.iter().enumerate() {
                let Some(rest) = tw.get(lo..) else {
                    break;
                };
                match rest.binary_search_by(|(term, _)| term.as_str().cmp(q_term.as_str())) {
                    Ok(rel) => {
                        if let Some((_, weight)) = rest.get(rel)
                            && let Some(slot) = postings.get_mut(q_idx)
                        {
                            slot.push((idx, f64::from(*weight)));
                        }
                        lo += rel + 1;
                    }
                    Err(rel) => {
                        lo += rel;
                    }
                }
            }
        } else {
            let mut q_lo = 0usize;
            for (term, weight) in tw {
                let Some(q_rest) = q_terms.get(q_lo..) else {
                    break;
                };
                match q_rest.binary_search(term) {
                    Ok(rel) => {
                        let q_idx = q_lo + rel;
                        if let Some(slot) = postings.get_mut(q_idx) {
                            slot.push((idx, f64::from(*weight)));
                        }
                        q_lo = q_idx + 1;
                    }
                    Err(rel) => {
                        q_lo += rel;
                    }
                }
            }
        }
    }
    if timed_out {
        return Bm25ScoreResult {
            hits: Vec::new(),
            timed_out: true,
        };
    }

    let n = usize_to_f64(chunks.len());
    let avgdl = (total_len / n).max(1.0);
    let mut scores: HashMap<usize, f64> = HashMap::new();

    for list in &postings {
        if deadline_reached(deadline) {
            timed_out = true;
            break;
        }
        if list.is_empty() {
            continue;
        }
        let df = usize_to_f64(list.len());
        let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
        for (p_idx, &(doc_idx, tf)) in list.iter().enumerate() {
            if p_idx.trailing_zeros() >= 8 && deadline_reached(deadline) {
                timed_out = true;
                break;
            }
            let dl = chunks
                .get(doc_idx)
                .map_or(avgdl, |chunk| f64::from(chunk.doc_len));
            let denom = tf + BM25_K1 * (1.0 - BM25_B + BM25_B * dl / avgdl);
            if denom > 0.0 {
                let contrib = idf * (tf * (BM25_K1 + 1.0)) / denom;
                *scores.entry(doc_idx).or_insert(0.0) += contrib;
            }
        }
        if timed_out {
            break;
        }
    }
    if timed_out || deadline_reached(deadline) {
        return Bm25ScoreResult {
            hits: Vec::new(),
            timed_out: true,
        };
    }

    let mut ranked: Vec<(usize, f64)> = scores
        .into_iter()
        .filter(|&(_, score)| score > 0.0)
        .collect();
    ranked.sort_by(|&(ia, sa), &(ib, sb)| {
        let ca = chunks.get(ia);
        let cb = chunks.get(ib);
        sb.total_cmp(&sa).then_with(|| match (ca, cb) {
            (Some(a), Some(b)) => a
                .is_noisy
                .cmp(&b.is_noisy)
                .then_with(|| a.rel_path.cmp(&b.rel_path))
                .then_with(|| a.start_line.cmp(&b.start_line)),
            _ => ia.cmp(&ib),
        })
    });
    ranked.truncate(limit);

    let hits = ranked
        .into_iter()
        .filter_map(|(idx, score)| {
            let chunk = *chunks.get(idx)?;
            Some(Bm25Hit {
                content_hash: chunk.content_hash,
                rel_path: chunk.rel_path.clone(),
                symbol_name: chunk.symbol_name.clone(),
                symbol_kind: chunk.symbol_kind.clone(),
                start_line: chunk.start_line,
                end_line: chunk.end_line,
                preview: chunk.preview.clone(),
                snippet_lines: chunk.snippet_lines.clone(),
                dedup_tokens: Arc::clone(&chunk.dedup_tokens),
                is_noisy: chunk.is_noisy,
                score,
            })
        })
        .collect();
    Bm25ScoreResult {
        hits,
        timed_out: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corpus_cap_applies_to_first_and_later_files() {
        let mut corpus = Bm25Corpus::default();
        assert!(!corpus.admit(Arc::from([]), MAX_BM25_QUERY_CORPUS_BYTES + 1));
        assert!(corpus.budget_exceeded);
        assert!(corpus.chunk_groups.is_empty());

        let mut corpus = Bm25Corpus::default();
        assert!(corpus.admit(Arc::from([]), MAX_BM25_QUERY_CORPUS_BYTES));
        assert!(!corpus.admit(Arc::from([]), 1));
        assert!(corpus.budget_exceeded);
        assert_eq!(corpus.chunk_groups.len(), 1);
    }

    #[test]
    fn bm25_boosts_symbol_name_exactly_3x_without_inflating_doc_len() {
        let lines = vec![
            "pub fn settle_ledger() {".to_owned(),
            "    apply_delta();".to_owned(),
            "}".to_owned(),
        ];
        let chunks =
            chunk_file_for_bm25("src/deep/path/engine.rs", "src/deep/path/engine.rs", &lines);
        assert_eq!(chunks.len(), 1);
        let chunk = &chunks[0];
        // Raw body tokens: pub, fn, settle, ledger, apply, delta = 6 (NOT inflated by path or 3x boost).
        assert!(
            (chunk.doc_len - 6.0).abs() < 1e-5,
            "doc_len={}",
            chunk.doc_len
        );
        let settle_weight = chunk
            .term_weights
            .iter()
            .find(|(t, _)| t == "settle")
            .map_or(0.0, |(_, w)| *w);
        // Exact 3.0x total weight for symbol-name token occurring once on declaration line.
        assert!((settle_weight - 3.0).abs() < 1e-5, "weight={settle_weight}");
    }

    #[test]
    fn decorated_symbol_boost_counts_each_declaration_token_once() {
        let lines = vec![
            "@cache".to_owned(),
            "def foo_foo():".to_owned(),
            "    return foo()".to_owned(),
        ];
        let chunks = chunk_file_for_bm25("engine.py", "engine.py", &lines);
        let chunk = &chunks[0];
        assert_eq!(chunk.symbol_name.as_deref(), Some("foo_foo"));
        assert_eq!(chunk.start_line, 1);
        assert_eq!(chunk.snippet_lines, lines);
        // Two declaration tokens at 3x, one ordinary call at 1x.
        assert!(
            chunk
                .term_weights
                .iter()
                .any(|(t, weight)| t == "foo" && (*weight - 7.0).abs() < f32::EPSILON),
            "{:?}",
            chunk.term_weights
        );
        assert!((chunk.doc_len - 6.0).abs() < f32::EPSILON);
    }

    #[test]
    fn bm25_boosts_symbol_name_and_path_stem() {
        let lines_a = vec![
            "pub struct TokenBucket {".to_owned(),
            "    tokens: u32,".to_owned(),
            "}".to_owned(),
        ];
        let lines_b = vec![
            "pub fn log_note() {".to_owned(),
            "    let msg = \"mentions token once\";".to_owned(),
            "}".to_owned(),
        ];
        let mut chunks =
            chunk_file_for_bm25("src/rate_limiter.rs", "src/rate_limiter.rs", &lines_a);
        chunks.extend(chunk_file_for_bm25(
            "src/logger.rs",
            "src/logger.rs",
            &lines_b,
        ));

        let hits = score_bm25_chunks(&chunks, "token bucket rate limiter", 5);
        assert_eq!(
            hits.first().and_then(|h| h.symbol_name.as_deref()),
            Some("TokenBucket")
        );
    }

    #[test]
    fn rrf_rewards_ranker_agreement_and_preserves_unique_items() {
        let r1 = vec!["a", "b", "c"];
        let r2 = vec!["d", "b", "e"];
        let fused = fuse_rrf(&[&r1, &r2], DEFAULT_RRF_K, 10);
        assert_eq!(fused.first().map(|(k, _)| *k), Some("b"));
        let keys: Vec<&str> = fused.iter().map(|(k, _)| *k).collect();
        assert!(keys.contains(&"a"));
        assert!(keys.contains(&"d"));
    }

    #[test]
    fn sliding_window_chunks_non_symbol_text_files() {
        let lines: Vec<String> = (1..=85)
            .map(|i| format!("documentation paragraph line {i} covering deployment"))
            .collect();
        let chunks = chunk_file_for_bm25("README.txt", "README.txt", &lines);
        assert_eq!(chunks.len(), 3);
        assert_eq!((chunks[0].start_line, chunks[0].end_line), (1, 40));
        assert_eq!((chunks[1].start_line, chunks[1].end_line), (31, 70));
        assert_eq!((chunks[2].start_line, chunks[2].end_line), (61, 85));
    }

    #[test]
    fn bm25_indexes_lines_outside_extracted_symbols() {
        let lines = vec![
            "// quasar module preamble comment".to_owned(),
            "use std::collections::HashMap;".to_owned(),
            String::new(),
            "pub fn noop_worker() {".to_owned(),
            "    let _ = 1;".to_owned(),
            "}".to_owned(),
            "// trailing nebula footer note".to_owned(),
        ];
        let chunks = chunk_file_for_bm25("src/engine.rs", "src/engine.rs", &lines);
        assert!(
            chunks
                .iter()
                .any(|c| c.symbol_name.as_deref() == Some("noop_worker")),
            "symbol chunk must be preserved"
        );
        let quasar_hits = score_bm25_chunks(&chunks, "quasar", 5);
        assert_eq!(quasar_hits.len(), 1, "preamble comment must be searchable");
        assert_eq!((quasar_hits[0].start_line, quasar_hits[0].end_line), (1, 3));
        let nebula_hits = score_bm25_chunks(&chunks, "nebula", 5);
        assert_eq!(nebula_hits.len(), 1, "trailing comment must be searchable");
    }

    #[test]
    fn bm25_score_comparison_is_strictly_transitive() {
        let mk = |path: &str, count: usize| {
            let line = vec!["needle"; count].join(" ");
            chunk_file_for_bm25(path, path, &[line])
        };
        let mut chunks = Vec::new();
        chunks.extend(mk("a.txt", 12_000));
        chunks.extend(mk("b.txt", 12_001));
        chunks.extend(mk("c.txt", 12_002));
        let hits = score_bm25_chunks(&chunks, "needle", 3);
        let paths: Vec<&str> = hits.iter().map(|h| h.rel_path.as_str()).collect();
        assert_eq!(paths, vec!["c.txt", "b.txt", "a.txt"]);
    }

    #[test]
    fn bm25_scoring_respects_expired_deadline() {
        let lines = vec!["pub fn deadline_probe() {}".to_owned()];
        let group: Arc<[CachedBm25Chunk]> =
            Arc::from(chunk_file_for_bm25("src/a.rs", "src/a.rs", &lines));
        let expired = Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        let result = score_bm25_chunk_groups_with_deadline(&[group], "deadline", 5, Some(expired));
        assert!(result.timed_out);
        assert!(result.hits.is_empty());
    }

    #[test]
    fn bm25_chunk_approx_bytes_accounts_for_headers_and_tuples() {
        let lines = vec![
            "pub fn budget_calc(alpha: i32, beta: i32) -> i32 {".to_owned(),
            "    alpha + beta".to_owned(),
            "}".to_owned(),
        ];
        let chunks = chunk_file_for_bm25("src/math.rs", "src/math.rs", &lines);
        let chunk = &chunks[0];
        let raw_strings = chunk.rel_path.len()
            + chunk.preview.len()
            + chunk.snippet_lines.iter().map(String::len).sum::<usize>()
            + chunk
                .term_weights
                .iter()
                .map(|(t, _)| t.len())
                .sum::<usize>();
        let min_overhead = std::mem::size_of::<CachedBm25Chunk>()
            + chunk.snippet_lines.len() * std::mem::size_of::<String>()
            + chunk.term_weights.len() * std::mem::size_of::<(String, f32)>();
        assert!(chunk.approx_bytes() >= raw_strings + min_overhead);
    }

    #[test]
    fn bm25_indexed_binary_search_scoring_matches_linear_reference() {
        let mut chunks = Vec::new();
        chunks.extend(chunk_file_for_bm25(
            "src/auth/token_validator.rs",
            "src/auth/token_validator.rs",
            &[
                "pub fn validate_session_token(token: &str, secret: &str) -> bool {".to_owned(),
                "    verify_hmac_signature(token, secret) && !is_revoked(token)".to_owned(),
                "}".to_owned(),
            ],
        ));
        chunks.extend(chunk_file_for_bm25(
            "src/billing/invoice.rs",
            "src/billing/invoice.rs",
            &[
                "pub fn settle_invoice(id: u64) -> Result<(), Error> {".to_owned(),
                "    let token = fetch_payment_token(id)?;".to_owned(),
                "    charge_gateway(token)".to_owned(),
                "}".to_owned(),
            ],
        ));
        chunks.extend(chunk_file_for_bm25(
            "src/tiny.txt",
            "src/tiny.txt",
            &["token".to_owned()],
        ));

        let linear_reference = |query: &str| -> Vec<(String, usize, f64)> {
            let mut q_terms = tokenize_code_terms(query);
            q_terms.sort();
            q_terms.dedup();
            let mut postings: HashMap<&str, Vec<(usize, f64)>> = HashMap::new();
            let mut total_len = 0.0_f64;
            for (idx, chunk) in chunks.iter().enumerate() {
                total_len += f64::from(chunk.doc_len);
                for (term, weight) in &chunk.term_weights {
                    if q_terms.binary_search(term).is_ok() {
                        postings
                            .entry(term.as_str())
                            .or_default()
                            .push((idx, f64::from(*weight)));
                    }
                }
            }
            let n = usize_to_f64(chunks.len());
            let avgdl = (total_len / n).max(1.0);
            let mut scores: HashMap<usize, f64> = HashMap::new();
            for term in &q_terms {
                let Some(list) = postings.get(term.as_str()) else {
                    continue;
                };
                let df = usize_to_f64(list.len());
                let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                for &(doc_idx, tf) in list {
                    let dl = f64::from(chunks[doc_idx].doc_len);
                    let denom = tf + BM25_K1 * (1.0 - BM25_B + BM25_B * dl / avgdl);
                    if denom > 0.0 {
                        *scores.entry(doc_idx).or_insert(0.0) +=
                            idf * (tf * (BM25_K1 + 1.0)) / denom;
                    }
                }
            }
            let mut ranked: Vec<(usize, f64)> =
                scores.into_iter().filter(|&(_, s)| s > 0.0).collect();
            ranked.sort_by(|&(ia, sa), &(ib, sb)| {
                sb.total_cmp(&sa).then_with(|| {
                    chunks[ia]
                        .is_noisy
                        .cmp(&chunks[ib].is_noisy)
                        .then_with(|| chunks[ia].rel_path.cmp(&chunks[ib].rel_path))
                        .then_with(|| chunks[ia].start_line.cmp(&chunks[ib].start_line))
                })
            });
            ranked
                .into_iter()
                .map(|(i, s)| (chunks[i].rel_path.clone(), chunks[i].start_line, s))
                .collect()
        };

        // Test both short queries (q_terms <= term_weights) and large queries (q_terms > tiny chunk).
        for query in [
            "validate session token",
            "token",
            "alpha beta gamma delta epsilon zeta eta theta token hmac invoice settle gateway",
            "nonexistent_term_xyz",
        ] {
            let got: Vec<(String, usize, f64)> = score_bm25_chunks(&chunks, query, 10)
                .into_iter()
                .map(|h| (h.rel_path, h.start_line, h.score))
                .collect();
            let want = linear_reference(query);
            assert_eq!(got.len(), want.len(), "query={query}");
            for (g, w) in got.iter().zip(want.iter()) {
                assert_eq!(g.0, w.0, "query={query}");
                assert_eq!(g.1, w.1, "query={query}");
                assert_eq!(
                    g.2.to_bits(),
                    w.2.to_bits(),
                    "exact parity for query={query}"
                );
            }
        }
    }

    #[test]
    fn line_by_line_dedup_tokens_match_joined_body_exactly() {
        let lines = vec![
            "let HTTPServer = build_http_client(42);".to_owned(),
            "return v2Api.fetch_records();".to_owned(),
            String::new(),
            "a b 12345 café_über_handler".to_owned(),
        ];
        let chunks = chunk_file_for_bm25("src/demo.txt", "src/demo.txt", &lines);
        assert_eq!(chunks.len(), 1);
        let expected: Vec<String> = tokenize_code_snippet(&lines.join("\n"))
            .into_iter()
            .collect();
        assert_eq!(chunks[0].dedup_tokens.as_ref(), expected.as_slice());
    }
}

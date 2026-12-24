//! Pure-Rust code-aware BM25 lexical ranking, Reciprocal Rank Fusion (RRF),
//! and bounded (`<= 16 MiB`) fingerprint-validated workspace chunk caching.
//!
//! Uses standard Robertson/Zaragoza BM25 (`k1 = 1.2`, `b = 0.75`) with
//! identifier-aware tokenization (`snake_case`, `camelCase`, acronym splits),
//! exact 3x symbol-name boosting, 1.5x path-stem boosting, unweighted raw
//! document-length normalization, and 40-line sliding-window fallback.

mod cache;

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::path::Path;
use std::sync::Arc;

use crate::outliners::SymbolEntry;
use crate::tools::batch_search::dedup::is_noisy_path;
pub use crate::utils::code_tokens::tokenize_code_terms;

pub(crate) use cache::{
    clear_cache, invalidate_paths, load_or_index_file_chunks_arc, prune_missing_files,
};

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

/// One indexed symbol or sliding-window chunk stored in the BM25 cache.
#[derive(Debug, Clone)]
pub(crate) struct CachedBm25Chunk {
    pub(crate) rel_path: String,
    pub(crate) symbol_name: Option<String>,
    pub(crate) symbol_kind: Option<String>,
    pub(crate) start_line: usize,
    pub(crate) end_line: usize,
    pub(crate) preview: String,
    pub(crate) snippet_lines: Vec<String>,
    pub(crate) is_noisy: bool,
    pub(crate) term_weights: Vec<(String, f32)>,
    /// Unweighted raw body token count used for BM25 length normalization (`dl`).
    pub(crate) doc_len: f32,
}

impl CachedBm25Chunk {
    pub(super) fn approx_bytes(&self) -> usize {
        let base = self.rel_path.len()
            + self.symbol_name.as_ref().map_or(0, String::len)
            + self.symbol_kind.as_ref().map_or(0, String::len)
            + self.preview.len()
            + self.snippet_lines.iter().map(String::len).sum::<usize>();
        let terms: usize = self
            .term_weights
            .iter()
            .map(|(t, _)| t.len().saturating_add(24))
            .sum();
        base.saturating_add(terms).saturating_add(128)
    }
}

/// Ranked BM25 hit returned to `batch_search` (`type: "bm25"`) and `context_pack`.
#[derive(Debug, Clone)]
pub(crate) struct Bm25Hit {
    pub(crate) rel_path: String,
    pub(crate) symbol_name: Option<String>,
    pub(crate) symbol_kind: Option<String>,
    pub(crate) start_line: usize,
    pub(crate) end_line: usize,
    pub(crate) preview: String,
    pub(crate) snippet_lines: Vec<String>,
    pub(crate) is_noisy: bool,
    pub(crate) score: f64,
}

fn path_stem_terms(rel_path: &str) -> Vec<String> {
    let without_ext = Path::new(rel_path)
        .with_extension("")
        .to_string_lossy()
        .into_owned();
    tokenize_code_terms(&without_ext)
}

struct ChunkFileCtx<'a> {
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

    // Apply exact 3.0x boost on symbol-name tokens without double-counting the
    // single occurrence already present on the symbol declaration line.
    if let Some(ref sym) = symbol_name {
        let decl_terms: std::collections::HashSet<String> = body_slice
            .first()
            .map(|line| tokenize_code_terms(line).into_iter().collect())
            .unwrap_or_default();
        for term in tokenize_code_terms(sym) {
            let delta = if decl_terms.contains(&term) {
                SYMBOL_NAME_BOOST - 1.0
            } else {
                SYMBOL_NAME_BOOST
            };
            *tf.entry(term).or_insert(0.0) += delta;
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
    let doc_len = usize_to_f32(raw_body_tokens.max(1));
    let term_weights: Vec<(String, f32)> = tf.into_iter().collect();

    CachedBm25Chunk {
        rel_path: ctx.rel_path.to_owned(),
        symbol_name,
        symbol_kind,
        start_line,
        end_line,
        preview,
        snippet_lines,
        is_noisy: ctx.noisy,
        term_weights,
        doc_len,
    }
}

pub(super) fn chunk_file_for_bm25_with_symbols(
    rel_path: &str,
    lines: &[String],
    symbols: Vec<SymbolEntry>,
    generated_header: bool,
) -> Vec<CachedBm25Chunk> {
    let path_terms = path_stem_terms(rel_path);
    let ctx = ChunkFileCtx {
        rel_path,
        path_terms: &path_terms,
        lines,
        noisy: generated_header || is_noisy_path(rel_path),
    };
    if !symbols.is_empty() {
        let mut chunks = Vec::with_capacity(symbols.len());
        for sym in symbols {
            let start = sym.start_line.max(1);
            let end = sym.end_line.max(start).min(lines.len());
            if start > lines.len() {
                continue;
            }
            chunks.push(build_chunk(
                &ctx,
                Some(sym.name),
                Some(sym.kind),
                start,
                end,
            ));
        }
        if !chunks.is_empty() {
            return chunks;
        }
    }

    let mut chunks = Vec::new();
    let mut start = 1usize;
    while start <= lines.len() {
        let end = start
            .saturating_add(FALLBACK_WINDOW_LINES - 1)
            .min(lines.len());
        chunks.push(build_chunk(&ctx, None, None, start, end));
        if end == lines.len() {
            break;
        }
        start = start.saturating_add(FALLBACK_WINDOW_STRIDE);
    }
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
    chunk_file_for_bm25_with_symbols(rel_path, lines, symbols, false)
}

/// Score chunk slices (avoiding deep per-chunk clones on warm queries) against `query`
/// using Robertson/Zaragoza BM25.
#[must_use]
pub(crate) fn score_bm25_chunk_groups(
    groups: &[Arc<[CachedBm25Chunk]>],
    query: &str,
    limit: usize,
) -> Vec<Bm25Hit> {
    let refs: Vec<&CachedBm25Chunk> = groups.iter().flat_map(|g| g.iter()).collect();
    score_bm25_chunk_refs(&refs, query, limit)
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
    score_bm25_chunk_refs(&refs, query, limit)
}

fn score_bm25_chunk_refs(chunks: &[&CachedBm25Chunk], query: &str, limit: usize) -> Vec<Bm25Hit> {
    if chunks.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut q_terms = tokenize_code_terms(query);
    if q_terms.is_empty() {
        return Vec::new();
    }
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
            let dl = chunks
                .get(doc_idx)
                .map_or(avgdl, |chunk| f64::from(chunk.doc_len));
            let denom = tf + BM25_K1 * (1.0 - BM25_B + BM25_B * dl / avgdl);
            if denom > 0.0 {
                let contrib = idf * (tf * (BM25_K1 + 1.0)) / denom;
                *scores.entry(doc_idx).or_insert(0.0) += contrib;
            }
        }
    }

    let mut ranked: Vec<(usize, f64)> = scores
        .into_iter()
        .filter(|&(_, score)| score > 0.0)
        .collect();
    ranked.sort_by(|&(ia, sa), &(ib, sb)| {
        let ca = chunks.get(ia);
        let cb = chunks.get(ib);
        let score_ord = if (sa - sb).abs() <= 1e-9 {
            std::cmp::Ordering::Equal
        } else {
            sb.total_cmp(&sa)
        };
        score_ord.then_with(|| match (ca, cb) {
            (Some(a), Some(b)) => a
                .is_noisy
                .cmp(&b.is_noisy)
                .then_with(|| a.rel_path.cmp(&b.rel_path))
                .then_with(|| a.start_line.cmp(&b.start_line)),
            _ => ia.cmp(&ib),
        })
    });
    ranked.truncate(limit);

    ranked
        .into_iter()
        .filter_map(|(idx, score)| {
            let chunk = *chunks.get(idx)?;
            Some(Bm25Hit {
                rel_path: chunk.rel_path.clone(),
                symbol_name: chunk.symbol_name.clone(),
                symbol_kind: chunk.symbol_kind.clone(),
                start_line: chunk.start_line,
                end_line: chunk.end_line,
                preview: chunk.preview.clone(),
                snippet_lines: chunk.snippet_lines.clone(),
                is_noisy: chunk.is_noisy,
                score,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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
}

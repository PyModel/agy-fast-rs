//! Lexical symbol matching, identifier extraction, and QUBO weight matrix construction
//! for `context_pack`.

use std::collections::{BTreeSet, HashMap};

use crate::tools::batch_search::dedup::{JACCARD_THRESHOLD, jaccard_similarity};
use crate::utils::bm25::{Bm25Hit, tokenize_code_terms};
use crate::utils::workspace_cache::call_graph::schema::{
    CallGraph, GraphSymbol, is_type_declaration,
};

use super::candidates::{PackCandidate, SnippetMode};

/// Pairwise penalty forcing mutual exclusion on clones or duplicate variants.
pub(crate) const DUPLICATE_PENALTY: f64 = -1000.0;
/// Pairwise bonus when two candidates share a direct CSR call edge.
pub(crate) const PAIR_GRAPH_BONUS: f64 = 0.18;
/// Pairwise bonus when one candidate references a type defined by the other.
pub(crate) const PAIR_TYPE_BONUS: f64 = 0.35;
/// Unary scale factor applied to candidate relevance.
pub(crate) const RELEVANCE_WEIGHT: f64 = 2.0;
/// Strongly reduced unary weight for already-read unchanged delta stubs so fresh unread
/// code always wins contested budget while lone unchanged targets still emit their stub.
const UNCHANGED_DELTA_STUB_MULT: f64 = 0.08;

const QUERY_STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "from", "how", "what", "where", "when", "which", "this", "that",
    "into", "about", "please", "show", "find", "code", "file", "files",
];

#[expect(
    clippy::cast_precision_loss,
    reason = "bounded query/token counts fit cleanly in f64 mantissa"
)]
const fn usize_to_f64(value: usize) -> f64 {
    value as f64
}

pub(crate) fn extract_query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = tokenize_code_terms(query)
        .into_iter()
        .filter(|tok| !QUERY_STOPWORDS.contains(&tok.as_str()))
        .collect();
    if terms.is_empty() {
        terms = tokenize_code_terms(query);
    }
    if terms.is_empty() {
        terms = query
            .split_whitespace()
            .map(|part| part.trim().to_ascii_lowercase())
            .filter(|part| !part.is_empty())
            .collect();
    }
    terms.sort();
    terms.dedup();
    terms
}

fn token_match_quality(query_term: &str, token: &str) -> f64 {
    if token == query_term {
        1.0
    } else if token.starts_with(query_term) || query_term.starts_with(token) {
        if token.len().min(query_term.len()) >= 2 {
            0.75
        } else {
            0.0
        }
    } else if token.contains(query_term) || (query_term.len() >= 4 && query_term.contains(token)) {
        0.45
    } else {
        0.0
    }
}

pub(crate) fn score_symbol_direct_with_path_terms(
    sym: &GraphSymbol,
    path_terms: &[String],
    query_terms: &[String],
) -> f64 {
    if query_terms.is_empty() {
        return 0.0;
    }
    let name_terms = tokenize_code_terms(&sym.name);
    let sig_terms = tokenize_code_terms(&sym.signature);

    let mut total = 0.0;
    for q in query_terms {
        let best_name = name_terms
            .iter()
            .map(|t| token_match_quality(q, t))
            .fold(0.0, f64::max);
        let best_sig = sig_terms
            .iter()
            .map(|t| token_match_quality(q, t))
            .fold(0.0, f64::max);
        let best_path = path_terms
            .iter()
            .map(|t| token_match_quality(q, t))
            .fold(0.0, f64::max);
        total += 3.0 * best_name + 1.4 * best_sig + 0.8 * best_path;
    }
    total / usize_to_f64(query_terms.len())
}

pub(crate) fn build_file_symbol_index(graph: &CallGraph) -> HashMap<&str, Vec<u32>> {
    let mut by_file: HashMap<&str, Vec<u32>> = HashMap::new();
    for sym in &graph.symbols {
        if let Some(file) = usize::try_from(sym.file_id)
            .ok()
            .and_then(|idx| graph.files.get(idx))
        {
            by_file.entry(file.path.as_str()).or_default().push(sym.id);
        }
    }
    by_file
}

pub(crate) fn match_hit_to_graph_symbol(
    hit: &Bm25Hit,
    graph: &CallGraph,
    by_file: &HashMap<&str, Vec<u32>>,
) -> Option<u32> {
    let sym_ids = by_file.get(hit.rel_path.as_str())?;
    let mut best: Option<(u32, usize, usize)> = None;
    for &sym_id in sym_ids {
        let Some(sym) = usize::try_from(sym_id)
            .ok()
            .and_then(|idx| graph.symbols.get(idx))
        else {
            continue;
        };
        let sym_start = usize::try_from(sym.start_line).unwrap_or(1);
        let sym_end = usize::try_from(sym.end_line).unwrap_or(sym_start);
        let exact_name = hit
            .symbol_name
            .as_deref()
            .is_some_and(|name| name == sym.name);
        let overlaps = sym_start <= hit.end_line && hit.start_line <= sym_end;
        if !exact_name && !overlaps {
            continue;
        }
        let line_diff = sym_start.abs_diff(hit.start_line);
        let priority = usize::from(!exact_name);
        let better = best
            .is_none_or(|(_, best_prio, best_diff)| (priority, line_diff) < (best_prio, best_diff));
        if better {
            best = Some((sym_id, priority, line_diff));
        }
    }
    best.map(|(id, _, _)| id)
}

pub(crate) fn extract_identifier_tokens(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            current.extend(ch.to_lowercase());
        } else if !current.is_empty() {
            let tok = std::mem::take(&mut current);
            if tok.len() >= 3 {
                out.insert(tok);
            }
        }
    }
    if current.len() >= 3 {
        out.insert(current);
    }
    out
}

/// Compute unary scores and symmetric pairwise matrix for `candidates`.
pub(crate) fn build_qubo_weights(
    candidates: &[PackCandidate],
    unchanged_flags: &[bool],
    graph: &CallGraph,
) -> (Vec<f64>, Vec<Vec<f64>>, usize) {
    let k = candidates.len();
    let mut unary = Vec::with_capacity(k);
    for (idx, cand) in candidates.iter().enumerate() {
        let mut density = 1.0;
        if cand.low_entropy {
            density *= 0.25;
        }
        if cand.generated {
            density *= 0.35;
        }
        if cand.noisy {
            density *= 0.65;
        }
        let mode_mult = if unchanged_flags.get(idx).copied().unwrap_or(false) {
            UNCHANGED_DELTA_STUB_MULT
        } else {
            match cand.mode {
                SnippetMode::Full => 1.0,
                SnippetMode::Signature => 0.68,
            }
        };
        unary.push(cand.relevance * RELEVANCE_WEIGHT * density * mode_mult);
    }

    let mut pair = vec![vec![0.0; k]; k];
    let mut duplicate_pairs = 0usize;
    let lower_names: Vec<String> = candidates
        .iter()
        .map(|c| c.name.to_ascii_lowercase())
        .collect();

    for i in 0..k {
        let Some(ci) = candidates.get(i) else {
            continue;
        };
        for j in (i + 1)..k {
            let Some(cj) = candidates.get(j) else {
                continue;
            };
            let same_symbol = ci.symbol_id.is_some() && ci.symbol_id == cj.symbol_id;
            let same_file_overlap =
                ci.path == cj.path && ci.start_line <= cj.end_line && cj.start_line <= ci.end_line;
            let is_clone = ci.tokens.len() >= 3
                && cj.tokens.len() >= 3
                && jaccard_similarity(&ci.tokens, &cj.tokens) >= JACCARD_THRESHOLD;

            let weight = if same_symbol || same_file_overlap || is_clone {
                if !same_symbol && !same_file_overlap && is_clone {
                    duplicate_pairs += 1;
                }
                DUPLICATE_PENALTY
            } else {
                let mut bonus = 0.0;
                if let (Some(id_i), Some(id_j)) = (ci.symbol_id, cj.symbol_id)
                    && graph.has_edge(id_i, id_j)
                {
                    bonus += PAIR_GRAPH_BONUS;
                }
                let name_i = lower_names.get(i).map_or("", String::as_str);
                let name_j = lower_names.get(j).map_or("", String::as_str);
                let type_coupled = (is_type_declaration(&ci.kind)
                    && name_i.len() >= 3
                    && cj.type_ref_tokens.contains(name_i))
                    || (is_type_declaration(&cj.kind)
                        && name_j.len() >= 3
                        && ci.type_ref_tokens.contains(name_j));
                if type_coupled {
                    bonus += PAIR_TYPE_BONUS;
                }
                bonus
            };

            if let Some(row_i) = pair.get_mut(i)
                && let Some(cell) = row_i.get_mut(j)
            {
                *cell = weight;
            }
            if let Some(row_j) = pair.get_mut(j)
                && let Some(cell) = row_j.get_mut(i)
            {
                *cell = weight;
            }
        }
    }

    (unary, pair, duplicate_pairs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn score_symbol_direct_with_path_terms_matches_deduped_reference() {
        let sym = GraphSymbol {
            id: 0,
            file_id: 0,
            name: "token_token_validator".to_owned(),
            kind: "fn".to_owned(),
            signature: "fn token_token_validator(token: &Token) -> bool".to_owned(),
            start_line: 1,
            end_line: 5,
            is_inline_test: false,
        };
        let path = "src/auth/auth_token/token.rs";
        let query_terms = extract_query_terms("token validator auth missing");
        let path_terms = tokenize_code_terms(path);
        let got = score_symbol_direct_with_path_terms(&sym, &path_terms, &query_terms);

        let name_set: BTreeSet<String> = tokenize_code_terms(&sym.name).into_iter().collect();
        let sig_set: BTreeSet<String> = tokenize_code_terms(&sym.signature).into_iter().collect();
        let path_set: BTreeSet<String> = tokenize_code_terms(path).into_iter().collect();
        let mut expected = 0.0;
        for q in &query_terms {
            let best_name = name_set
                .iter()
                .map(|t| token_match_quality(q, t))
                .fold(0.0, f64::max);
            let best_sig = sig_set
                .iter()
                .map(|t| token_match_quality(q, t))
                .fold(0.0, f64::max);
            let best_path = path_set
                .iter()
                .map(|t| token_match_quality(q, t))
                .fold(0.0, f64::max);
            expected += 3.0 * best_name + 1.4 * best_sig + 0.8 * best_path;
        }
        expected /= usize_to_f64(query_terms.len());
        assert_eq!(got.to_bits(), expected.to_bits());
        assert_eq!(
            score_symbol_direct_with_path_terms(&sym, &path_terms, &[]).to_bits(),
            0.0_f64.to_bits()
        );
    }
}

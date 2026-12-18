//! Port of `src/utils/fuzzy-match.ts` (mirrors gated `fuzzy-match-rs`).

use crate::utils::utf16::{cmp_utf16, is_js_whitespace, utf16_len};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatchResult {
    pub path: String,
    pub score: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedFuzzyPaths {
    pub matches: Vec<FuzzyMatchResult>,
    pub total_matched: usize,
}

fn find_contiguous_index(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn is_word_boundary_at(raw_target: &[u8], idx: usize) -> bool {
    let next = raw_target.get(idx + 1).copied().unwrap_or(0);
    if !next.is_ascii_alphanumeric() {
        return false;
    }
    if idx == 0 {
        return true;
    }
    let prev = raw_target.get(idx - 1).copied().unwrap_or(0);
    if matches!(prev, b'/' | b'-' | b'_' | b'.' | b' ') {
        return true;
    }
    let cur = raw_target.get(idx).copied().unwrap_or(0);
    prev.is_ascii_lowercase() && cur.is_ascii_uppercase()
}

#[must_use]
pub fn subsequence_cost(needle: &str, haystack: &str) -> Option<i64> {
    if needle.is_empty() {
        return Some(2_147_483_647);
    }
    if needle.is_ascii() && haystack.is_ascii() {
        let query = needle.to_ascii_lowercase();
        let lowered = haystack.to_ascii_lowercase();
        if let Some(contiguous_at) = lowered.find(&query) {
            let pos = i64::try_from(contiguous_at).unwrap_or(i64::MAX);
            return Some(if pos == 0 { -100 } else { -60 + pos.min(25) });
        }
        let q_bytes = query.as_bytes();
        let h_bytes = lowered.as_bytes();
        let raw_bytes = haystack.as_bytes();
        let q_len = q_bytes.len();
        let h_len = h_bytes.len();
        if q_len > h_len {
            return None;
        }
        let mut best_cost: Option<i64> = None;
        let mut search_from = 0usize;
        let mut attempts = 0usize;

        while search_from + q_len <= h_len && attempts < 64 {
            let Some(&first_target) = q_bytes.first() else {
                break;
            };
            let Some(rel_start) = h_bytes
                .get(search_from..)
                .and_then(|s| s.iter().position(|&b| b == first_target))
            else {
                break;
            };
            let start_pos = search_from + rel_start;
            if start_pos + q_len > h_len {
                break;
            }
            attempts += 1;
            search_from = start_pos + 1;

            let mut cursor = start_pos + 1;
            let mut prev_match = start_pos;
            let mut consecutive_hits = 0i64;
            let mut boundary_hits = i64::from(is_word_boundary_at(raw_bytes, start_pos));
            let mut failed = false;

            for &target_code in q_bytes.iter().skip(1) {
                while cursor < h_len && h_bytes.get(cursor).copied() != Some(target_code) {
                    cursor += 1;
                }
                if cursor == h_len {
                    failed = true;
                    break;
                }
                if cursor == prev_match + 1 {
                    consecutive_hits += 1;
                } else if is_word_boundary_at(raw_bytes, cursor) {
                    boundary_hits += 1;
                }
                prev_match = cursor;
                cursor += 1;
            }
            if failed {
                break;
            }

            let gap = (prev_match + 1 - start_pos).saturating_sub(q_len);
            let gap_penalty = i64::try_from(gap).unwrap_or(i64::MAX).saturating_mul(2);
            let bonus = (if start_pos == 0 { 8 } else { 0 })
                + (consecutive_hits * 6 + boundary_hits * 5).min(24);
            let cost = (-30).max(gap_penalty - bonus);
            if best_cost.is_none_or(|b| cost < b) {
                best_cost = Some(cost);
            }
        }
        return best_cost;
    }

    let lowered: Vec<char> = haystack.to_lowercase().chars().collect();
    let query: Vec<char> = needle.to_lowercase().chars().collect();
    if let Some(contiguous_at) = find_contiguous_index(&lowered, &query) {
        let pos = i64::try_from(contiguous_at).unwrap_or(i64::MAX);
        return Some(if pos == 0 { -100 } else { -60 + pos.min(25) });
    }
    let mut cursor = 0usize;
    let mut last = 0usize;
    for &ch in &query {
        while cursor < lowered.len() && lowered.get(cursor).copied() != Some(ch) {
            cursor += 1;
        }
        if cursor == lowered.len() {
            return None;
        }
        last = cursor;
        cursor += 1;
    }
    let mut back_cursor = last;
    let mut first = last;
    for (idx, &ch) in query.iter().enumerate().rev() {
        while lowered.get(back_cursor).copied() != Some(ch) {
            if back_cursor == 0 {
                return None;
            }
            back_cursor -= 1;
        }
        first = back_cursor;
        if idx > 0 {
            back_cursor = back_cursor.saturating_sub(1);
        }
    }
    let gap = (last + 1 - first).saturating_sub(query.len());
    let gap_i64 = i64::try_from(gap).unwrap_or(i64::MAX);
    Some(gap_i64 - if first == 0 { 20 } else { 0 })
}

fn score_subsequence(query: &str, target: &str) -> i64 {
    match subsequence_cost(query, target) {
        None => -1,
        Some(cost) => (1000 - cost).max(1),
    }
}

struct PreparedToken {
    raw: String,
    lower: String,
    has_slash: bool,
}

fn prepare_tokens(query: &str) -> Vec<PreparedToken> {
    let trimmed = query.trim_matches(is_js_whitespace).replace('\\', "/");
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed
        .split(is_js_whitespace)
        .filter(|s| !s.is_empty())
        .map(|raw| PreparedToken {
            raw: raw.to_string(),
            lower: raw.to_lowercase(),
            has_slash: raw.contains('/'),
        })
        .collect()
}

fn score_prepared_tokens(tokens: &[PreparedToken], candidate_posix: &str) -> i64 {
    if tokens.is_empty() {
        return -1;
    }
    let basename = match candidate_posix.rfind('/') {
        Some(idx) => candidate_posix.get(idx + 1..).unwrap_or(candidate_posix),
        None => candidate_posix,
    };
    let lower_base = basename.to_lowercase();
    let mut total_score = 0i64;
    for tok in tokens {
        let full_score = score_subsequence(&tok.raw, candidate_posix);
        if full_score < 0 {
            return -1;
        }
        let base_score = if tok.has_slash {
            -1
        } else {
            score_subsequence(&tok.raw, basename)
        };
        total_score += if base_score >= 0 {
            full_score.max(base_score + 45)
        } else {
            full_score
        };
        if lower_base == tok.lower {
            total_score += 60;
        }
    }
    total_score
}

#[must_use]
pub fn fuzzy_score_path(query: &str, candidate_posix: &str) -> i64 {
    let tokens = prepare_tokens(query);
    score_prepared_tokens(&tokens, candidate_posix)
}

#[must_use]
pub fn rank_fuzzy_paths(
    query: &str,
    candidates: &[String],
    max_results: usize,
) -> RankedFuzzyPaths {
    let tokens = prepare_tokens(query);
    if tokens.is_empty() {
        return RankedFuzzyPaths {
            matches: Vec::new(),
            total_matched: 0,
        };
    }
    let mut scored: Vec<FuzzyMatchResult> = Vec::new();
    for candidate in candidates {
        let score = score_prepared_tokens(&tokens, candidate);
        if score >= 0 {
            scored.push(FuzzyMatchResult {
                path: candidate.clone(),
                score,
            });
        }
    }
    scored.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| utf16_len(&a.path).cmp(&utf16_len(&b.path)))
            .then_with(|| cmp_utf16(&a.path, &b.path))
    });
    let total_matched = scored.len();
    scored.truncate(max_results);
    RankedFuzzyPaths {
        matches: scored,
        total_matched,
    }
}

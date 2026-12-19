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
    let cur = raw_target.get(idx).copied().unwrap_or(0);
    if !cur.is_ascii_alphanumeric() {
        return false;
    }
    if idx == 0 {
        return true;
    }
    let prev = raw_target.get(idx - 1).copied().unwrap_or(0);
    if matches!(prev, b'/' | b'-' | b'_' | b'.' | b' ') {
        return true;
    }
    prev.is_ascii_lowercase() && cur.is_ascii_uppercase()
}

fn ascii_subsequence_cost_prelowered(
    q_bytes: &[u8],
    raw_bytes: &[u8],
    h_bytes: &[u8],
) -> Option<i64> {
    if q_bytes.is_empty() {
        return Some(2_147_483_647);
    }
    let q_len = q_bytes.len();
    let h_len = h_bytes.len();
    if q_len > h_len {
        return None;
    }
    if let Some(contiguous_at) = memchr::memmem::find(h_bytes, q_bytes) {
        let pos = i64::try_from(contiguous_at).unwrap_or(i64::MAX);
        return Some(if pos == 0 { -100 } else { -60 + pos.min(25) });
    }
    let mut best_cost: Option<i64> = None;
    let mut search_from = 0usize;
    let mut attempts = 0usize;
    let first_target = *q_bytes.first()?;

    while search_from + q_len <= h_len && attempts < 64 {
        let Some(rel_start) = h_bytes
            .get(search_from..)
            .and_then(|s| memchr::memchr(first_target, s))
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
            let Some(rel) = h_bytes
                .get(cursor..)
                .and_then(|s| memchr::memchr(target_code, s))
            else {
                failed = true;
                break;
            };
            cursor += rel;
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
    best_cost
}

fn unicode_subsequence_cost_prelowered(query: &[char], lowered: &[char]) -> Option<i64> {
    if query.is_empty() {
        return Some(2_147_483_647);
    }
    if let Some(contiguous_at) = find_contiguous_index(lowered, query) {
        let pos = i64::try_from(contiguous_at).unwrap_or(i64::MAX);
        return Some(if pos == 0 { -100 } else { -60 + pos.min(25) });
    }
    let mut cursor = 0usize;
    let mut last = 0usize;
    for &ch in query {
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

#[must_use]
pub fn subsequence_cost(needle: &str, haystack: &str) -> Option<i64> {
    if needle.is_empty() {
        return Some(2_147_483_647);
    }
    if needle.is_ascii() && haystack.is_ascii() {
        let q_lower: Vec<u8> = needle.bytes().map(|b| b.to_ascii_lowercase()).collect();
        let h_lower: Vec<u8> = haystack.bytes().map(|b| b.to_ascii_lowercase()).collect();
        return ascii_subsequence_cost_prelowered(&q_lower, haystack.as_bytes(), &h_lower);
    }

    let lowered: Vec<char> = haystack.to_lowercase().chars().collect();
    let query: Vec<char> = needle.to_lowercase().chars().collect();
    unicode_subsequence_cost_prelowered(&query, &lowered)
}

fn cost_to_score(cost: Option<i64>) -> i64 {
    match cost {
        None => -1,
        Some(c) => (1000 - c).max(1),
    }
}

struct PreparedToken {
    lower: String,
    lower_chars: Vec<char>,
    is_ascii: bool,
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
        .map(|raw| {
            let is_ascii = raw.is_ascii();
            let lower = if is_ascii {
                raw.to_ascii_lowercase()
            } else {
                raw.to_lowercase()
            };
            let lower_chars = if is_ascii {
                Vec::new()
            } else {
                lower.chars().collect()
            };
            PreparedToken {
                lower,
                lower_chars,
                is_ascii,
                has_slash: raw.contains('/'),
            }
        })
        .collect()
}

fn score_prepared_tokens_with_buf(
    tokens: &[PreparedToken],
    candidate_posix: &str,
    ascii_buf: &mut Vec<u8>,
) -> i64 {
    if tokens.is_empty() {
        return -1;
    }
    let base_start = candidate_posix.rfind('/').map_or(0, |idx| idx + 1);
    let basename = candidate_posix.get(base_start..).unwrap_or(candidate_posix);

    if candidate_posix.is_ascii() && tokens.iter().all(|t| t.is_ascii) {
        ascii_buf.clear();
        ascii_buf.extend(candidate_posix.bytes().map(|b| b.to_ascii_lowercase()));
        let raw_bytes = candidate_posix.as_bytes();
        let raw_base = raw_bytes.get(base_start..).unwrap_or(raw_bytes);
        let lower_base = ascii_buf.get(base_start..).unwrap_or(ascii_buf);
        let mut total_score = 0i64;
        for tok in tokens {
            let q_bytes = tok.lower.as_bytes();
            let full_score = cost_to_score(ascii_subsequence_cost_prelowered(
                q_bytes, raw_bytes, ascii_buf,
            ));
            if full_score < 0 {
                return -1;
            }
            let base_score = if tok.has_slash {
                -1
            } else {
                cost_to_score(ascii_subsequence_cost_prelowered(
                    q_bytes, raw_base, lower_base,
                ))
            };
            total_score += if base_score >= 0 {
                full_score.max(base_score + 45)
            } else {
                full_score
            };
            if lower_base == q_bytes {
                total_score += 60;
            }
        }
        return total_score;
    }

    let full_lower: Vec<char> = candidate_posix.to_lowercase().chars().collect();
    let lower_base_str = basename.to_lowercase();
    let base_lower: Vec<char> = lower_base_str.chars().collect();
    let mut total_score = 0i64;
    for tok in tokens {
        let q_chars_owned;
        let q_chars: &[char] = if tok.lower_chars.is_empty() {
            q_chars_owned = tok.lower.chars().collect::<Vec<_>>();
            &q_chars_owned
        } else {
            &tok.lower_chars
        };
        let full_score = cost_to_score(unicode_subsequence_cost_prelowered(q_chars, &full_lower));
        if full_score < 0 {
            return -1;
        }
        let base_score = if tok.has_slash {
            -1
        } else {
            cost_to_score(unicode_subsequence_cost_prelowered(q_chars, &base_lower))
        };
        total_score += if base_score >= 0 {
            full_score.max(base_score + 45)
        } else {
            full_score
        };
        if lower_base_str == tok.lower {
            total_score += 60;
        }
    }
    total_score
}

#[must_use]
pub fn fuzzy_score_path(query: &str, candidate_posix: &str) -> i64 {
    let tokens = prepare_tokens(query);
    let mut ascii_buf = Vec::new();
    score_prepared_tokens_with_buf(&tokens, candidate_posix, &mut ascii_buf)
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
    let mut ascii_buf: Vec<u8> = Vec::with_capacity(128);
    for candidate in candidates {
        let score = score_prepared_tokens_with_buf(&tokens, candidate, &mut ascii_buf);
        if score >= 0 {
            scored.push(FuzzyMatchResult {
                path: candidate.clone(),
                score,
            });
        }
    }
    let total_matched = scored.len();
    if max_results == 0 || scored.is_empty() {
        return RankedFuzzyPaths {
            matches: Vec::new(),
            total_matched,
        };
    }
    let cmp_result = |a: &FuzzyMatchResult, b: &FuzzyMatchResult| {
        b.score
            .cmp(&a.score)
            .then_with(|| utf16_len(&a.path).cmp(&utf16_len(&b.path)))
            .then_with(|| cmp_utf16(&a.path, &b.path))
    };
    if scored.len() > max_results {
        scored.select_nth_unstable_by(max_results, cmp_result);
        scored.truncate(max_results);
    }
    scored.sort_by(cmp_result);
    RankedFuzzyPaths {
        matches: scored,
        total_matched,
    }
}

//! Match-centered snippet windowing and budgeted content formatting (`src/tools/batch-search.ts`).

use std::collections::HashSet;

use crate::utils::utf16::{slice_safe_chars, utf16_len};

use super::content::{FileMatches, SearchLine, format_matched_file_header};

pub const MAX_SEARCH_LINE_CHARS: usize = 240;

#[derive(Debug, Clone, Copy)]
struct TextCost {
    chars: usize,
    bytes: usize,
}

fn measure_cost(text: &str) -> TextCost {
    TextCost {
        chars: utf16_len(text),
        bytes: text.len(),
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "bounded non-negative ratio calculation matching TS Math.floor"
)]
fn floor_ratio(value: usize, factor: f64) -> usize {
    if factor <= 0.0 {
        0
    } else {
        (value as f64 * factor).floor() as usize
    }
}

/// Converts UTF-16 window bounds into UTF-8 byte bounds with exact TS surrogate-pair safety.
fn utf16_window_to_bytes(
    text: &str,
    win_start_u16: usize,
    win_end_u16: usize,
    m_start_u16: usize,
) -> (usize, usize, usize, usize) {
    let mut adj_start_u16 = win_start_u16;
    let mut adj_end_u16 = win_end_u16;
    let mut byte_start = text.len();
    let mut byte_end = text.len();
    let mut found_start = false;
    let mut found_end = false;
    let mut u16_pos = 0usize;

    for (b_idx, ch) in text.char_indices() {
        let cu = ch.len_utf16();
        let next_u16 = u16_pos + cu;

        if !found_start {
            if u16_pos == adj_start_u16 {
                byte_start = b_idx;
                found_start = true;
            } else if adj_start_u16 > u16_pos && adj_start_u16 < next_u16 {
                // Lands on low surrogate of a surrogate pair.
                if adj_start_u16 == m_start_u16 {
                    adj_start_u16 = u16_pos;
                    byte_start = b_idx;
                } else {
                    adj_start_u16 = next_u16;
                    byte_start = b_idx + ch.len_utf8();
                }
                found_start = true;
            }
        }

        if !found_end {
            if u16_pos == adj_end_u16 {
                byte_end = b_idx;
                found_end = true;
            } else if adj_end_u16 > u16_pos && adj_end_u16 < next_u16 {
                // Previous code unit is a high surrogate; back off.
                adj_end_u16 = u16_pos;
                byte_end = b_idx;
                found_end = true;
            }
        }

        u16_pos = next_u16;
        if found_start && found_end {
            break;
        }
    }

    if adj_end_u16 < adj_start_u16 {
        adj_end_u16 = adj_start_u16;
        byte_end = byte_start;
    }
    if byte_end < byte_start {
        byte_end = byte_start;
    }
    (byte_start, byte_end, adj_start_u16, adj_end_u16)
}

/// Formats a single matched or context line snippet centered around `[match_start, match_end]`.
#[must_use]
pub fn format_line_snippet(line: &SearchLine, max_chars: usize) -> String {
    let text = line.text.as_str();
    let len = utf16_len(text);
    if len <= max_chars {
        return text.to_string();
    }
    let Some(raw_m_start) = (line.is_match).then_some(line.match_start).flatten() else {
        return format!("{}...", slice_safe_chars(text, max_chars));
    };

    let m_start = raw_m_start.min(len);
    let m_end = line.match_end.unwrap_or(m_start).clamp(m_start, len);

    let prefix = slice_safe_chars(text, max_chars);
    let prefix_len = utf16_len(prefix);
    if m_start < prefix_len && m_end <= prefix_len {
        return format!("{prefix}...");
    }

    let match_len = m_end.saturating_sub(m_start);
    let lead = if match_len >= max_chars {
        floor_ratio(max_chars, 0.1).min(m_start)
    } else {
        floor_ratio(max_chars, 0.35)
            .min(80)
            .min((max_chars - match_len) / 2)
    };

    let mut win_start = m_start.saturating_sub(lead);
    let win_end = (win_start + max_chars).min(len);
    if win_end == len {
        win_start = win_end.saturating_sub(max_chars);
    }

    let (byte_start, byte_end, adj_start, adj_end) =
        utf16_window_to_bytes(text, win_start, win_end, m_start);
    let lead_ellipsis = if adj_start > 0 { "..." } else { "" };
    let trail_ellipsis = if adj_end < len { "..." } else { "" };
    format!(
        "{lead_ellipsis}{}{trail_ellipsis}",
        text.get(byte_start..byte_end).unwrap_or("")
    )
}

pub(crate) fn format_file_matches(
    files: &[FileMatches],
    total_matches: usize,
    truncated: bool,
) -> String {
    if files.is_empty() {
        return "(no matches)".to_string();
    }
    let mut blocks = Vec::with_capacity(files.len());
    for fm in files {
        let lines: Vec<String> = fm
            .lines
            .iter()
            .map(|l| {
                let sep = if l.is_match { ':' } else { '-' };
                format!(
                    "  {}{sep} {}",
                    l.line_number,
                    format_line_snippet(l, MAX_SEARCH_LINE_CHARS)
                )
            })
            .collect();
        blocks.push(format!(
            "{}\n{}",
            format_matched_file_header(fm),
            lines.join("\n")
        ));
    }
    let footer = if truncated {
        format!("\n... [truncated at {total_matches} matches]")
    } else {
        String::new()
    };
    format!("{}{footer}", blocks.join("\n"))
}

#[derive(Debug, Clone)]
struct BudgetedLineEntry {
    line_number: usize,
    formatted: String,
    cost: TextCost,
}

struct BudgetedFileState<'a> {
    file: String,
    header_cost: TextCost,
    match_entries: Vec<BudgetedLineEntry>,
    context_entries: Vec<BudgetedLineEntry>,
    first_match_line: &'a SearchLine,
    shown_matches: usize,
    selected_contexts: Vec<BudgetedLineEntry>,
    selected_line_nums: HashSet<usize>,
}

fn file_omission_marker(omitted: usize) -> String {
    if omitted == 0 {
        String::new()
    } else {
        let word = if omitted == 1 { "match" } else { "matches" };
        format!("\n  ... (+{omitted} more {word})")
    }
}

fn build_truncated_notice(
    shown_matches: usize,
    total_matches: usize,
    shown_files: usize,
    total_files: usize,
    max_results_truncated: bool,
    omitted_context_only: bool,
) -> String {
    let total_label = if max_results_truncated {
        format!("{total_matches}+")
    } else {
        total_matches.to_string()
    };
    let files_label = if shown_files < total_files {
        format!("across {shown_files} of {total_files} files")
    } else if total_files == 1 {
        "in 1 file".to_string()
    } else {
        format!("across {total_files} files")
    };
    if omitted_context_only {
        let m_word = if shown_matches == 1 {
            "match"
        } else {
            "matches"
        };
        let cap_suffix = if max_results_truncated {
            let t_word = if total_matches == 1 {
                "match"
            } else {
                "matches"
            };
            format!("; capped at {total_matches} {t_word}")
        } else {
            String::new()
        };
        format!(
            "\n... [truncated: showed all {shown_matches} {m_word} {files_label}; omitted context lines{cap_suffix}]"
        )
    } else {
        format!("\n... [truncated: showed {shown_matches} of {total_label} matches {files_label}]")
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "bounded convergence ratio matching TS fitShrunkMatchLine"
)]
fn fit_shrunk_match_line(line: &SearchLine, max_chars: usize, max_bytes: usize) -> Option<String> {
    let prefix = format!("  {}: ", line.line_number);
    let prefix_chars = utf16_len(&prefix);
    let prefix_bytes = prefix.len();
    let avail_chars = max_chars.saturating_sub(prefix_chars);
    let avail_bytes = max_bytes.saturating_sub(prefix_bytes);
    if max_chars < prefix_chars + 24 || max_bytes < prefix_bytes + 24 {
        return None;
    }

    let mut win_budget =
        MAX_SEARCH_LINE_CHARS.min(avail_chars.min(avail_bytes).saturating_sub(6).max(16));
    for _ in 0..6 {
        let snippet = format_line_snippet(line, win_budget);
        let full = format!("{prefix}{snippet}");
        let full_chars = utf16_len(&full);
        let full_bytes = full.len();
        if full_chars <= max_chars && full_bytes <= max_bytes {
            return Some(full);
        }
        let snippet_chars = utf16_len(&snippet).max(1);
        let snippet_bytes = full_bytes.saturating_sub(prefix_bytes).max(1);
        let ratio = (avail_chars as f64 / snippet_chars as f64)
            .min(avail_bytes as f64 / snippet_bytes as f64);
        let scaled = ((win_budget.min(snippet_chars) as f64) * ratio).floor() as usize;
        let next_win = scaled.saturating_sub(4);
        if next_win < 16 || next_win >= win_budget {
            break;
        }
        win_budget = next_win;
    }
    None
}

pub(crate) struct BudgetedContentParams<'a> {
    pub header: &'a str,
    pub files: &'a [FileMatches],
    pub total_matches: usize,
    pub max_results_truncated: bool,
    pub context_lines: usize,
    pub char_budget: usize,
    pub byte_budget: usize,
}

pub(crate) fn format_budgeted_content_section(
    params: &BudgetedContentParams<'_>,
) -> Option<String> {
    let header_cost = measure_cost(params.header);
    if params.char_budget <= header_cost.chars + 40 || params.byte_budget <= header_cost.bytes + 40
    {
        return None;
    }

    let mut states: Vec<BudgetedFileState<'_>> = Vec::new();
    let mut total_context_count = 0usize;
    for fm in params.files {
        let mut match_entries = Vec::new();
        let mut context_entries = Vec::new();
        let mut first_match_line: Option<&SearchLine> = None;
        for l in &fm.lines {
            let sep = if l.is_match { ':' } else { '-' };
            let formatted = format!(
                "  {}{sep} {}",
                l.line_number,
                format_line_snippet(l, MAX_SEARCH_LINE_CHARS)
            );
            let entry = BudgetedLineEntry {
                line_number: l.line_number,
                cost: TextCost {
                    chars: 1 + utf16_len(&formatted),
                    bytes: 1 + formatted.len(),
                },
                formatted,
            };
            if l.is_match {
                if first_match_line.is_none() {
                    first_match_line = Some(l);
                }
                match_entries.push(entry);
            } else {
                context_entries.push(entry);
                total_context_count += 1;
            }
        }
        let Some(first_ml) = first_match_line else {
            continue;
        };
        let display_file = format_matched_file_header(fm);
        states.push(BudgetedFileState {
            header_cost: TextCost {
                chars: 1 + utf16_len(&display_file),
                bytes: 1 + display_file.len(),
            },
            file: display_file,
            match_entries,
            context_entries,
            first_match_line: first_ml,
            shown_matches: 0,
            selected_contexts: Vec::new(),
            selected_line_nums: HashSet::new(),
        });
    }

    if states.is_empty() {
        return None;
    }

    let total_files = states.len();
    let effective_total_matches: usize = states.iter().map(|s| s.match_entries.len()).sum();
    let actual_total_matches = params.total_matches.max(effective_total_matches);

    let mut used_chars = header_cost.chars;
    let mut used_bytes = header_cost.bytes;
    let mut shown_matches = 0usize;
    let mut shown_contexts = 0usize;
    let mut shown_files = 0usize;

    // Phase 1: File coverage first
    let mut all_files_first_chars = header_cost.chars;
    let mut all_files_first_bytes = header_cost.bytes;
    for st in &states {
        if let Some(first) = st.match_entries.first() {
            let marker_cost = measure_cost(&file_omission_marker(st.match_entries.len() - 1));
            all_files_first_chars += st.header_cost.chars + first.cost.chars + marker_cost.chars;
            all_files_first_bytes += st.header_cost.bytes + first.cost.bytes + marker_cost.bytes;
        }
    }
    let all_shown_initial_notice = measure_cost(&build_truncated_notice(
        total_files,
        actual_total_matches,
        total_files,
        total_files,
        params.max_results_truncated,
        total_files == actual_total_matches,
    ));

    if all_files_first_chars + all_shown_initial_notice.chars <= params.char_budget
        && all_files_first_bytes + all_shown_initial_notice.bytes <= params.byte_budget
    {
        for st in &mut states {
            if let Some(first) = st.match_entries.first() {
                let marker_cost = measure_cost(&file_omission_marker(st.match_entries.len() - 1));
                st.shown_matches = 1;
                st.selected_line_nums.insert(first.line_number);
                used_chars += st.header_cost.chars + first.cost.chars + marker_cost.chars;
                used_bytes += st.header_cost.bytes + first.cost.bytes + marker_cost.bytes;
                shown_matches += 1;
                shown_files += 1;
            }
        }
    } else {
        let std_trunc_notice = measure_cost(&build_truncated_notice(
            actual_total_matches,
            actual_total_matches,
            total_files,
            total_files,
            params.max_results_truncated,
            false,
        ));
        let ctx_trunc_notice = if total_context_count > 0 {
            measure_cost(&build_truncated_notice(
                actual_total_matches,
                actual_total_matches,
                total_files,
                total_files,
                params.max_results_truncated,
                true,
            ))
        } else {
            std_trunc_notice
        };
        let worst_trunc_notice = TextCost {
            chars: std_trunc_notice.chars.max(ctx_trunc_notice.chars),
            bytes: std_trunc_notice.bytes.max(ctx_trunc_notice.bytes),
        };
        let min_omitted_notice = if total_files > 1 {
            measure_cost(&format!(
                "\n... [+{total_files} more files; use outputMode: \"files_with_matches\"]"
            ))
        } else {
            TextCost { chars: 0, bytes: 0 }
        };
        let body_chars = params
            .char_budget
            .saturating_sub(header_cost.chars + worst_trunc_notice.chars);
        let body_bytes = params
            .byte_budget
            .saturating_sub(header_cost.bytes + worst_trunc_notice.bytes);
        let target_omitted_chars = if total_files > 1 {
            min_omitted_notice
                .chars
                .max(floor_ratio(body_chars, 0.25).min(220))
        } else {
            0
        };
        let target_omitted_bytes = if total_files > 1 {
            min_omitted_notice
                .bytes
                .max(floor_ratio(body_bytes, 0.25).min(220))
        } else {
            0
        };

        let try_add_first = |st: &mut BudgetedFileState<'_>,
                             reserve_chars: usize,
                             reserve_bytes: usize,
                             used_c: &mut usize,
                             used_b: &mut usize,
                             shown_m: &mut usize,
                             shown_f: &mut usize|
         -> bool {
            let Some(first) = st.match_entries.first() else {
                return false;
            };
            let marker_cost = measure_cost(&file_omission_marker(st.match_entries.len() - 1));
            let add_c = st.header_cost.chars + first.cost.chars + marker_cost.chars;
            let add_b = st.header_cost.bytes + first.cost.bytes + marker_cost.bytes;
            if *used_c + add_c + worst_trunc_notice.chars + reserve_chars <= params.char_budget
                && *used_b + add_b + worst_trunc_notice.bytes + reserve_bytes <= params.byte_budget
            {
                st.shown_matches = 1;
                st.selected_line_nums.insert(first.line_number);
                *used_c += add_c;
                *used_b += add_b;
                *shown_m += 1;
                *shown_f += 1;
                true
            } else {
                false
            }
        };

        for st in &mut states {
            if try_add_first(
                st,
                target_omitted_chars,
                target_omitted_bytes,
                &mut used_chars,
                &mut used_bytes,
                &mut shown_matches,
                &mut shown_files,
            ) {
                continue;
            }
            if shown_files == 0 {
                if try_add_first(
                    st,
                    min_omitted_notice.chars,
                    min_omitted_notice.bytes,
                    &mut used_chars,
                    &mut used_bytes,
                    &mut shown_matches,
                    &mut shown_files,
                ) {
                    break;
                }
                let marker_cost = measure_cost(&file_omission_marker(st.match_entries.len() - 1));
                let overhead_c = used_chars
                    + st.header_cost.chars
                    + marker_cost.chars
                    + worst_trunc_notice.chars
                    + min_omitted_notice.chars
                    + 1;
                let overhead_b = used_bytes
                    + st.header_cost.bytes
                    + marker_cost.bytes
                    + worst_trunc_notice.bytes
                    + min_omitted_notice.bytes
                    + 1;
                if params.char_budget > overhead_c
                    && params.byte_budget > overhead_b
                    && let Some(shrunk) = fit_shrunk_match_line(
                        st.first_match_line,
                        params.char_budget - overhead_c,
                        params.byte_budget - overhead_b,
                    )
                    && let Some(first_mut) = st.match_entries.first_mut()
                {
                    let shrunk_cost = TextCost {
                        chars: 1 + utf16_len(&shrunk),
                        bytes: 1 + shrunk.len(),
                    };
                    first_mut.formatted = shrunk;
                    first_mut.cost = shrunk_cost;
                    st.shown_matches = 1;
                    st.selected_line_nums.insert(first_mut.line_number);
                    used_chars += st.header_cost.chars + shrunk_cost.chars + marker_cost.chars;
                    used_bytes += st.header_cost.bytes + shrunk_cost.bytes + marker_cost.bytes;
                    shown_matches += 1;
                    shown_files += 1;
                }
            }
            break;
        }

        if shown_files == 0
            && let Some(st) = states.first_mut()
        {
            let minimal_trunc_notice = measure_cost("\n... [truncated]");
            let can_omit_notice = total_files == 1
                && st.match_entries.len() == 1
                && !params.max_results_truncated
                && total_context_count > 0;
            let mut fallback_reserves = Vec::new();
            if std_trunc_notice.chars < worst_trunc_notice.chars
                || std_trunc_notice.bytes < worst_trunc_notice.bytes
            {
                fallback_reserves.push(std_trunc_notice);
            }
            if minimal_trunc_notice.chars < std_trunc_notice.chars
                || minimal_trunc_notice.bytes < std_trunc_notice.bytes
            {
                fallback_reserves.push(minimal_trunc_notice);
            }
            if can_omit_notice {
                fallback_reserves.push(TextCost { chars: 0, bytes: 0 });
            }
            let marker_cost = measure_cost(&file_omission_marker(st.match_entries.len() - 1));
            let omit_reserves: Vec<TextCost> = if total_files > 1 {
                vec![min_omitted_notice, TextCost { chars: 0, bytes: 0 }]
            } else {
                vec![TextCost { chars: 0, bytes: 0 }]
            };
            'outer: for trunc_res in &fallback_reserves {
                for omit_res in &omit_reserves {
                    let Some(first) = st.match_entries.first() else {
                        break 'outer;
                    };
                    let add_c = st.header_cost.chars + first.cost.chars + marker_cost.chars;
                    let add_b = st.header_cost.bytes + first.cost.bytes + marker_cost.bytes;
                    if used_chars + add_c + trunc_res.chars + omit_res.chars <= params.char_budget
                        && used_bytes + add_b + trunc_res.bytes + omit_res.bytes
                            <= params.byte_budget
                    {
                        st.shown_matches = 1;
                        st.selected_line_nums.insert(first.line_number);
                        used_chars += add_c;
                        used_bytes += add_b;
                        shown_matches += 1;
                        shown_files += 1;
                        break 'outer;
                    }
                    let overhead_c = used_chars
                        + st.header_cost.chars
                        + marker_cost.chars
                        + trunc_res.chars
                        + omit_res.chars
                        + 1;
                    let overhead_b = used_bytes
                        + st.header_cost.bytes
                        + marker_cost.bytes
                        + trunc_res.bytes
                        + omit_res.bytes
                        + 1;
                    if params.char_budget > overhead_c
                        && params.byte_budget > overhead_b
                        && let Some(shrunk) = fit_shrunk_match_line(
                            st.first_match_line,
                            params.char_budget - overhead_c,
                            params.byte_budget - overhead_b,
                        )
                        && let Some(first_mut) = st.match_entries.first_mut()
                    {
                        let shrunk_cost = TextCost {
                            chars: 1 + utf16_len(&shrunk),
                            bytes: 1 + shrunk.len(),
                        };
                        first_mut.formatted = shrunk;
                        first_mut.cost = shrunk_cost;
                        st.shown_matches = 1;
                        st.selected_line_nums.insert(first_mut.line_number);
                        used_chars += st.header_cost.chars + shrunk_cost.chars + marker_cost.chars;
                        used_bytes += st.header_cost.bytes + shrunk_cost.bytes + marker_cost.bytes;
                        shown_matches += 1;
                        shown_files += 1;
                        break 'outer;
                    }
                }
            }
        }

        if shown_files == 0 {
            return None;
        }
    }

    // Phase 2: Fair expansion when all matched files are covered
    if shown_files == total_files {
        let mut match_exhausted = vec![false; total_files];
        let mut progressed = true;
        while progressed {
            progressed = false;
            for (f, st) in states.iter_mut().enumerate() {
                if match_exhausted.get(f).copied().unwrap_or(true) {
                    continue;
                }
                if st.shown_matches >= st.match_entries.len() {
                    if let Some(slot) = match_exhausted.get_mut(f) {
                        *slot = true;
                    }
                    continue;
                }
                let Some(entry) = st.match_entries.get(st.shown_matches) else {
                    continue;
                };
                let prev_marker_cost = measure_cost(&file_omission_marker(
                    st.match_entries.len() - st.shown_matches,
                ));
                let next_marker_cost = measure_cost(&file_omission_marker(
                    st.match_entries.len() - (st.shown_matches + 1),
                ));
                let next_used_c = (used_chars + entry.cost.chars + next_marker_cost.chars)
                    .saturating_sub(prev_marker_cost.chars);
                let next_used_b = (used_bytes + entry.cost.bytes + next_marker_cost.bytes)
                    .saturating_sub(prev_marker_cost.bytes);
                let next_shown_matches = shown_matches + 1;
                let next_notice_cost = measure_cost(&build_truncated_notice(
                    next_shown_matches,
                    actual_total_matches,
                    shown_files,
                    total_files,
                    params.max_results_truncated,
                    next_shown_matches == actual_total_matches,
                ));
                if next_used_c + next_notice_cost.chars <= params.char_budget
                    && next_used_b + next_notice_cost.bytes <= params.byte_budget
                {
                    st.shown_matches += 1;
                    st.selected_line_nums.insert(entry.line_number);
                    used_chars = next_used_c;
                    used_bytes = next_used_b;
                    shown_matches = next_shown_matches;
                    progressed = true;
                } else if let Some(slot) = match_exhausted.get_mut(f) {
                    *slot = true;
                }
            }
        }

        if params.context_lines > 0 && total_context_count > 0 {
            let eligible_by_file: Vec<Vec<BudgetedLineEntry>> = states
                .iter()
                .map(|st| {
                    if st.context_entries.is_empty() {
                        return Vec::new();
                    }
                    let rendered_matches: Vec<usize> = st
                        .match_entries
                        .iter()
                        .take(st.shown_matches)
                        .map(|m| m.line_number)
                        .collect();
                    let unrendered_set: HashSet<usize> = st
                        .match_entries
                        .iter()
                        .skip(st.shown_matches)
                        .map(|m| m.line_number)
                        .collect();
                    let mut eligible: Vec<(usize, BudgetedLineEntry)> = Vec::new();
                    for ctx in &st.context_entries {
                        let mut best_dist = usize::MAX;
                        for &m_ln in &rendered_matches {
                            let dist = ctx.line_number.abs_diff(m_ln);
                            if dist > params.context_lines || dist >= best_dist {
                                continue;
                            }
                            let lo = ctx.line_number.min(m_ln);
                            let hi = ctx.line_number.max(m_ln);
                            let blocked = ((lo + 1)..hi).any(|ln| unrendered_set.contains(&ln));
                            if !blocked {
                                best_dist = dist;
                            }
                        }
                        if best_dist <= params.context_lines {
                            eligible.push((best_dist, ctx.clone()));
                        }
                    }
                    eligible.sort_by(|a, b| {
                        a.0.cmp(&b.0)
                            .then_with(|| a.1.line_number.cmp(&b.1.line_number))
                    });
                    eligible.into_iter().map(|(_, e)| e).collect()
                })
                .collect();

            let notice_cost = measure_cost(&build_truncated_notice(
                shown_matches,
                actual_total_matches,
                shown_files,
                total_files,
                params.max_results_truncated,
                shown_matches == actual_total_matches,
            ));
            let mut picked_ctx_idx: Vec<HashSet<usize>> = vec![HashSet::new(); total_files];
            let mut ctx_progressed = true;
            while ctx_progressed {
                ctx_progressed = false;
                for (f, st) in states.iter_mut().enumerate() {
                    let Some(candidates) = eligible_by_file.get(f) else {
                        continue;
                    };
                    if candidates.is_empty() {
                        continue;
                    }
                    let Some(picked) = picked_ctx_idx.get_mut(f) else {
                        continue;
                    };
                    for (c_idx, ctx) in candidates.iter().enumerate() {
                        if picked.contains(&c_idx) {
                            continue;
                        }
                        let adj = ctx
                            .line_number
                            .checked_sub(1)
                            .is_some_and(|p| st.selected_line_nums.contains(&p))
                            || st.selected_line_nums.contains(&(ctx.line_number + 1));
                        if !adj {
                            continue;
                        }
                        if used_chars + ctx.cost.chars + notice_cost.chars <= params.char_budget
                            && used_bytes + ctx.cost.bytes + notice_cost.bytes <= params.byte_budget
                        {
                            picked.insert(c_idx);
                            st.selected_contexts.push(ctx.clone());
                            st.selected_line_nums.insert(ctx.line_number);
                            used_chars += ctx.cost.chars;
                            used_bytes += ctx.cost.bytes;
                            shown_contexts += 1;
                            ctx_progressed = true;
                            break;
                        }
                    }
                }
            }
        }
    }

    // Phase 3: Render chosen lines, per-file omission markers, remaining-files summary, and notice
    let mut parts: Vec<String> = vec![params.header.to_string()];
    for st in states.iter().take(shown_files) {
        parts.push(format!("\n{}", st.file));
        let mut chosen_lines: Vec<&BudgetedLineEntry> =
            st.match_entries.iter().take(st.shown_matches).collect();
        chosen_lines.extend(st.selected_contexts.iter());
        chosen_lines.sort_by_key(|l| l.line_number);
        for line in chosen_lines {
            parts.push(format!("\n{}", line.formatted));
        }
        let omitted_in_file = st.match_entries.len().saturating_sub(st.shown_matches);
        if omitted_in_file > 0 {
            parts.push(file_omission_marker(omitted_in_file));
        }
    }

    let omitted_context_only = shown_files == total_files
        && shown_matches == actual_total_matches
        && shown_contexts < total_context_count;
    let trunc_line = if shown_files < total_files
        || shown_matches < actual_total_matches
        || shown_contexts < total_context_count
    {
        build_truncated_notice(
            shown_matches,
            actual_total_matches,
            shown_files,
            total_files,
            params.max_results_truncated,
            omitted_context_only,
        )
    } else if params.max_results_truncated {
        format!("\n... [truncated at {} matches]", params.total_matches)
    } else {
        String::new()
    };

    let body_text = parts.concat();
    let mut omitted_files_line = String::new();
    if shown_files < total_files {
        let trunc_cost = measure_cost(&trunc_line);
        let body_c = utf16_len(&body_text);
        let body_b = body_text.len();
        let rem_chars = params.char_budget.saturating_sub(body_c + trunc_cost.chars);
        let rem_bytes = params.byte_budget.saturating_sub(body_b + trunc_cost.bytes);
        if params.char_budget >= body_c + trunc_cost.chars
            && params.byte_budget >= body_b + trunc_cost.bytes
        {
            let unshown = states.get(shown_files..).unwrap_or(&[]);
            let all_items: Vec<String> = unshown
                .iter()
                .map(|st| format!("{} ({})", st.file, st.match_entries.len()))
                .collect();
            let all_line = format!("\n... [more files: {}]", all_items.join(", "));
            if utf16_len(&all_line) <= rem_chars && all_line.len() <= rem_bytes {
                omitted_files_line = all_line;
            } else {
                let mut named: Vec<&str> = Vec::new();
                let mut best_line = String::new();
                for (i, item) in all_items.iter().enumerate() {
                    let left_after = unshown.len() - (i + 1);
                    let list = if named.is_empty() {
                        item.clone()
                    } else {
                        format!("{}, {item}", named.join(", "))
                    };
                    let suffix = if left_after > 0 {
                        let fw = if left_after == 1 { "file" } else { "files" };
                        format!(
                            ", +{left_after} more {fw}; use outputMode: \"files_with_matches\"]"
                        )
                    } else {
                        "]".to_string()
                    };
                    let candidate = format!("\n... [more files: {list}{suffix}");
                    if utf16_len(&candidate) <= rem_chars && candidate.len() <= rem_bytes {
                        named.push(item.as_str());
                        best_line = candidate;
                    } else {
                        break;
                    }
                }
                if best_line.is_empty() {
                    let fw = if unshown.len() == 1 { "file" } else { "files" };
                    let fallback = format!(
                        "\n... [+{} more {fw}; use outputMode: \"files_with_matches\"]",
                        unshown.len()
                    );
                    let short_fallback = format!("\n... [+{} more {fw}]", unshown.len());
                    if utf16_len(&fallback) <= rem_chars && fallback.len() <= rem_bytes {
                        omitted_files_line = fallback;
                    } else if utf16_len(&short_fallback) <= rem_chars
                        && short_fallback.len() <= rem_bytes
                    {
                        omitted_files_line = short_fallback;
                    }
                } else {
                    omitted_files_line = best_line;
                }
            }
        }
    }

    let fits_budget = |candidate: &str| -> bool {
        utf16_len(candidate) <= params.char_budget && candidate.len() <= params.byte_budget
    };

    let result = format!("{body_text}{omitted_files_line}{trunc_line}");
    if fits_budget(&result) {
        return Some(result);
    }
    if omitted_context_only {
        let compact_trunc = build_truncated_notice(
            shown_matches,
            actual_total_matches,
            shown_files,
            total_files,
            params.max_results_truncated,
            false,
        );
        let compact_result = format!("{body_text}{omitted_files_line}{compact_trunc}");
        if fits_budget(&compact_result) {
            return Some(compact_result);
        }
    }
    if !trunc_line.is_empty() {
        let minimal_trunc = "\n... [truncated]";
        let with_omitted = format!("{body_text}{omitted_files_line}{minimal_trunc}");
        if fits_budget(&with_omitted) {
            return Some(with_omitted);
        }
        if !omitted_files_line.is_empty() {
            let without_omitted = format!("{body_text}{minimal_trunc}");
            if fits_budget(&without_omitted) {
                return Some(without_omitted);
            }
        }
    }
    if omitted_context_only && !params.max_results_truncated && fits_budget(&body_text) {
        return Some(body_text);
    }
    None
}

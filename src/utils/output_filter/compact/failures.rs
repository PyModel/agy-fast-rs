use super::{
    BTreeSet, GO_BOUNDARY_LINE_RE, GO_FAIL_LINE_RE, GO_FAIL_LOOKBACK_LINES, MAX_HEADER_BLANK_GAP,
    MAX_RUSTC_GUTTER_EXTEND_LINES, MONOREPO_PREFIX_PATTERN, PROTECTED_TAIL_LINES, PackedTail,
    RUSTC_GUTTER_CONT_RE, RUSTC_GUTTER_START_RE, cap_utf16, is_error_line, is_js_whitespace,
    is_root_cause_header_line, is_unambiguous_test_pass_line, js_trim, re_is_match,
    slice_safe_chars, slice_safe_chars_tail, utf16_len,
};

fn format_omitted_lines_marker(omitted: usize, mark_truncated: bool) -> String {
    if mark_truncated {
        format!("... [truncated: {omitted} lines omitted] ...")
    } else {
        format!("... ({omitted} lines omitted) ...")
    }
}

fn render_selected_indices(
    lines: &[String],
    indices: &[usize],
    leading_omission: bool,
    mark_truncated: bool,
) -> String {
    let Some(&first) = indices.first() else {
        return String::new();
    };
    let mut out: Vec<String> = Vec::with_capacity(indices.len() + 2);
    if leading_omission && first > 0 {
        out.push(format_omitted_lines_marker(first, mark_truncated));
    }
    let mut prev: Option<usize> = None;
    for &idx in indices {
        if let Some(p) = prev
            && idx > p + 1
        {
            out.push(format_omitted_lines_marker(idx - p - 1, mark_truncated));
        }
        if let Some(line) = lines.get(idx) {
            out.push(line.clone());
        }
        prev = Some(idx);
    }
    out.join("\n")
}

fn pack_tail_indices(
    lines: &[String],
    candidates: &[usize],
    budget: usize,
    leading_omission: bool,
    mark_truncated: bool,
) -> PackedTail {
    if candidates.is_empty() || budget == 0 {
        return PackedTail {
            indices: Vec::new(),
            text: String::new(),
        };
    }

    let mut chosen_rev: Vec<usize> = Vec::new();
    let mut used_chars = 0usize;

    for &idx in candidates.iter().rev() {
        let line_len = lines.get(idx).map_or(0, |l| utf16_len(l));
        let add = match chosen_rev.last().copied() {
            Some(next_idx) if next_idx > idx + 1 => {
                let gap_marker_len =
                    format_omitted_lines_marker(next_idx - idx - 1, mark_truncated).len();
                line_len + 1 + gap_marker_len + 1
            }
            Some(_) => line_len + 1,
            None => line_len,
        };
        let header_len = if leading_omission && idx > 0 {
            format_omitted_lines_marker(idx, mark_truncated).len() + 1
        } else {
            0
        };

        if used_chars + add + header_len <= budget {
            chosen_rev.push(idx);
            used_chars += add;
        } else {
            break;
        }
    }

    chosen_rev.reverse();
    let text = render_selected_indices(lines, &chosen_rev, leading_omission, mark_truncated);
    PackedTail {
        indices: chosen_rev,
        text,
    }
}

fn compact_single_oversized_error_line(line: &str, line_idx: usize, limit: usize) -> String {
    let raw_prefix = if line_idx > 0 {
        format!("{}\n", format_omitted_lines_marker(line_idx, true))
    } else {
        String::new()
    };
    let prefix = if limit.saturating_sub(raw_prefix.len()) >= 40 {
        raw_prefix
    } else {
        String::new()
    };
    let avail = limit.saturating_sub(prefix.len());
    let line_len = utf16_len(line);
    if line_len <= avail {
        return format!("{prefix}{line}");
    }

    let max_folded_marker_len = format!(" ... [truncated: folded {line_len} chars] ... ").len();
    if avail >= max_folded_marker_len + 24 {
        let content_avail = avail - max_folded_marker_len;
        let head_chars = 8.max(content_avail.saturating_mul(28) / 100);
        let tail_chars = 16.max(content_avail.saturating_sub(head_chars));
        let head = slice_safe_chars(line, head_chars);
        let tail = slice_safe_chars_tail(line, tail_chars);
        let omitted = 1.max(
            line_len
                .saturating_sub(utf16_len(head))
                .saturating_sub(utf16_len(tail)),
        );
        return format!("{prefix}{head} ... [truncated: folded {omitted} chars] ... {tail}");
    }

    let joiner = " ... ";
    if avail <= joiner.len() + 2 {
        return format!("{prefix}{}", slice_safe_chars_tail(line, avail));
    }
    let content_avail = avail - joiner.len();
    let head_chars = 1.max(content_avail.saturating_mul(28) / 100);
    let tail_chars = 1.max(content_avail.saturating_sub(head_chars));
    format!(
        "{prefix}{}{joiner}{}",
        slice_safe_chars(line, head_chars),
        slice_safe_chars_tail(line, tail_chars)
    )
}

pub(super) fn compact_long_failure_lines(lines: &[String], max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let limit = max_chars;
    let full_text = lines.join("\n");
    if utf16_len(&full_text) <= limit {
        return full_text;
    }

    if limit < 80 {
        if limit <= 3 {
            return slice_safe_chars_tail(&full_text, limit).to_owned();
        }
        return format!("...{}", slice_safe_chars_tail(&full_text, limit - 3));
    }

    let mut first_error_line_idx: Option<usize> = None;
    let mut keep_indices: BTreeSet<usize> = BTreeSet::new();
    let last_possible = lines.len().saturating_sub(1);

    for (i, line) in lines.iter().enumerate() {
        let trimmed = js_trim(line);
        let mono_match = MONOREPO_PREFIX_PATTERN
            .as_ref()
            .and_then(|re| re.find(trimmed));
        let mono_inner = mono_match.map_or("", |m| js_trim(trimmed.get(m.end()..).unwrap_or("")));
        if is_unambiguous_test_pass_line(trimmed)
            || (!mono_inner.is_empty() && is_unambiguous_test_pass_line(mono_inner))
        {
            continue;
        }
        let is_root = is_root_cause_header_line(line);
        let is_err = !is_root
            && (is_error_line(line)
                || (!mono_inner.is_empty()
                    && mono_match.is_some_and(|m| {
                        !m.as_str()
                            .trim_end_matches(is_js_whitespace)
                            .chars()
                            .any(is_js_whitespace)
                    })
                    && is_error_line(mono_inner)));
        if is_root || is_err {
            let mut from = i.saturating_sub(1);
            let mut to = last_possible.min(i + if is_root { 8 } else { 3 });

            // Go test failures print assertion/diff lines immediately before `--- FAIL:`.
            if re_is_match(&GO_FAIL_LINE_RE, line) {
                let min_back = i.saturating_sub(GO_FAIL_LOOKBACK_LINES);
                let mut back = i;
                while back > min_back {
                    let prev_idx = back - 1;
                    let prev_line = lines.get(prev_idx).map_or("", String::as_str);
                    if re_is_match(&GO_BOUNDARY_LINE_RE, prev_line) {
                        break;
                    }
                    back = prev_idx;
                }
                from = from.min(back);
            }

            // Preserve ESLint/Biome file headers separated by blank lines before diagnostics.
            if i >= 2 && lines.get(i - 1).is_some_and(|l| js_trim(l).is_empty()) {
                let mut probe = i - 1;
                let mut blanks = 0usize;
                while probe > 0
                    && blanks < MAX_HEADER_BLANK_GAP
                    && lines.get(probe).is_some_and(|l| js_trim(l).is_empty())
                {
                    probe -= 1;
                    blanks += 1;
                }
                if let Some(hdr) = lines.get(probe) {
                    let hdr_trim = js_trim(hdr);
                    let looks_like_file_hdr = !hdr_trim.is_empty()
                        && !hdr.starts_with(char::is_whitespace)
                        && !is_unambiguous_test_pass_line(hdr_trim)
                        && (hdr_trim.contains('/')
                            || hdr_trim.contains('\\')
                            || hdr_trim.contains('.'));
                    if looks_like_file_hdr {
                        from = from.min(probe);
                    }
                }
            }

            // Capture full rustc diagnostic gutter blocks (`-->`, `|`, `= note:`, `= help:`).
            let has_rustc_gutter = (i + 1..=last_possible.min(i + 2)).any(|k| {
                lines
                    .get(k)
                    .is_some_and(|l| re_is_match(&RUSTC_GUTTER_START_RE, l))
            });
            if has_rustc_gutter {
                let max_gutter = last_possible.min(i + MAX_RUSTC_GUTTER_EXTEND_LINES);
                let mut g = i + 1;
                while g <= max_gutter {
                    let cur = lines.get(g).map_or("", String::as_str);
                    let is_cont = re_is_match(&RUSTC_GUTTER_CONT_RE, cur)
                        || (js_trim(cur).is_empty()
                            && g < max_gutter
                            && lines
                                .get(g + 1)
                                .is_some_and(|nxt| re_is_match(&RUSTC_GUTTER_CONT_RE, nxt)));
                    if is_cont {
                        to = to.max(g);
                        g += 1;
                    } else {
                        break;
                    }
                }
            }

            // The diagnostic itself is the required line; Go lookback and file headers
            // included via `from` are optional context around it.
            first_error_line_idx.get_or_insert(i);
            for j in from..=to {
                keep_indices.insert(j);
            }
        }
    }

    let tail_start = lines.len().saturating_sub(PROTECTED_TAIL_LINES);
    for i in tail_start..lines.len() {
        keep_indices.insert(i);
    }

    let Some(first_err_idx) = first_error_line_idx else {
        let all_indices: Vec<usize> = (0..lines.len()).collect();
        let tail_packed = pack_tail_indices(lines, &all_indices, limit, true, true);
        if !tail_packed.text.is_empty() {
            return tail_packed.text;
        }
        let last_line = lines.get(last_possible).map_or("", String::as_str);
        return compact_single_oversized_error_line(last_line, last_possible, limit);
    };

    let candidate_indices: Vec<usize> = keep_indices.into_iter().collect();
    let full_candidates_text = render_selected_indices(lines, &candidate_indices, true, true);
    if utf16_len(&full_candidates_text) <= limit {
        return full_candidates_text;
    }

    let tail_only = pack_tail_indices(lines, &candidate_indices, limit, true, true);
    if tail_only
        .indices
        .first()
        .is_some_and(|&first| first <= first_err_idx)
    {
        return tail_only.text;
    }

    if candidate_indices.last() == Some(&first_err_idx) {
        let first_line = lines.get(first_err_idx).map_or("", String::as_str);
        return compact_single_oversized_error_line(first_line, first_err_idx, limit);
    }

    let max_sep_len = format!("\n{}\n", format_omitted_lines_marker(lines.len(), true)).len();
    let usable_for_split = limit.saturating_sub(max_sep_len);
    let head_budget = usable_for_split.saturating_mul(28) / 100;

    let first_pos_in_candidates = candidate_indices
        .iter()
        .position(|&idx| idx == first_err_idx);
    let mut head_indices: Vec<usize> = Vec::new();

    if head_budget >= 24
        && let Some(first_pos) = first_pos_in_candidates
    {
        let context_before = candidate_indices.get(..first_pos).unwrap_or(&[]);
        let mut with_context: Vec<usize> = context_before.to_vec();
        with_context.push(first_err_idx);
        if utf16_len(&render_selected_indices(lines, &with_context, true, true)) <= head_budget {
            head_indices = with_context;
        } else if first_err_idx > 0 {
            let prev_idx = first_err_idx - 1;
            let lead_if_prev = if prev_idx > 0 {
                format_omitted_lines_marker(prev_idx, true).len() + 1
            } else {
                0
            };
            let prev_len = lines.get(prev_idx).map_or(0, |l| utf16_len(l));
            let first_len = lines.get(first_err_idx).map_or(0, |l| utf16_len(l));
            if prev_len <= head_budget.saturating_mul(35) / 100
                && lead_if_prev + prev_len + 1 + first_len <= head_budget
            {
                head_indices.push(prev_idx);
            }
        }

        for &idx in candidate_indices.get(first_pos..).unwrap_or(&[]) {
            if head_indices.contains(&idx) {
                continue;
            }
            if head_indices.last().is_some_and(|&last| idx > last + 1) {
                break;
            }
            let mut trial = head_indices.clone();
            trial.push(idx);
            let rendered = render_selected_indices(lines, &trial, true, true);
            if utf16_len(&rendered) <= head_budget {
                head_indices.push(idx);
            } else {
                break;
            }
        }
    }

    if head_indices.is_empty() {
        let remaining_candidates: Vec<usize> = candidate_indices
            .iter()
            .copied()
            .filter(|&idx| idx > first_err_idx)
            .collect();
        let min_head_reserve = 40.max(head_budget);
        let max_tail_budget = limit
            .saturating_sub(min_head_reserve)
            .saturating_sub(max_sep_len);
        let tail_packed =
            pack_tail_indices(lines, &remaining_candidates, max_tail_budget, false, true);
        if let Some(&first_tail_idx) = tail_packed.indices.first() {
            let omitted = first_tail_idx.saturating_sub(first_err_idx + 1);
            let sep = if omitted > 0 {
                format!("\n{}\n", format_omitted_lines_marker(omitted, true))
            } else {
                "\n".to_owned()
            };
            let avail_for_first = limit
                .saturating_sub(utf16_len(&tail_packed.text))
                .saturating_sub(sep.len());
            if avail_for_first >= 24 {
                let first_line = lines.get(first_err_idx).map_or("", String::as_str);
                let first_rendered =
                    compact_single_oversized_error_line(first_line, first_err_idx, avail_for_first);
                let combined_result = format!("{first_rendered}{sep}{}", tail_packed.text);
                return cap_utf16(combined_result, limit);
            }
        }
        if let Some(&last_idx) = remaining_candidates.last() {
            let omitted = last_idx.saturating_sub(first_err_idx + 1);
            let sep = if omitted > 0 {
                format!("\n{}\n", format_omitted_lines_marker(omitted, true))
            } else {
                "\n... [truncated: folded middle] ...\n".to_owned()
            };
            let avail = limit.saturating_sub(sep.len());
            if avail >= 24 {
                let head_share = 10.max(avail.saturating_mul(28) / 100);
                let tail_share = 14.max(avail.saturating_sub(head_share));
                let first_line = lines.get(first_err_idx).map_or("", String::as_str);
                let last_line = lines.get(last_idx).map_or("", String::as_str);
                let head_part = format!(
                    "{}...",
                    slice_safe_chars(first_line, 1.max(head_share.saturating_sub(3)))
                );
                let tail_part = format!(
                    "...{}",
                    slice_safe_chars_tail(last_line, 1.max(tail_share.saturating_sub(3)))
                );
                let combined_result = format!("{head_part}{sep}{tail_part}");
                return cap_utf16(combined_result, limit);
            }
        }
        if !tail_only.text.is_empty() {
            return tail_only.text;
        }
        let first_line = lines.get(first_err_idx).map_or("", String::as_str);
        return compact_single_oversized_error_line(first_line, first_err_idx, limit);
    }

    let head_text = render_selected_indices(lines, &head_indices, true, true);
    let head_text_len = utf16_len(&head_text);
    let head_last_idx = head_indices.last().copied().unwrap_or(first_err_idx);
    let remaining_candidates: Vec<usize> = candidate_indices
        .iter()
        .copied()
        .filter(|&idx| idx > head_last_idx)
        .collect();
    let tail_budget = limit
        .saturating_sub(head_text_len)
        .saturating_sub(max_sep_len);
    let tail_packed = pack_tail_indices(lines, &remaining_candidates, tail_budget, false, true);

    if let Some(&first_tail_idx) = tail_packed.indices.first() {
        let omitted = first_tail_idx.saturating_sub(head_last_idx + 1);
        let sep = if omitted > 0 {
            format!("\n{}\n", format_omitted_lines_marker(omitted, true))
        } else {
            "\n".to_owned()
        };
        let combined_result = format!("{head_text}{sep}{}", tail_packed.text);
        return cap_utf16(combined_result, limit);
    }

    if let Some(&last_idx) = remaining_candidates.last()
        && tail_budget > 6
    {
        let omitted = last_idx.saturating_sub(head_last_idx + 1);
        let sep = if omitted > 0 {
            format!("\n{}\n", format_omitted_lines_marker(omitted, true))
        } else {
            "\n".to_owned()
        };
        let avail_tail = limit
            .saturating_sub(head_text_len)
            .saturating_sub(sep.len());
        if avail_tail > 3 {
            let last_line = lines.get(last_idx).map_or("", String::as_str);
            let tail_slice = format!("...{}", slice_safe_chars_tail(last_line, avail_tail - 3));
            let combined_result = format!("{head_text}{sep}{tail_slice}");
            return cap_utf16(combined_result, limit);
        }
    }

    cap_utf16(head_text, limit)
}

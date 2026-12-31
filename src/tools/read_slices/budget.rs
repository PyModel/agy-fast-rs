use super::{BTreeMap, BTreeSet, OutlineMode, SymbolEntry, format_symbol_line, utf16_len};

fn outline_batch_tip(total_files: usize, outline_mode: OutlineMode) -> String {
    let alt = match outline_mode {
        OutlineMode::Outline => "use mode=\"skeleton\"",
        OutlineMode::Skeleton => "use read_file/batch_search",
    };
    if total_files > 8 {
        format!("batch <=5-8 files or {alt}")
    } else if total_files > 1 {
        let smaller = (total_files / 2).max(1);
        let unit = if smaller == 1 { "file" } else { "files" };
        format!("batch <={smaller} {unit} or {alt}")
    } else {
        match outline_mode {
            OutlineMode::Outline => "use mode=\"skeleton\" or read_slices/batch_search".to_owned(),
            OutlineMode::Skeleton => "use read_slices, read_file, or batch_search".to_owned(),
        }
    }
}

pub(super) fn format_outline_truncation_footer(
    omitted_files: usize,
    total_files: usize,
    outline_mode: OutlineMode,
    compact: bool,
) -> String {
    if compact {
        return format!(
            "\n[truncated: {omitted_files}/{total_files} files omitted symbols; budget reached]"
        );
    }
    let tip = outline_batch_tip(total_files, outline_mode);
    format!(
        "\n[truncated: {omitted_files}/{total_files} files omitted symbols; budget reached — {tip}]"
    )
}

fn format_nested_omission_footer(omitted_nested: usize, compact: bool) -> String {
    if compact {
        format!("\n... (+{omitted_nested} nested)")
    } else {
        format!("\n... (+{omitted_nested} nested symbols omitted)")
    }
}

const fn decimal_digits(value: usize) -> usize {
    match value.checked_ilog10() {
        Some(log) => log as usize + 1,
        None => 1,
    }
}

/// Exact UTF-16 and UTF-8 byte length of [`format_nested_omission_footer`] (pure ASCII).
const fn nested_omission_footer_len(omitted_nested: usize, compact: bool) -> usize {
    let fixed = if compact {
        "\n... (+ nested)".len()
    } else {
        "\n... (+ nested symbols omitted)".len()
    };
    fixed + decimal_digits(omitted_nested)
}

fn pick_top_level_omission_footer(
    omitted_top: usize,
    min_start: usize,
    max_end: usize,
    has_omitted_nested: bool,
    avail_chars: isize,
    avail_bytes: isize,
) -> Option<String> {
    let first = if has_omitted_nested {
        format!(
            "\n... (+{omitted_top} more top-level symbols in L{min_start}-L{max_end} omitted, plus nested; use batch_search or read_file)"
        )
    } else {
        format!(
            "\n... (+{omitted_top} more top-level symbols in L{min_start}-L{max_end} omitted; use batch_search or read_file)"
        )
    };
    let candidates = [
        first,
        format!("\n... (+{omitted_top} more in L{min_start}-L{max_end} omitted)"),
        format!("\n... (+{omitted_top} L{min_start}-L{max_end})"),
    ];
    for cand in candidates {
        let c_len = isize::try_from(utf16_len(&cand)).unwrap_or(isize::MAX);
        let b_len = isize::try_from(cand.len()).unwrap_or(isize::MAX);
        if c_len <= avail_chars && b_len <= avail_bytes {
            return Some(cand);
        }
    }
    None
}

struct OutlineLineItem {
    line: String,
    chars: usize,
    bytes: usize,
}

pub(super) fn pack_outline_to_budget(
    header: &str,
    symbols: &[SymbolEntry],
    char_budget: usize,
    byte_budget: usize,
) -> (String, bool) {
    let items: Vec<OutlineLineItem> = symbols
        .iter()
        .map(|sym| {
            let line = format_symbol_line(sym);
            let chars = utf16_len(&line) + 1;
            let bytes = line.len() + 1;
            OutlineLineItem { line, chars, bytes }
        })
        .collect();

    let header_chars = utf16_len(header);
    let header_bytes = header.len();
    let mut full_chars = header_chars;
    let mut full_bytes = header_bytes;
    for item in &items {
        full_chars += item.chars;
        full_bytes += item.bytes;
    }

    if full_chars <= char_budget && full_bytes <= byte_budget {
        let body = items
            .iter()
            .map(|it| it.line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        return (format!("{header}\n{body}"), false);
    }

    let mut by_depth: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (idx, sym) in symbols.iter().enumerate() {
        by_depth.entry(sym.depth).or_default().push(idx);
    }
    let top_depth = by_depth.keys().next().copied().unwrap_or(0);
    let top_indices = by_depth.get(&top_depth).cloned().unwrap_or_default();
    let nested_total_count = symbols.len().saturating_sub(top_indices.len());

    let mut top_chars = header_chars;
    let mut top_bytes = header_bytes;
    for &idx in &top_indices {
        if let Some(item) = items.get(idx) {
            top_chars += item.chars;
            top_bytes += item.bytes;
        }
    }

    // Branch A: all top-level symbols fit alongside a nested-omission footer
    if nested_total_count > 0 {
        let full_len = nested_omission_footer_len(nested_total_count, false);
        let compact_len = nested_omission_footer_len(nested_total_count, true);
        let fits_full = top_chars + full_len <= char_budget && top_bytes + full_len <= byte_budget;
        let fits_compact = !fits_full
            && top_chars + compact_len <= char_budget
            && top_bytes + compact_len <= byte_budget;

        if fits_full || fits_compact {
            let use_compact = !fits_full;
            let mut selected: BTreeSet<usize> = top_indices.iter().copied().collect();
            let mut used_chars = top_chars;
            let mut used_bytes = top_bytes;
            let mut omitted_nested = nested_total_count;
            let mut stopped = false;

            for (&d, indices) in &by_depth {
                if d == top_depth {
                    continue;
                }
                if stopped {
                    break;
                }
                for &idx in indices {
                    let Some(item) = items.get(idx) else {
                        continue;
                    };
                    let next_omitted = omitted_nested - 1;
                    let next_footer_len = if next_omitted > 0 {
                        nested_omission_footer_len(next_omitted, use_compact)
                    } else {
                        0
                    };
                    if used_chars + item.chars + next_footer_len <= char_budget
                        && used_bytes + item.bytes + next_footer_len <= byte_budget
                    {
                        selected.insert(idx);
                        used_chars += item.chars;
                        used_bytes += item.bytes;
                        omitted_nested = next_omitted;
                    } else {
                        stopped = true;
                        break;
                    }
                }
            }

            let footer = if omitted_nested > 0 {
                format_nested_omission_footer(omitted_nested, use_compact)
            } else {
                String::new()
            };
            if selected.is_empty() {
                return (format!("{header}{footer}"), omitted_nested > 0);
            }
            let body = selected
                .iter()
                .filter_map(|&idx| items.get(idx).map(|it| it.line.as_str()))
                .collect::<Vec<_>>()
                .join("\n");
            return (format!("{header}\n{body}{footer}"), omitted_nested > 0);
        }
    }

    // Branch B: even top-level symbols overflow budget
    let m = top_indices.len();
    let mut suffix_min_start = vec![0usize; m];
    let mut suffix_max_end = vec![0usize; m];
    for k in (0..m).rev() {
        let Some(&sym_idx) = top_indices.get(k) else {
            continue;
        };
        let Some(sym) = symbols.get(sym_idx) else {
            continue;
        };
        if k + 1 == m {
            if let Some(s) = suffix_min_start.get_mut(k) {
                *s = sym.start_line;
            }
            if let Some(e) = suffix_max_end.get_mut(k) {
                *e = sym.end_line;
            }
        } else {
            let next_min = suffix_min_start
                .get(k + 1)
                .copied()
                .unwrap_or(sym.start_line);
            let next_max = suffix_max_end.get(k + 1).copied().unwrap_or(sym.end_line);
            if let Some(s) = suffix_min_start.get_mut(k) {
                *s = sym.start_line.min(next_min);
            }
            if let Some(e) = suffix_max_end.get_mut(k) {
                *e = sym.end_line.max(next_max);
            }
        }
    }

    let char_budget_i = isize::try_from(char_budget).unwrap_or(isize::MAX);
    let byte_budget_i = isize::try_from(byte_budget).unwrap_or(isize::MAX);

    let try_pack_prefix = |full_tier: bool| -> (usize, String) {
        let mut used_chars = header_chars;
        let mut used_bytes = header_bytes;
        let mut picked_count = 0usize;
        let mut chosen_footer = String::new();

        for (k, &top_idx) in top_indices.iter().enumerate() {
            let next_omitted = m - (k + 1);
            let Some(item) = items.get(top_idx) else {
                continue;
            };
            if next_omitted == 0 {
                if used_chars + item.chars <= char_budget && used_bytes + item.bytes <= byte_budget
                {
                    picked_count = k + 1;
                    chosen_footer.clear();
                }
                break;
            }
            let rem_chars =
                char_budget_i - isize::try_from(used_chars + item.chars).unwrap_or(isize::MAX);
            let rem_bytes =
                byte_budget_i - isize::try_from(used_bytes + item.bytes).unwrap_or(isize::MAX);
            let min_s = suffix_min_start.get(k + 1).copied().unwrap_or(1);
            let max_e = suffix_max_end.get(k + 1).copied().unwrap_or(1);
            let cand_footer = if full_tier {
                let full = if nested_total_count > 0 {
                    format!(
                        "\n... (+{next_omitted} more top-level symbols in L{min_s}-L{max_e} omitted, plus nested; use batch_search or read_file)"
                    )
                } else {
                    format!(
                        "\n... (+{next_omitted} more top-level symbols in L{min_s}-L{max_e} omitted; use batch_search or read_file)"
                    )
                };
                if isize::try_from(utf16_len(&full)).unwrap_or(isize::MAX) <= rem_chars
                    && isize::try_from(full.len()).unwrap_or(isize::MAX) <= rem_bytes
                {
                    Some(full)
                } else {
                    None
                }
            } else {
                pick_top_level_omission_footer(
                    next_omitted,
                    min_s,
                    max_e,
                    nested_total_count > 0,
                    rem_chars,
                    rem_bytes,
                )
            };

            if let Some(footer) = cand_footer {
                used_chars += item.chars;
                used_bytes += item.bytes;
                picked_count = k + 1;
                chosen_footer = footer;
            } else {
                break;
            }
        }
        (picked_count, chosen_footer)
    };

    let (mut picked_count, mut chosen_footer) = try_pack_prefix(true);
    if picked_count == 0 {
        (picked_count, chosen_footer) = try_pack_prefix(false);
    }

    if picked_count > 0 {
        let picked_lines = top_indices
            .iter()
            .take(picked_count)
            .filter_map(|&idx| items.get(idx).map(|it| it.line.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        return (
            format!("{header}\n{picked_lines}{chosen_footer}"),
            picked_count < m || nested_total_count > 0,
        );
    }

    let fallback_footer = if m > 0 {
        pick_top_level_omission_footer(
            m,
            suffix_min_start.first().copied().unwrap_or(1),
            suffix_max_end.first().copied().unwrap_or(1),
            nested_total_count > 0,
            char_budget_i - isize::try_from(header_chars).unwrap_or(isize::MAX),
            byte_budget_i - isize::try_from(header_bytes).unwrap_or(isize::MAX),
        )
    } else {
        None
    };
    let text = match fallback_footer {
        Some(f) => format!("{header}{f}"),
        None => header.to_string(),
    };
    (text, true)
}

pub(super) struct EmittedSpanCandidate {
    pub(super) section_idx: usize,
    pub(super) abs_path: std::path::PathBuf,
    pub(super) rev: String,
    pub(super) start_line: usize,
    pub(super) end_line: usize,
    pub(super) block_text: String,
}

pub(super) fn record_emitted_within_fitted_sections(
    read_session: &mut crate::utils::read_session::ActiveReadSession,
    fitted_sections: &[String],
    candidates: &[EmittedSpanCandidate],
) {
    if candidates.is_empty() {
        return;
    }
    for candidate in candidates {
        let Some(window) = fitted_sections.get(candidate.section_idx) else {
            continue;
        };
        if contains_complete_block(window, &candidate.block_text) {
            read_session.record_emitted(
                &candidate.abs_path,
                &candidate.rev,
                candidate.start_line,
                candidate.end_line,
            );
        }
    }
}

fn contains_complete_block(window: &str, block: &str) -> bool {
    if block.is_empty() {
        return false;
    }
    let mut offset = 0usize;
    while let Some(rel) = window.get(offset..).and_then(|s| s.find(block)) {
        let pos = offset + rel;
        let before_ok = pos == 0 || window.as_bytes().get(pos - 1) == Some(&b'\n');
        let after_pos = pos + block.len();
        let after_ok =
            after_pos == window.len() || window.as_bytes().get(after_pos) == Some(&b'\n');
        if before_ok && after_ok {
            return true;
        }
        let step = window
            .get(pos..)
            .and_then(|s| s.chars().next())
            .map_or(1, char::len_utf8);
        offset = pos.saturating_add(step);
    }
    false
}

pub(super) fn fit_symbols(
    mut text: String,
    mut alternatives: Vec<(std::ops::Range<usize>, String)>,
    chars: usize,
    bytes: usize,
) -> String {
    let mut remaining_chars = utf16_len(&text);
    let mut remaining_bytes = text.len();
    let char_deficit = remaining_chars.saturating_sub(chars);
    let byte_deficit = remaining_bytes.saturating_sub(bytes);
    alternatives.sort_by_cached_key(|(range, short)| {
        let units =
            utf16_len(text.get(range.clone()).unwrap_or_default()).saturating_sub(utf16_len(short));
        let saved = range.len().saturating_sub(short.len());
        std::cmp::Reverse((
            units >= char_deficit && saved >= byte_deficit,
            if char_deficit > 0 { units } else { saved },
        ))
    });
    let mut selected = Vec::new();
    for (range, short) in alternatives {
        if remaining_chars <= chars && remaining_bytes <= bytes {
            break;
        }
        if let Some(body) = text.get(range.clone()) {
            remaining_chars = remaining_chars
                .saturating_sub(utf16_len(body))
                .saturating_add(utf16_len(&short));
            remaining_bytes = remaining_bytes
                .saturating_sub(range.len())
                .saturating_add(short.len());
            selected.push((range, short));
        }
    }
    selected.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    for (range, short) in selected {
        text.replace_range(range, &short);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outline_truncation_footer_adapts_batch_tip_to_total_files() {
        // Large batches (>8) keep the <=5-8 guidance.
        let large_out = format_outline_truncation_footer(6, 12, OutlineMode::Outline, false);
        assert!(large_out.contains("batch <=5-8 files or use mode=\"skeleton\""));
        let large_skel = format_outline_truncation_footer(6, 9, OutlineMode::Skeleton, false);
        assert!(large_skel.contains("batch <=5-8 files or use read_file/batch_search"));

        // Batches of 2..=8 files recommend half the current batch, never <=5-8.
        let eight_skel = format_outline_truncation_footer(5, 8, OutlineMode::Skeleton, false);
        assert!(
            eight_skel.contains("batch <=4 files or use read_file/batch_search"),
            "{eight_skel}"
        );
        assert!(!eight_skel.contains("<=5-8"), "{eight_skel}");

        let four_out = format_outline_truncation_footer(2, 4, OutlineMode::Outline, false);
        assert!(
            four_out.contains("batch <=2 files or use mode=\"skeleton\""),
            "{four_out}"
        );

        let two_skel = format_outline_truncation_footer(1, 2, OutlineMode::Skeleton, false);
        assert!(
            two_skel.contains("batch <=1 file or use read_file/batch_search"),
            "{two_skel}"
        );
        assert!(!two_skel.contains("1 files"), "{two_skel}");

        // Single-file footers drop batch advice completely.
        let one_out = format_outline_truncation_footer(1, 1, OutlineMode::Outline, false);
        assert!(!one_out.contains("batch <="), "{one_out}");
        assert!(one_out.contains("mode=\"skeleton\""), "{one_out}");
        let one_skel = format_outline_truncation_footer(1, 1, OutlineMode::Skeleton, false);
        assert!(!one_skel.contains("batch <="), "{one_skel}");
        assert!(one_skel.contains("read_slices"), "{one_skel}");

        // Compact mode omits the tip.
        let compact = format_outline_truncation_footer(3, 8, OutlineMode::Skeleton, true);
        assert_eq!(
            compact,
            "\n[truncated: 3/8 files omitted symbols; budget reached]"
        );

        // Reservation invariant: max_possible (N/N) is never shorter than actual (k/N).
        for total in 1..=15 {
            for mode in [OutlineMode::Outline, OutlineMode::Skeleton] {
                let reserved = format_outline_truncation_footer(total, total, mode, false);
                for omitted in 1..=total {
                    let actual = format_outline_truncation_footer(omitted, total, mode, false);
                    assert!(reserved.len() >= actual.len());
                }
            }
        }
    }

    #[test]
    fn contains_complete_block_handles_multibyte_utf8_non_line_aligned_matches() {
        // 2-byte ('λ'), 3-byte ('中'), and 4-byte ('🚀') UTF-8 leading characters appearing
        // mid-line before a valid line-aligned block must not abort on a mid-codepoint offset.
        for block in ["λ_sym", "中文_sym", "🚀_sym"] {
            let window = format!("prefix {block}\n{block}_suffix\n{block}\ntrailer");
            assert!(
                contains_complete_block(&window, block),
                "expected line-aligned match for {block:?}"
            );
            let absent = format!("prefix {block}\n{block}_suffix\n");
            assert!(
                !contains_complete_block(&absent, block),
                "non-line-aligned matches must not count for {block:?}"
            );
        }
        assert!(contains_complete_block("🚀_only", "🚀_only"));
        assert!(!contains_complete_block("abc", ""));
    }

    #[test]
    fn nested_omission_footer_len_matches_formatted_string() {
        for compact in [false, true] {
            for count in [0usize, 1, 9, 10, 99, 100, 999, 1_000, 99_999, usize::MAX] {
                let formatted = format_nested_omission_footer(count, compact);
                let expected_len = nested_omission_footer_len(count, compact);
                assert_eq!(expected_len, utf16_len(&formatted));
                assert_eq!(expected_len, formatted.len());
            }
        }
    }

    #[test]
    fn fit_symbols_handles_non_shrinking_alternatives_without_underflow() {
        let text = "ab\ncd".to_owned();
        let fitted = fit_symbols(text, vec![(0..2, "longer_replacement".to_owned())], 1, 1);
        assert_eq!(fitted, "longer_replacement\ncd");
    }
}

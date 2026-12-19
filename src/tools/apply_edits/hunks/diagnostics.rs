use super::{
    HashSet, MAX_CLOSEST_EVALUATIONS, MAX_EXTRA_WS_MATCHES, MAX_NEARBY_LINES, MAX_WS_COMPARISONS,
    MAX_WS_SCAN_LINES, RE_HAS_IDENT, RE_LEADING_ARROW, RE_LEADING_SPACE_TAB, RE_LEADING_WS,
    RE_LEADING_WS_ARROW, RE_LEADING_WS_ARROW_OPT, RE_LEADING_WS_PLUS, RE_LINE_LEADING_ARROW,
    RE_LINE_TOKEN, RE_TRAILING_WS, TAB_MARKER_LEGEND, js_trim, slice_safe_chars, utf16_len,
};

fn line_has_leading_tab(line: &str) -> bool {
    RE_LEADING_SPACE_TAB
        .as_ref()
        .is_some_and(|re| re.is_match(line))
}

pub(super) fn region_has_leading_tab(file_lines: &[&str], from: usize, to: usize) -> bool {
    for ln in from..=to {
        let line_text = ln
            .checked_sub(1)
            .and_then(|i| file_lines.get(i))
            .copied()
            .unwrap_or("");
        if line_has_leading_tab(line_text) {
            return true;
        }
    }
    false
}

pub(super) fn file_has_leading_tab_sample(
    file_lines: &[&str],
    start_idx: usize,
    end_idx: usize,
) -> bool {
    if file_lines.is_empty() {
        return false;
    }
    let last_valid = file_lines.len() - 1;
    let to = end_idx.min(last_valid).min(start_idx.saturating_add(4_999));
    if start_idx > to {
        return false;
    }
    for idx in start_idx..=to {
        if let Some(&line) = file_lines.get(idx)
            && line_has_leading_tab(line)
        {
            return true;
        }
    }
    false
}

pub(super) fn has_leading_tab_display_marker(text: &str) -> bool {
    RE_LEADING_ARROW
        .as_ref()
        .is_some_and(|re| re.is_match(text))
}

pub(super) fn strip_leading_tab_display_markers(line: &str) -> String {
    if let Some(re) = RE_LEADING_WS_ARROW.as_ref()
        && let Some(m) = re.find(line)
    {
        let replaced = m.as_str().replace('→', "\t");
        let rest = line.get(m.end()..).unwrap_or("");
        return format!("{replaced}{rest}");
    }
    line.to_string()
}

fn render_snippet_line(line_text: &str, show_leading_tabs: bool) -> String {
    let rendered = if show_leading_tabs {
        if let Some(re) = RE_LEADING_WS_PLUS.as_ref()
            && let Some(m) = re.find(line_text)
        {
            let replaced = m.as_str().replace('\t', "→");
            let rest = line_text.get(m.end()..).unwrap_or("");
            format!("{replaced}{rest}")
        } else {
            line_text.to_string()
        }
    } else {
        line_text.to_string()
    };
    if utf16_len(&rendered) > 160 {
        format!("{}...", slice_safe_chars(&rendered, 157))
    } else {
        rendered
    }
}

pub(super) fn format_nearby_lines(
    file_lines: &[&str],
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> String {
    if start_line.is_none() && end_line.is_none() {
        return String::new();
    }
    let from = start_line
        .or(end_line)
        .unwrap_or(1)
        .saturating_sub(2)
        .max(1);
    let raw_to = file_lines
        .len()
        .min(end_line.or(start_line).unwrap_or(1).saturating_add(2));
    if from > raw_to {
        return String::new();
    }
    let truncated = raw_to - from + 1 > MAX_NEARBY_LINES;
    let to = if truncated {
        from + MAX_NEARBY_LINES - 1
    } else {
        raw_to
    };
    let show_leading_tabs = region_has_leading_tab(file_lines, from, to);
    let tab_legend = if show_leading_tabs {
        TAB_MARKER_LEGEND
    } else {
        ""
    };
    let mut snippet = Vec::with_capacity(to - from + 1);
    for ln in from..=to {
        let line_text = ln
            .checked_sub(1)
            .and_then(|i| file_lines.get(i))
            .copied()
            .unwrap_or("");
        snippet.push(format!(
            "    {ln}: {}",
            render_snippet_line(line_text, show_leading_tabs)
        ));
    }
    let extra = if truncated {
        format!("\n    ... ({} more lines in range omitted)", raw_to - to)
    } else {
        String::new()
    };
    format!(
        "\n  Nearby lines ({from}-{to}){tab_legend}:\n{}{extra}",
        snippet.join("\n")
    )
}

struct TrimmedLineCache<'a> {
    file_lines: &'a [&'a str],
    pre_trimmed: Option<&'a [&'a str]>,
    scan_start: usize,
    local: Vec<Option<&'a str>>,
}

impl<'a> TrimmedLineCache<'a> {
    fn new(
        file_lines: &'a [&'a str],
        pre_trimmed: Option<&'a [&'a str]>,
        scan_start: usize,
        scan_len: usize,
    ) -> Self {
        let valid_pre = pre_trimmed.filter(|pt| pt.len() == file_lines.len());
        Self {
            file_lines,
            pre_trimmed: valid_pre,
            scan_start,
            local: if valid_pre.is_some() {
                Vec::new()
            } else {
                vec![None; scan_len]
            },
        }
    }

    fn get(&mut self, idx: usize) -> &'a str {
        if let Some(pre) = self.pre_trimmed {
            return pre.get(idx).copied().unwrap_or("");
        }
        let rel = idx.saturating_sub(self.scan_start);
        if let Some(Some(cached)) = self.local.get(rel) {
            return cached;
        }
        let val = js_trim(self.file_lines.get(idx).copied().unwrap_or(""));
        if let Some(slot) = self.local.get_mut(rel) {
            *slot = Some(val);
        }
        val
    }
}

fn pick_anchor<'a>(trimmed_target: &[&'a str]) -> (usize, &'a str) {
    let mut anchor_idx = 0usize;
    let mut best_score: isize = -1;
    for (k, &line) in trimmed_target.iter().enumerate() {
        if line.is_empty() {
            continue;
        }
        let has_ident = RE_HAS_IDENT.as_ref().is_some_and(|re| re.is_match(line));
        let len_score = isize::try_from(utf16_len(line)).unwrap_or(isize::MAX / 2);
        let score = len_score + if has_ident { 1000 } else { 0 };
        if score > best_score {
            best_score = score;
            anchor_idx = k;
        }
    }
    (
        anchor_idx,
        trimmed_target.get(anchor_idx).copied().unwrap_or(""),
    )
}

fn classify_ws_mismatch(
    file_lines: &[&str],
    raw_target_lines: &[&str],
    effective_target_lines: &[&str],
    trimmed_target: &[&str],
    start_idx: usize,
    is_arrow_pass: bool,
) -> Vec<&'static str> {
    let mut literal_tab_marker_in_tab_file = false;
    let mut literal_tab_marker_in_space_file = false;
    let mut literal_tab_marker_other = false;
    let mut file_tabs_target_spaces = false;
    let mut file_spaces_target_tabs = false;
    let mut mixed_tab_space = false;
    let mut indent_width_diff = false;
    let mut trailing_ws_diff = false;

    for (k, &raw_line) in raw_target_lines.iter().enumerate() {
        let f_line = file_lines.get(start_idx + k).copied().unwrap_or("");
        if f_line == raw_line {
            continue;
        }
        let eff_line = effective_target_lines.get(k).copied().unwrap_or("");
        let line_has_arrow = is_arrow_pass
            && RE_LINE_LEADING_ARROW
                .as_ref()
                .is_some_and(|re| re.is_match(raw_line));

        if trimmed_target.get(k).copied().unwrap_or("").is_empty() {
            if line_has_arrow {
                if f_line.contains('\t') {
                    literal_tab_marker_in_tab_file = true;
                } else if f_line.contains(' ') {
                    literal_tab_marker_in_space_file = true;
                } else {
                    literal_tab_marker_other = true;
                }
            }
            if f_line != eff_line {
                trailing_ws_diff = true;
            }
            continue;
        }

        let f_lead = RE_LEADING_WS
            .as_ref()
            .and_then(|re| re.find(f_line))
            .map_or("", |m| m.as_str());
        let t_lead = RE_LEADING_WS
            .as_ref()
            .and_then(|re| re.find(eff_line))
            .map_or("", |m| m.as_str());
        let f_trail = RE_TRAILING_WS
            .as_ref()
            .and_then(|re| re.find(f_line))
            .map_or("", |m| m.as_str());
        let t_trail = RE_TRAILING_WS
            .as_ref()
            .and_then(|re| re.find(eff_line))
            .map_or("", |m| m.as_str());

        if line_has_arrow {
            if f_lead.contains('\t') {
                literal_tab_marker_in_tab_file = true;
            } else if f_lead.contains(' ') {
                literal_tab_marker_in_space_file = true;
            } else {
                literal_tab_marker_other = true;
            }
        }

        if f_lead != t_lead {
            let f_has_tab = f_lead.contains('\t');
            let t_has_tab = t_lead.contains('\t');
            let f_has_space = f_lead.contains(' ');
            let t_has_space = t_lead.contains(' ');
            let raw_lead = if line_has_arrow {
                RE_LEADING_WS_ARROW_OPT
                    .as_ref()
                    .and_then(|re| re.find(raw_line))
                    .map_or("", |m| m.as_str())
            } else {
                ""
            };
            let arrow_only_non_tab_conflict =
                line_has_arrow && !f_has_tab && !raw_lead.contains('\t');
            if !arrow_only_non_tab_conflict {
                if (f_has_tab && f_has_space) || (t_has_tab && t_has_space) {
                    mixed_tab_space = true;
                } else if f_has_tab && !f_has_space && !t_has_tab && t_has_space {
                    file_tabs_target_spaces = true;
                } else if !f_has_tab && f_has_space && t_has_tab && !t_has_space {
                    file_spaces_target_tabs = true;
                } else {
                    indent_width_diff = true;
                }
            }
        }
        if f_trail != t_trail {
            trailing_ws_diff = true;
        }
    }

    let mut reasons = Vec::new();
    if literal_tab_marker_in_tab_file {
        reasons.push("target contains literal '→' tab display markers; replace them with real '\\t' tab characters");
    } else if literal_tab_marker_in_space_file {
        reasons
            .push("target contains literal '→' tab display markers (file uses spaces, not tabs)");
    } else if literal_tab_marker_other {
        reasons.push("target contains literal '→' tab display markers");
    }

    if mixed_tab_space || (file_tabs_target_spaces && file_spaces_target_tabs) {
        reasons.push("mixed tab/space indentation");
    } else if file_tabs_target_spaces {
        reasons.push("file uses tabs (\\t), target used spaces");
    } else if file_spaces_target_tabs {
        reasons.push("file uses spaces, target used tabs (\\t)");
    } else if indent_width_diff {
        reasons.push("indentation width mismatch");
    }

    if trailing_ws_diff {
        reasons.push("trailing horizontal whitespace mismatch");
    }
    reasons
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper mirroring scanPass closure in TS"
)]
fn scan_ws_pass(
    file_lines: &[&str],
    raw_target_lines: &[&str],
    effective_target_lines: &[&str],
    trimmed_target: &[&str],
    scan_start: usize,
    scan_end: usize,
    outside_range_label: bool,
    is_arrow_pass: bool,
    trimmed_cache: &mut TrimmedLineCache<'_>,
    comparisons: &mut usize,
) -> Option<String> {
    if !trimmed_target.iter().any(|l| !l.is_empty()) {
        return None;
    }
    let m = raw_target_lines.len();
    let (anchor_idx, anchor_text) = pick_anchor(trimmed_target);
    let last_start = scan_end + 1 - m;

    let mut first_match: Option<(usize, Vec<&'static str>)> = None;
    let mut extra_matches = 0usize;
    let mut capped_extra = false;

    for i in scan_start..=last_start {
        if *comparisons >= MAX_WS_COMPARISONS {
            if first_match.is_some() && extra_matches > 0 {
                capped_extra = true;
            }
            break;
        }
        *comparisons += 1;
        if trimmed_cache.get(i + anchor_idx) != anchor_text {
            continue;
        }

        let mut matched = true;
        let mut hit_cap = false;
        for (k, &tt) in trimmed_target.iter().enumerate() {
            if k == anchor_idx {
                continue;
            }
            if *comparisons >= MAX_WS_COMPARISONS {
                matched = false;
                hit_cap = true;
                break;
            }
            *comparisons += 1;
            if trimmed_cache.get(i + k) != tt {
                matched = false;
                break;
            }
        }
        if hit_cap {
            if first_match.is_some() && extra_matches > 0 {
                capped_extra = true;
            }
            break;
        }
        if !matched {
            continue;
        }

        if first_match.is_none() {
            let reasons = classify_ws_mismatch(
                file_lines,
                raw_target_lines,
                effective_target_lines,
                trimmed_target,
                i,
                is_arrow_pass,
            );
            if reasons.is_empty() {
                continue;
            }
            first_match = Some((i, reasons));
        } else {
            let differs = raw_target_lines
                .iter()
                .enumerate()
                .any(|(k, &rt)| file_lines.get(i + k).copied().unwrap_or("") != rt);
            if !differs {
                continue;
            }
            if extra_matches >= MAX_EXTRA_WS_MATCHES {
                capped_extra = true;
                break;
            }
            extra_matches += 1;
        }
    }

    let (start_idx, reasons) = first_match?;
    let start_ln = start_idx + 1;
    let end_ln = start_idx + m;
    let loc = if start_ln == end_ln {
        format!("L{start_ln}")
    } else {
        format!("L{start_ln}-L{end_ln}")
    };
    let more_suffix = if extra_matches > 0 {
        let plus = if capped_extra { "+" } else { "" };
        format!(" (+{extra_matches}{plus} more)")
    } else {
        String::new()
    };
    let scope_prefix = if outside_range_label {
        " outside range"
    } else {
        ""
    };
    Some(format!(
        " Whitespace mismatch{scope_prefix} at {loc}{more_suffix}: {}.",
        reasons.join("; ")
    ))
}

pub(crate) fn detect_whitespace_mismatch_hint(
    file_lines: &[&str],
    norm_target: &str,
    range_start_line: Option<usize>,
    range_end_line: Option<usize>,
    outside_range_label: bool,
    pre_trimmed_file_lines: Option<&[&str]>,
) -> Option<String> {
    if file_lines.is_empty() || norm_target.is_empty() {
        return None;
    }
    let mut raw_target_lines: Vec<&str> = norm_target.split('\n').collect();
    if norm_target.ends_with('\n') && raw_target_lines.len() > 1 {
        raw_target_lines.pop();
    }
    let m = raw_target_lines.len();
    if m == 0 {
        return None;
    }

    let scan_start = range_start_line.unwrap_or(1).saturating_sub(1);
    let scan_end =
        (file_lines.len() - 1).min(range_end_line.unwrap_or(file_lines.len()).saturating_sub(1));
    if scan_start > scan_end {
        return None;
    }
    let scan_len = scan_end - scan_start + 1;
    if scan_len < m {
        return None;
    }

    let has_leading_arrow = has_leading_tab_display_marker(norm_target);
    let allow_locationless_arrow_fallback =
        outside_range_label || (range_start_line.is_none() && range_end_line.is_none());

    if scan_len > MAX_WS_SCAN_LINES {
        if has_leading_arrow
            && allow_locationless_arrow_fallback
            && file_has_leading_tab_sample(file_lines, scan_start, scan_end)
        {
            return Some(
                " Target contains literal '→' tab display markers; replace them with real '\\t' tab characters."
                    .to_string(),
            );
        }
        return None;
    }

    let mut trimmed_cache =
        TrimmedLineCache::new(file_lines, pre_trimmed_file_lines, scan_start, scan_len);
    let mut comparisons = 0usize;

    let raw_trimmed_target: Vec<&str> = raw_target_lines.iter().map(|l| js_trim(l)).collect();
    if let Some(raw_match) = scan_ws_pass(
        file_lines,
        &raw_target_lines,
        &raw_target_lines,
        &raw_trimmed_target,
        scan_start,
        scan_end,
        outside_range_label,
        false,
        &mut trimmed_cache,
        &mut comparisons,
    ) {
        return Some(raw_match);
    }

    if has_leading_arrow {
        let unmarked_owned: Vec<String> = raw_target_lines
            .iter()
            .map(|l| strip_leading_tab_display_markers(l))
            .collect();
        let unmarked_refs: Vec<&str> = unmarked_owned.iter().map(String::as_str).collect();
        let unmarked_trimmed: Vec<&str> = unmarked_refs.iter().map(|l| js_trim(l)).collect();
        if let Some(arrow_match) = scan_ws_pass(
            file_lines,
            &raw_target_lines,
            &unmarked_refs,
            &unmarked_trimmed,
            scan_start,
            scan_end,
            outside_range_label,
            true,
            &mut trimmed_cache,
            &mut comparisons,
        ) {
            return Some(arrow_match);
        }

        if allow_locationless_arrow_fallback
            && file_has_leading_tab_sample(file_lines, scan_start, scan_end)
        {
            return Some(
                " Target contains literal '→' tab display markers; replace them with real '\\t' tab characters."
                    .to_string(),
            );
        }
    }

    None
}

fn extract_line_tokens(trimmed_line: &str) -> Vec<&str> {
    if let Some(re) = RE_LINE_TOKEN.as_ref() {
        let tokens: Vec<&str> = re.find_iter(trimmed_line).map(|m| m.as_str()).collect();
        if !tokens.is_empty() {
            return tokens;
        }
    }
    trimmed_line
        .split_whitespace()
        .map(js_trim)
        .filter(|s| utf16_len(s) >= 2)
        .collect()
}

pub(super) fn find_closest_region_snippet(
    file_lines: &[&str],
    norm_target: &str,
    range_start_line: Option<usize>,
    range_end_line: Option<usize>,
    pre_trimmed_file_lines: Option<&[&str]>,
) -> String {
    if file_lines.is_empty() {
        return String::new();
    }
    let scan_start = range_start_line.unwrap_or(1).saturating_sub(1);
    let scan_end =
        (file_lines.len() - 1).min(range_end_line.unwrap_or(file_lines.len()).saturating_sub(1));
    if scan_start > scan_end {
        return String::new();
    }
    let scan_len = scan_end - scan_start + 1;
    if scan_len > MAX_WS_SCAN_LINES {
        return String::new();
    }

    let normalize_arrows = has_leading_tab_display_marker(norm_target)
        && file_has_leading_tab_sample(file_lines, scan_start, scan_end);
    let target_owned: Vec<String> = norm_target
        .split('\n')
        .map(|l| {
            let s = if normalize_arrows {
                strip_leading_tab_display_markers(l)
            } else {
                l.to_string()
            };
            js_trim(&s).to_string()
        })
        .filter(|l| !l.is_empty())
        .collect();
    if target_owned.is_empty() {
        return String::new();
    }
    let target_lines: Vec<&str> = target_owned.iter().map(String::as_str).collect();

    let mut first_anchor_idx = 0usize;
    for (idx, &tl) in target_lines.iter().enumerate() {
        if utf16_len(tl) >= 6 {
            first_anchor_idx = idx;
            break;
        }
    }
    let mut longest_anchor_idx = 0usize;
    let mut longest_len = target_lines.first().map_or(0, |s| utf16_len(s));
    for (idx, &tl) in target_lines.iter().enumerate().skip(1) {
        let len = utf16_len(tl);
        if len > longest_len {
            longest_len = len;
            longest_anchor_idx = idx;
        }
    }
    let last_anchor_idx = target_lines.len() - 1;

    let mut anchor_indices = Vec::new();
    anchor_indices.push(first_anchor_idx);
    if !anchor_indices.contains(&longest_anchor_idx) {
        anchor_indices.push(longest_anchor_idx);
    }
    if target_lines
        .get(last_anchor_idx)
        .is_some_and(|s| utf16_len(s) >= 8)
        && !anchor_indices.contains(&last_anchor_idx)
    {
        anchor_indices.push(last_anchor_idx);
    }

    let anchors: Vec<(usize, &str, HashSet<&str>)> = anchor_indices
        .iter()
        .map(|&idx| {
            let text = target_lines.get(idx).copied().unwrap_or("");
            let tokens: HashSet<&str> = extract_line_tokens(text).into_iter().collect();
            (idx, text, tokens)
        })
        .collect();
    let target_token_sets: Vec<HashSet<&str>> = target_lines
        .iter()
        .map(|&tl| extract_line_tokens(tl).into_iter().collect())
        .collect();

    let mut trimmed_cache =
        TrimmedLineCache::new(file_lines, pre_trimmed_file_lines, scan_start, scan_len);

    let window_len = target_lines.len().min(10);
    let mut score_indices: Vec<usize> = (0..window_len).collect();
    for &idx in &anchor_indices {
        if idx >= window_len {
            score_indices.push(idx);
        }
    }

    let mut evaluated_starts: HashSet<usize> = HashSet::new();
    let mut best_start: Option<usize> = None;
    let mut best_score = 0.0f64;

    for i in scan_start..=scan_end {
        if evaluated_starts.len() >= MAX_CLOSEST_EVALUATIONS {
            break;
        }
        let line = trimmed_cache.get(i);
        if line.is_empty() {
            continue;
        }

        for &(anchor_idx, anchor_text, ref anchor_tokens) in &anchors {
            let mut matched_anchor = false;
            if line == anchor_text
                || (utf16_len(anchor_text) >= 8
                    && (line.contains(anchor_text) || anchor_text.contains(line)))
            {
                matched_anchor = true;
            } else if !anchor_tokens.is_empty() {
                let mut hits = 0usize;
                for tok in extract_line_tokens(line) {
                    if anchor_tokens.contains(tok) {
                        hits += 1;
                    }
                }
                if hits >= 2
                    || (hits >= 1 && anchor_tokens.len() <= 2 && hits == anchor_tokens.len())
                {
                    matched_anchor = true;
                }
            }
            if !matched_anchor {
                continue;
            }

            let cand_start = i.saturating_sub(anchor_idx).max(scan_start).min(scan_end);
            if !evaluated_starts.insert(cand_start) {
                continue;
            }

            let mut total = 0.0f64;
            for &k in &score_indices {
                let f_idx = cand_start + k;
                if f_idx > scan_end || f_idx >= file_lines.len() {
                    continue;
                }
                let f_line = trimmed_cache.get(f_idx);
                let t_line = target_lines.get(k).copied().unwrap_or("");
                if f_line.is_empty() || t_line.is_empty() {
                    continue;
                }
                let Some(t_tokens) = target_token_sets.get(k) else {
                    continue;
                };
                let t_len = utf16_len(t_line);
                let is_high_entropy = t_len >= 12 && t_tokens.len() >= 2;
                if f_line == t_line {
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "heuristic line similarity score"
                    )]
                    let t_len_f = t_len as f64;
                    total += if is_high_entropy {
                        8.0 + (t_len_f / 14.0).min(6.0)
                    } else {
                        4.0
                    };
                } else if t_len >= 8 && (f_line.contains(t_line) || t_line.contains(f_line)) {
                    total += if is_high_entropy { 6.0 } else { 3.5 };
                } else if !t_tokens.is_empty() {
                    let mut hits = 0usize;
                    for tok in extract_line_tokens(f_line) {
                        if t_tokens.contains(tok) {
                            hits += 1;
                        }
                    }
                    if hits >= 2 || (hits >= 1 && t_tokens.len() <= 2 && hits == t_tokens.len()) {
                        #[expect(
                            clippy::cast_precision_loss,
                            reason = "heuristic line similarity score"
                        )]
                        let ratio = hits as f64 / t_tokens.len() as f64;
                        total += (if is_high_entropy { 4.5 } else { 3.0 }) * ratio;
                    }
                }
            }

            if total > best_score {
                best_score = total;
                best_start = Some(cand_start);
            }
            if evaluated_starts.len() >= MAX_CLOSEST_EVALUATIONS {
                break;
            }
        }
    }

    let Some(bs) = best_start else {
        return String::new();
    };
    if best_score < 2.5 {
        return String::new();
    }

    let span = target_lines.len().clamp(4, 8);
    let from = (bs + 1).saturating_sub(2).max(1);
    let to = file_lines.len().min((from + 13).min(bs + 1 + span + 2));
    let show_leading_tabs = region_has_leading_tab(file_lines, from, to);
    let tab_legend = if show_leading_tabs {
        TAB_MARKER_LEGEND
    } else {
        ""
    };
    let mut snippet = Vec::with_capacity(to.saturating_sub(from) + 1);
    for ln in from..=to {
        let line_text = ln
            .checked_sub(1)
            .and_then(|i| file_lines.get(i))
            .copied()
            .unwrap_or("");
        snippet.push(format!(
            "    {ln}: {}",
            render_snippet_line(line_text, show_leading_tabs)
        ));
    }
    format!(
        "\n  Closest match near line {} (lines {from}-{to}){tab_legend}:\n{}",
        bs + 1,
        snippet.join("\n")
    )
}

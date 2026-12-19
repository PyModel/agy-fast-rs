//! Hunk planning, drift recovery, whitespace diagnostics, and EOL-preserving replacement.
//! Port of the hunk logic from `src/tools/apply-edits.ts`.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::utils::utf16::{js_trim, slice_safe_chars, utf16_len};

const MAX_NEARBY_LINES: usize = 26;
const MAX_DRIFT_RECOVERY_LINES: usize = 50;
const MAX_WS_SCAN_LINES: usize = 50_000;
const MAX_WS_COMPARISONS: usize = 200_000;
const MAX_EXTRA_WS_MATCHES: usize = 50;
const MAX_CLOSEST_EVALUATIONS: usize = 2_000;
const HUGE_FILE_FALLBACK_WINDOW_RADIUS: usize = 2_000;
const TAB_MARKER_LEGEND: &str = " (→ = \\t tab; use real \\t in target, not →)";

static RE_LEADING_SPACE_TAB: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^ *\t").ok());
static RE_LEADING_ARROW: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|\n)[\t ]*→").ok());
static RE_LINE_LEADING_ARROW: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[\t ]*→").ok());
static RE_LEADING_WS_ARROW: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[\t →]+").ok());
static RE_LEADING_WS_ARROW_OPT: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[\t →]*").ok());
static RE_LEADING_WS_PLUS: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^[\t ]+").ok());
static RE_LEADING_WS: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^[\t ]*").ok());
static RE_TRAILING_WS: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[\t ]*$").ok());
static RE_HAS_IDENT: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9_$\u{4e00}-\u{9fff}]").ok());
static RE_LINE_TOKEN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9_$]{3,}|[\u{4e00}-\u{9fff}]{2,}").ok());

#[derive(Debug, Clone)]
pub(super) struct NormalizedHunk {
    pub(super) target: Option<Value>,
    pub(super) replacement: Option<Value>,
    pub(super) start_line: Option<Value>,
    pub(super) end_line: Option<Value>,
    pub(super) replace_all: bool,
}

#[derive(Debug, Clone)]
pub(super) struct MatchSpan {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) replacement: String,
    pub(super) hunk_index: usize,
}

#[derive(Debug, Clone)]
pub(super) struct PlannedHunks {
    pub(super) new_normalized: String,
    pub(super) applied_matches: usize,
    pub(super) spans: Vec<MatchSpan>,
    pub(super) shifted_hunks: Vec<String>,
    pub(super) errors: Vec<String>,
}

pub(super) fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, &b) in text.as_bytes().iter().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

pub(super) fn offset_to_line(line_starts: &[usize], offset: usize) -> usize {
    let mut lo: usize = 0;
    let mut hi: isize = isize::try_from(line_starts.len()).unwrap_or(isize::MAX) - 1;
    while isize::try_from(lo).unwrap_or(isize::MAX) <= hi {
        let mid_isize = (isize::try_from(lo).unwrap_or(0) + hi) >> 1;
        let mid = usize::try_from(mid_isize).unwrap_or(0);
        if line_starts.get(mid).copied().unwrap_or(usize::MAX) <= offset {
            lo = mid + 1;
        } else {
            hi = mid_isize - 1;
        }
    }
    usize::try_from(hi + 1).unwrap_or(1).max(1)
}

fn format_match_line_range(
    line_starts: &[usize],
    offset: usize,
    length: usize,
    prefix: &str,
) -> String {
    let start_line = offset_to_line(line_starts, offset);
    let end_offset = if length > 0 {
        offset.saturating_add(length).saturating_sub(1)
    } else {
        offset
    };
    let end_line = offset_to_line(line_starts, end_offset);
    if start_line == end_line {
        format!("{prefix}{start_line}")
    } else {
        format!("{prefix}{start_line}-{prefix}{end_line}")
    }
}

fn js_string_of_value(val: &Value) -> String {
    match val {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .map(js_string_of_value)
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

fn parse_positive_line_bound(val: Option<&Value>, label: &str) -> Result<Option<usize>, String> {
    let Some(v) = val else {
        return Ok(None);
    };
    let Some(num) = v.as_f64() else {
        return Err(format!(
            "Invalid {label}: {} (must be integer >= 1)",
            js_string_of_value(v)
        ));
    };
    if !num.is_finite() || num < 1.0 {
        return Err(format!(
            "Invalid {label}: {} (must be integer >= 1)",
            js_string_of_value(v)
        ));
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "validated finite and >= 1.0; matches JS Math.trunc"
    )]
    let truncated = num.trunc() as usize;
    Ok(Some(truncated))
}

fn get_line_window_offsets(
    text_len: usize,
    line_starts: &[usize],
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Result<(usize, usize), String> {
    let total_lines = line_starts.len();
    let s_line = start_line.unwrap_or(1);

    if let Some(req_end) = end_line
        && req_end < s_line
    {
        return Err(format!(
            "Invalid line range: startLine ({s_line}) > endLine ({req_end}). Correct the line bounds for this path."
        ));
    }
    if start_line.is_some() && s_line > total_lines {
        return Ok((text_len, text_len));
    }

    let e_line = total_lines.min(end_line.unwrap_or(total_lines));
    let window_start = line_starts.get(s_line - 1).copied().unwrap_or(text_len);
    let window_end = if e_line < total_lines {
        line_starts.get(e_line).copied().unwrap_or(text_len)
    } else {
        text_len
    };
    Ok((window_start, window_end))
}

fn line_has_leading_tab(line: &str) -> bool {
    RE_LEADING_SPACE_TAB
        .as_ref()
        .is_some_and(|re| re.is_match(line))
}

fn region_has_leading_tab(file_lines: &[&str], from: usize, to: usize) -> bool {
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

fn file_has_leading_tab_sample(file_lines: &[&str], start_idx: usize, end_idx: usize) -> bool {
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

fn has_leading_tab_display_marker(text: &str) -> bool {
    RE_LEADING_ARROW
        .as_ref()
        .is_some_and(|re| re.is_match(text))
}

fn strip_leading_tab_display_markers(line: &str) -> String {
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

fn format_nearby_lines(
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

fn find_closest_region_snippet(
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

fn next_char_boundary(content: &str, offset: usize) -> usize {
    let Some(tail) = content.get(offset..) else {
        return content.len();
    };
    let Some(ch) = tail.chars().next() else {
        return content.len();
    };
    offset + ch.len_utf8()
}

fn has_overlapping_match(content: &str, target: &str, offset: usize, limit_end: usize) -> bool {
    if utf16_len(target) <= 1 {
        return false;
    }
    let next_start = next_char_boundary(content, offset);
    let bound_end = limit_end.min(offset.saturating_add(target.len().saturating_mul(2)));
    if next_start >= bound_end || next_start > content.len() {
        return false;
    }
    let Some(window) = content.as_bytes().get(next_start..bound_end) else {
        return false;
    };
    memchr::memmem::find(window, target.as_bytes()).is_some()
}

fn split_content_lines(normalized_content: &str) -> Vec<&str> {
    if normalized_content.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = normalized_content.split('\n').collect();
    if normalized_content.ends_with('\n') && lines.len() > 1 {
        lines.pop();
    }
    lines
}

pub(super) fn plan_hunks_for_content(
    normalized_content: &str,
    hunks: &[NormalizedHunk],
    display_path: &str,
) -> PlannedHunks {
    let mut line_starts = compute_line_starts(normalized_content);
    if !normalized_content.is_empty()
        && line_starts.last().copied() == Some(normalized_content.len())
    {
        line_starts.pop();
    }

    let mut spans: Vec<MatchSpan> = Vec::new();
    let mut shifted_hunks: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut cached_file_lines: Option<Vec<&str>> = None;
    let mut cached_trimmed_lines: Option<Vec<&str>> = None;

    for (idx, hunk) in hunks.iter().enumerate() {
        let Some(target_str) = hunk.target.as_ref().and_then(Value::as_str) else {
            errors.push(format!(
                "{display_path} hunk #{}: 'target' must be a non-empty string",
                idx + 1
            ));
            continue;
        };
        if target_str.is_empty() {
            errors.push(format!(
                "{display_path} hunk #{}: 'target' must be a non-empty string",
                idx + 1
            ));
            continue;
        }
        let Some(replacement_str) = hunk.replacement.as_ref().and_then(Value::as_str) else {
            errors.push(format!(
                "{display_path} hunk #{}: 'replacement' must be a string",
                idx + 1
            ));
            continue;
        };

        let norm_target = target_str.replace("\r\n", "\n");
        let norm_replacement = replacement_str.replace("\r\n", "\n");

        let parsed_start = match parse_positive_line_bound(hunk.start_line.as_ref(), "startLine") {
            Ok(v) => v,
            Err(msg) => {
                errors.push(format!("{display_path} hunk #{}: {msg}", idx + 1));
                continue;
            }
        };
        let parsed_end = match parse_positive_line_bound(hunk.end_line.as_ref(), "endLine") {
            Ok(v) => v,
            Err(msg) => {
                errors.push(format!("{display_path} hunk #{}: {msg}", idx + 1));
                continue;
            }
        };
        let (window_start, window_end) = match get_line_window_offsets(
            normalized_content.len(),
            &line_starts,
            parsed_start,
            parsed_end,
        ) {
            Ok(w) => w,
            Err(msg) => {
                errors.push(format!("{display_path} hunk #{}: {msg}", idx + 1));
                continue;
            }
        };

        let mut found_offsets: Vec<usize> = Vec::new();
        let mut pos = window_start;
        while pos + norm_target.len() <= window_end {
            let Some(slice) = normalized_content.get(pos..window_end) else {
                break;
            };
            let Some(rel) = slice.find(&norm_target) else {
                break;
            };
            let found = pos + rel;
            found_offsets.push(found);
            pos = found + norm_target.len().max(1);
        }

        if found_offsets.is_empty() {
            let has_range = parsed_start.is_some() || parsed_end.is_some();
            let range_note = if has_range {
                let s_disp = hunk
                    .start_line
                    .as_ref()
                    .map_or_else(|| "1".to_string(), js_string_of_value);
                let e_disp = hunk
                    .end_line
                    .as_ref()
                    .map_or_else(|| line_starts.len().to_string(), js_string_of_value);
                format!(" within lines {s_disp}-{e_disp}")
            } else {
                String::new()
            };
            let mut hint = " Re-read the file and copy the exact current target, including whitespace, or correct 'path'.".to_string();

            if has_range {
                let mut global_offsets: Vec<usize> = Vec::new();
                let mut g_pos = 0usize;
                while g_pos + norm_target.len() <= normalized_content.len()
                    && global_offsets.len() < 5
                {
                    let Some(slice) = normalized_content.get(g_pos..) else {
                        break;
                    };
                    let Some(rel) = slice.find(&norm_target) else {
                        break;
                    };
                    let found = g_pos + rel;
                    global_offsets.push(found);
                    g_pos = found + norm_target.len().max(1);
                }

                if let Some(&unique_offset) = global_offsets.first() {
                    let has_single_unambiguous = global_offsets.len() == 1
                        && !has_overlapping_match(
                            normalized_content,
                            &norm_target,
                            unique_offset,
                            normalized_content.len(),
                        );
                    if !hunk.replace_all && has_single_unambiguous {
                        let match_start_line = offset_to_line(&line_starts, unique_offset);
                        let match_end_offset = if norm_target.is_empty() {
                            unique_offset
                        } else {
                            unique_offset + norm_target.len() - 1
                        };
                        let match_end_line = offset_to_line(&line_starts, match_end_offset);
                        let req_start = parsed_start.unwrap_or(1);
                        let req_end =
                            parsed_end.unwrap_or_else(|| req_start.max(line_starts.len()));
                        let drift_lines = if match_end_line < req_start {
                            req_start - match_end_line
                        } else {
                            match_start_line.saturating_sub(req_end)
                        };
                        if drift_lines <= MAX_DRIFT_RECOVERY_LINES {
                            let from_label =
                                if parsed_end.is_none() && req_start > line_starts.len() {
                                    format!("{req_start}+")
                                } else if req_start == req_end {
                                    req_start.to_string()
                                } else {
                                    format!("{req_start}-{req_end}")
                                };
                            let to_label = format_match_line_range(
                                &line_starts,
                                unique_offset,
                                norm_target.len(),
                                "L",
                            );
                            shifted_hunks.push(format!("L{from_label}->{to_label}"));
                            spans.push(MatchSpan {
                                start: unique_offset,
                                end: unique_offset + norm_target.len(),
                                replacement: norm_replacement,
                                hunk_index: idx,
                            });
                            continue;
                        }
                    }

                    let hit_lines = global_offsets
                        .iter()
                        .map(|&o| format_match_line_range(&line_starts, o, norm_target.len(), "L"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let action = if has_single_unambiguous && !hunk.replace_all {
                        let first_line = offset_to_line(&line_starts, unique_offset);
                        let last_line = offset_to_line(
                            &line_starts,
                            unique_offset
                                .saturating_add(norm_target.len())
                                .saturating_sub(1),
                        );
                        format!(
                            "use startLine: {first_line}, endLine: {last_line} or omit both bounds."
                        )
                    } else if !hunk.replace_all {
                        if global_offsets.len() == 1 {
                            "include more surrounding text to disambiguate overlapping matches."
                                .to_string()
                        } else {
                            "narrow the bounds to one match or include more surrounding text."
                                .to_string()
                        }
                    } else {
                        "choose bounds covering the intended matches.".to_string()
                    };
                    hint = format!(
                        " Exact match found outside range at {hit_lines} — check 'path', then {action}"
                    );
                } else {
                    if let Some(s) = parsed_start
                        && s > line_starts.len()
                    {
                        let total_lines = line_starts.len();
                        let unit = if total_lines == 1 { "line" } else { "lines" };
                        errors.push(format!(
                            "{display_path} hunk #{}: startLine {s} exceeds file length ({total_lines} {unit}). Check 'path' and refresh the line bounds.",
                            idx + 1
                        ));
                        continue;
                    }
                    let eff_start = parsed_start.unwrap_or(1);
                    let eff_end = parsed_end.unwrap_or(line_starts.len());
                    let file_lines = cached_file_lines
                        .get_or_insert_with(|| split_content_lines(normalized_content));
                    let trimmed_ref = if file_lines.len() <= MAX_WS_SCAN_LINES {
                        Some(
                            cached_trimmed_lines
                                .get_or_insert_with(|| {
                                    file_lines.iter().map(|l| js_trim(l)).collect()
                                })
                                .as_slice(),
                        )
                    } else {
                        None
                    };
                    let (out_start, out_end) = if file_lines.len() > MAX_WS_SCAN_LINES {
                        (
                            Some(
                                eff_start
                                    .saturating_sub(HUGE_FILE_FALLBACK_WINDOW_RADIUS)
                                    .max(1),
                            ),
                            Some(
                                file_lines
                                    .len()
                                    .min(eff_end.saturating_add(HUGE_FILE_FALLBACK_WINDOW_RADIUS)),
                            ),
                        )
                    } else {
                        (None, None)
                    };
                    let ws_hint = detect_whitespace_mismatch_hint(
                        file_lines,
                        &norm_target,
                        Some(eff_start),
                        Some(eff_end),
                        false,
                        trimmed_ref,
                    )
                    .or_else(|| {
                        detect_whitespace_mismatch_hint(
                            file_lines,
                            &norm_target,
                            out_start,
                            out_end,
                            true,
                            trimmed_ref,
                        )
                    })
                    .unwrap_or_default();

                    let snippet_hint =
                        if eff_end.saturating_sub(eff_start) + 1 > MAX_NEARBY_LINES - 4 {
                            let s1 = find_closest_region_snippet(
                                file_lines,
                                &norm_target,
                                Some(eff_start),
                                Some(eff_end),
                                trimmed_ref,
                            );
                            if s1.is_empty() {
                                let s2 = find_closest_region_snippet(
                                    file_lines,
                                    &norm_target,
                                    out_start,
                                    out_end,
                                    trimmed_ref,
                                );
                                if s2.is_empty() {
                                    format_nearby_lines(file_lines, Some(eff_start), Some(eff_end))
                                } else {
                                    s2
                                }
                            } else {
                                s1
                            }
                        } else {
                            format_nearby_lines(file_lines, parsed_start, parsed_end)
                        };
                    hint = if ws_hint.is_empty() {
                        format!("{hint}{snippet_hint}")
                    } else {
                        format!("{ws_hint}{snippet_hint}")
                    };
                }
            } else {
                let file_lines = cached_file_lines
                    .get_or_insert_with(|| split_content_lines(normalized_content));
                let trimmed_ref = if file_lines.len() <= MAX_WS_SCAN_LINES {
                    Some(
                        cached_trimmed_lines
                            .get_or_insert_with(|| file_lines.iter().map(|l| js_trim(l)).collect())
                            .as_slice(),
                    )
                } else {
                    None
                };
                let ws_hint = detect_whitespace_mismatch_hint(
                    file_lines,
                    &norm_target,
                    None,
                    None,
                    false,
                    trimmed_ref,
                )
                .unwrap_or_default();
                let snippet_hint =
                    find_closest_region_snippet(file_lines, &norm_target, None, None, trimmed_ref);
                hint = if ws_hint.is_empty() {
                    format!("{hint}{snippet_hint}")
                } else {
                    format!("{ws_hint}{snippet_hint}")
                };
            }

            errors.push(format!(
                "{display_path} hunk #{}: target text not found{range_note}.{hint}",
                idx + 1
            ));
            continue;
        }

        let is_ambiguous = !hunk.replace_all
            && (found_offsets.len() > 1
                || (found_offsets.len() == 1
                    && found_offsets.first().is_some_and(|&off| {
                        has_overlapping_match(normalized_content, &norm_target, off, window_end)
                    })));
        if is_ambiguous {
            let lines = found_offsets
                .iter()
                .take(10)
                .map(|&o| format_match_line_range(&line_starts, o, norm_target.len(), ""))
                .collect::<Vec<_>>()
                .join(", ");
            if found_offsets.len() == 1 {
                errors.push(format!(
                    "{display_path} hunk #{}: target has overlapping matches (line: {lines}). Include more surrounding text to make the match unambiguous. Set replaceAll: true only if non-overlapping matches in scope should all change.",
                    idx + 1
                ));
            } else {
                errors.push(format!(
                    "{display_path} hunk #{}: target matched {} times (lines: {lines}). Narrow the line bounds or include more surrounding text. Set replaceAll: true only if every match in scope should change.",
                    idx + 1,
                    found_offsets.len()
                ));
            }
            continue;
        }

        for start in found_offsets {
            spans.push(MatchSpan {
                start,
                end: start + norm_target.len(),
                replacement: norm_replacement.clone(),
                hunk_index: idx,
            });
        }
    }

    if !errors.is_empty() {
        return PlannedHunks {
            new_normalized: normalized_content.to_string(),
            applied_matches: 0,
            spans: Vec::new(),
            shifted_hunks: Vec::new(),
            errors,
        };
    }

    spans.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)));
    for pair in spans.windows(2) {
        if let [prev, curr] = pair
            && curr.start < prev.end
        {
            let line = offset_to_line(&line_starts, curr.start);
            errors.push(format!(
                "{display_path}: hunk #{} and hunk #{} overlap near line {line}. Combine them into one hunk using the current file text as the target.",
                prev.hunk_index + 1,
                curr.hunk_index + 1
            ));
        }
    }

    if !errors.is_empty() {
        return PlannedHunks {
            new_normalized: normalized_content.to_string(),
            applied_matches: 0,
            spans: Vec::new(),
            shifted_hunks: Vec::new(),
            errors,
        };
    }

    let mut out = String::with_capacity(normalized_content.len());
    let mut cursor = 0usize;
    for span in &spans {
        if let Some(prefix) = normalized_content.get(cursor..span.start) {
            out.push_str(prefix);
        }
        out.push_str(&span.replacement);
        cursor = span.end;
    }
    if let Some(tail) = normalized_content.get(cursor..) {
        out.push_str(tail);
    }

    PlannedHunks {
        new_normalized: out,
        applied_matches: spans.len(),
        spans,
        shifted_hunks,
        errors: Vec::new(),
    }
}

struct NormToRawCursor<'a> {
    bytes: &'a [u8],
    norm_pos: usize,
    raw_pos: usize,
}

impl<'a> NormToRawCursor<'a> {
    const fn new(raw_content: &'a str) -> Self {
        Self {
            bytes: raw_content.as_bytes(),
            norm_pos: 0,
            raw_pos: 0,
        }
    }

    fn advance_to(&mut self, target_norm: usize) -> usize {
        while self.norm_pos < target_norm && self.raw_pos < self.bytes.len() {
            let rem = target_norm - self.norm_pos;
            let tail = self.bytes.get(self.raw_pos..).unwrap_or(&[]);
            match memchr::memchr(b'\r', tail) {
                None => {
                    let step = rem.min(tail.len());
                    self.raw_pos += step;
                    self.norm_pos += step;
                }
                Some(dist) if dist >= rem => {
                    self.raw_pos += rem;
                    self.norm_pos += rem;
                }
                Some(dist) => {
                    self.raw_pos += dist;
                    self.norm_pos += dist;
                    if self.bytes.get(self.raw_pos + 1) == Some(&b'\n') {
                        self.raw_pos += 2;
                        self.norm_pos += 1;
                    } else {
                        self.raw_pos += 1;
                        self.norm_pos += 1;
                    }
                }
            }
        }
        self.raw_pos.min(self.bytes.len())
    }
}

fn detect_local_span_eol(
    raw_content: &str,
    raw_start: usize,
    raw_end: usize,
    fallback_eol: &'static str,
) -> &'static str {
    let bytes = raw_content.as_bytes();
    let mut crlf_count = 0usize;
    let mut lf_only_count = 0usize;
    for i in raw_start..raw_end.min(bytes.len()) {
        if bytes.get(i) == Some(&b'\n') {
            if i > raw_start && bytes.get(i - 1) == Some(&b'\r') {
                crlf_count += 1;
            } else {
                lf_only_count += 1;
            }
        }
    }
    if crlf_count > lf_only_count {
        return "\r\n";
    }
    if lf_only_count > crlf_count {
        return "\n";
    }

    for i in raw_end..bytes.len() {
        if bytes.get(i) == Some(&b'\n') {
            return if i > 0 && bytes.get(i - 1) == Some(&b'\r') {
                "\r\n"
            } else {
                "\n"
            };
        }
    }

    let mut i = raw_start;
    while i > 0 {
        i -= 1;
        if bytes.get(i) == Some(&b'\n') {
            return if i > 0 && bytes.get(i - 1) == Some(&b'\r') {
                "\r\n"
            } else {
                "\n"
            };
        }
    }

    fallback_eol
}

pub(super) fn apply_spans_preserving_mixed_eol(
    raw_content: &str,
    spans: &[MatchSpan],
    fallback_eol: &'static str,
) -> String {
    let mut cursor = NormToRawCursor::new(raw_content);
    let mut out = String::with_capacity(raw_content.len());
    let mut raw_cursor = 0usize;
    for span in spans {
        let raw_start = cursor.advance_to(span.start);
        let raw_end = cursor.advance_to(span.end);
        if let Some(prefix) = raw_content.get(raw_cursor..raw_start) {
            out.push_str(prefix);
        }
        let local_eol = detect_local_span_eol(raw_content, raw_start, raw_end, fallback_eol);
        if local_eol == "\r\n" {
            out.push_str(&span.replacement.replace('\n', "\r\n"));
        } else {
            out.push_str(&span.replacement);
        }
        raw_cursor = raw_end;
    }
    if let Some(tail) = raw_content.get(raw_cursor..) {
        out.push_str(tail);
    }
    out
}

pub(super) fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let bytes = text.as_bytes();
    let end = if text.ends_with('\n') {
        bytes.len() - 1
    } else {
        bytes.len()
    };
    if end == 0 {
        return 1;
    }
    let mut count = 1usize;
    for &b in bytes.get(..end).unwrap_or(&[]) {
        if b == b'\n' {
            count += 1;
        }
    }
    count
}

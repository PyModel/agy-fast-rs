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
            let search_len = rem.min(tail.len());
            let window = tail.get(..search_len).unwrap_or(tail);
            match memchr::memchr(b'\r', window) {
                None => {
                    self.raw_pos += search_len;
                    self.norm_pos += search_len;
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

struct EolBitset {
    crlf: Vec<u64>,
    len: usize,
}

impl EolBitset {
    fn new(raw: &str) -> Self {
        let mut crlf = Vec::new();
        let mut len = 0;
        for pos in memchr::memchr_iter(b'\n', raw.as_bytes()) {
            if len % 64 == 0 {
                crlf.push(0);
            }
            if pos > 0
                && raw.as_bytes().get(pos - 1) == Some(&b'\r')
                && let Some(word) = crlf.last_mut()
            {
                *word |= 1u64 << (len % 64);
            }
            len += 1;
        }
        Self { crlf, len }
    }

    fn at(&self, line: usize) -> &'static str {
        let i = line.min(self.len.saturating_sub(1));
        if self
            .crlf
            .get(i / 64)
            .is_some_and(|word| word & (1 << (i % 64)) != 0)
        {
            "\r\n"
        } else {
            "\n"
        }
    }
}

fn narrow_span<'a>(old: &str, span: &'a MatchSpan) -> (usize, usize, &'a str) {
    let new = span.replacement.as_str();
    let prefix = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    let old_tail = old.get(prefix..).unwrap_or_default();
    let new_tail = new.get(prefix..).unwrap_or_default();
    let suffix = old_tail
        .chars()
        .rev()
        .zip(new_tail.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    (
        span.start + prefix,
        span.end - suffix,
        new_tail.get(..new_tail.len() - suffix).unwrap_or_default(),
    )
}

fn push_raw_preserving_cr(out: &mut String, raw_chunk: &str) {
    if !raw_chunk.is_empty() {
        // Keep a trailing literal CR in the previous replacement distinct from an adjacent LF.
        if out.ends_with('\r') && raw_chunk.starts_with('\n') {
            out.push('\r');
        }
        out.push_str(raw_chunk);
    }
}

pub(super) fn apply_spans_preserving_mixed_eol(
    raw_content: &str,
    spans: &[MatchSpan],
    normalized: &str,
) -> String {
    let endings = EolBitset::new(raw_content);
    let mut line = 0;
    let mut cursor = NormToRawCursor::new(raw_content);
    let mut out = String::with_capacity(raw_content.len());
    let mut raw_cursor = 0usize;
    for span in spans {
        let old = normalized.get(span.start..span.end).unwrap_or_default();
        let (start, end, replacement) = narrow_span(old, span);
        let raw_start = cursor.advance_to(start);
        let raw_end = cursor.advance_to(end);
        if let Some(prefix) = raw_content.get(raw_cursor..raw_start) {
            push_raw_preserving_cr(&mut out, prefix);
            line += memchr::memchr_iter(b'\n', prefix.as_bytes()).count();
        }
        let removed = raw_content.get(raw_start..raw_end).unwrap_or_default();
        let next_line = line + memchr::memchr_iter(b'\n', removed.as_bytes()).count();
        for segment in replacement.split_inclusive('\n') {
            if let Some(body) = segment.strip_suffix('\n') {
                out.push_str(body);
                // Keep a literal CR distinct from the newline on the next normalized read.
                out.push_str(if out.ends_with('\r') {
                    "\r\n"
                } else {
                    endings.at(line)
                });
                line = (line + 1).min(next_line);
            } else {
                out.push_str(segment);
            }
        }
        line = next_line;
        raw_cursor = raw_end;
    }
    if let Some(tail) = raw_content.get(raw_cursor..) {
        push_raw_preserving_cr(&mut out, tail);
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

mod diagnostics;
use diagnostics::{
    detect_whitespace_mismatch_hint, find_closest_region_snippet, format_nearby_lines,
};

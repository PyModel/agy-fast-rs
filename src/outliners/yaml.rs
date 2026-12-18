//! Markdown, JSON, and YAML outliners (port of `src/tools/outliners/yaml.ts`).

use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::utils::utf16::{is_js_whitespace, js_trim};

use super::types::SymbolEntry;

const YAML_SECTION_PARENTS: &[&str] = &[
    "jobs",
    "services",
    "packages",
    "paths",
    "components",
    "environments",
    "workflows",
    "stages",
    "pipelines",
    "containers",
    "volumes",
    "networks",
    "resources",
    "definitions",
    "schemas",
    "scripts",
    "tasks",
    "targets",
    "profiles",
    "spec",
];

static MD_FENCE_CLOSE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(`{3,}|~{3,})\s*$").ok());
static MD_FENCE_OPEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(`{3,}|~{3,})(.*)$").ok());
static MD_HEADING_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(#{1,6})\s+(.+?)\s*#*$").ok());

static YAML_KEY_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"^(?:"((?:[^"\\]|\\.)+)"|'((?:[^']|'')+)'|([A-Za-z0-9_./{}-]+))\s*:(?:\s*(?:#.*)?$|\s+((?s:.*)))$"#,
    )
    .ok()
});
static YAML_BLOCK_SCALAR_TAIL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:![^\s]+|&[^\s]+)\s+)*[|>](?:[+-]|[0-9]+[+-]?|[+-][0-9]+)?(?:\s+#.*|\s*)$")
        .ok()
});
static YAML_DOC_BOUNDARY_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:---|\.\.\.)(?:\s+#.*|\s*)$").ok());

#[inline]
fn re_is_match(re: &LazyLock<Option<Regex>>, text: &str) -> bool {
    re.as_ref().is_some_and(|r| r.is_match(text))
}

#[inline]
fn re_captures<'t>(re: &LazyLock<Option<Regex>>, text: &'t str) -> Option<Captures<'t>> {
    re.as_ref().and_then(|r| r.captures(text))
}

#[inline]
fn next_char_len(text: &str, idx: usize) -> usize {
    text.get(idx..)
        .and_then(|s| s.chars().next())
        .map_or(1, char::len_utf8)
}

#[inline]
fn prev_char_is_ws(text: &str, idx: usize) -> bool {
    text.get(..idx)
        .and_then(|s| s.chars().next_back())
        .is_some_and(is_js_whitespace)
}

struct MarkdownHeading {
    level: usize,
    text: String,
    line: usize,
}

#[must_use]
pub fn extract_markdown_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut headings: Vec<MarkdownHeading> = Vec::new();
    let mut active_fence_char: Option<u8> = None;
    let mut active_fence_len: usize = 0;

    for (i, line) in lines.iter().enumerate() {
        let trimmed = js_trim(line);
        if let Some(fence_ch) = active_fence_char {
            if let Some(close_match) = re_captures(&MD_FENCE_CLOSE_RE, trimmed)
                && let Some(marker) = close_match.get(1).map(|m| m.as_str())
                && marker.as_bytes().first().copied() == Some(fence_ch)
                && marker.len() >= active_fence_len
            {
                active_fence_char = None;
                active_fence_len = 0;
            }
            continue;
        }
        if let Some(open_match) = re_captures(&MD_FENCE_OPEN_RE, trimmed)
            && let Some(marker) = open_match.get(1).map(|m| m.as_str())
        {
            let info = open_match.get(2).map_or("", |m| m.as_str());
            let first = marker.as_bytes().first().copied();
            // CommonMark: backtick fence info strings cannot contain backticks.
            if first != Some(b'`') || !info.contains('`') {
                active_fence_char = first;
                active_fence_len = marker.len();
                continue;
            }
        }
        if let Some(cap) = re_captures(&MD_HEADING_RE, line)
            && let (Some(hashes), Some(body)) = (cap.get(1), cap.get(2))
        {
            headings.push(MarkdownHeading {
                level: hashes.as_str().len(),
                text: js_trim(body.as_str()).to_string(),
                line: i + 1,
            });
        }
    }

    headings
        .iter()
        .enumerate()
        .map(|(idx, h)| {
            let mut end_line = lines.len();
            for next in headings.get(idx + 1..).unwrap_or(&[]) {
                if next.level <= h.level {
                    end_line = next.line.saturating_sub(1);
                    break;
                }
            }
            SymbolEntry {
                kind: format!("h{}", h.level),
                name: h.text.clone(),
                start_line: h.line,
                end_line: h.line.max(end_line),
                depth: 2.min(h.level.saturating_sub(1)),
                detail: None,
            }
        })
        .collect()
}

fn extract_json_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    // Track structural JSON container depth (`{` vs `[`) outside strings so 0-indent,
    // 2/4-space, and tab-formatted root objects emit exact root keys while root arrays
    // skip element duplicates.
    let mut stack: Vec<u8> = Vec::new();
    let mut active_sym_idx: Option<usize> = None;
    let mut in_string = false;
    let mut escape = false;

    for (i, line) in lines.iter().enumerate() {
        let bytes = line.as_bytes();
        let mut c = 0usize;
        while c < bytes.len() {
            let ch = bytes[c];
            if escape {
                escape = false;
                c += next_char_len(line, c);
                continue;
            }
            if in_string {
                if ch == b'\\' {
                    escape = true;
                } else if ch == b'"' {
                    in_string = false;
                }
                c += if ch < 0x80 { 1 } else { next_char_len(line, c) };
                continue;
            }
            // JSONC comments
            if ch == b'/' && bytes.get(c + 1).copied() == Some(b'/') {
                break;
            }
            if ch == b'"' {
                if stack.len() == 1 && stack.first().copied() == Some(b'{') {
                    let mut end_quote = c + 1;
                    let mut str_esc = false;
                    while end_quote < bytes.len() {
                        let sc = bytes[end_quote];
                        if str_esc {
                            str_esc = false;
                            end_quote += next_char_len(line, end_quote);
                        } else if sc == b'\\' {
                            str_esc = true;
                            end_quote += 1;
                        } else if sc == b'"' {
                            break;
                        } else {
                            end_quote += if sc < 0x80 {
                                1
                            } else {
                                next_char_len(line, end_quote)
                            };
                        }
                    }
                    if end_quote < bytes.len() {
                        let key_name = line.get(c + 1..end_quote).unwrap_or("");
                        let mut colon_idx = end_quote + 1;
                        while colon_idx < bytes.len() {
                            if let Some(wc) = line.get(colon_idx..).and_then(|s| s.chars().next())
                                && is_js_whitespace(wc)
                            {
                                colon_idx += wc.len_utf8();
                            } else {
                                break;
                            }
                        }
                        if bytes.get(colon_idx).copied() == Some(b':') {
                            if let Some(idx) = active_sym_idx
                                && let Some(sym) = symbols.get_mut(idx)
                            {
                                sym.end_line = sym.start_line.max(i);
                            }
                            let new_idx = symbols.len();
                            symbols.push(SymbolEntry {
                                kind: "key".to_string(),
                                name: key_name.to_string(),
                                start_line: i + 1,
                                end_line: i + 1,
                                depth: 0,
                                detail: None,
                            });
                            active_sym_idx = Some(new_idx);
                            c = colon_idx + 1;
                            continue;
                        }
                    }
                }
                in_string = true;
                c += 1;
                continue;
            }
            if ch == b'{' || ch == b'[' {
                stack.push(ch);
                if stack.len() == 1 {
                    active_sym_idx = None;
                }
            } else if ch == b'}' || ch == b']' {
                if stack.len() == 1
                    && let Some(idx) = active_sym_idx.take()
                    && let Some(sym) = symbols.get_mut(idx)
                {
                    let candidate = if i + 1 > sym.start_line { i } else { i + 1 };
                    sym.end_line = sym.start_line.max(candidate);
                }
                stack.pop();
            } else if ch == b','
                && stack.len() == 1
                && let Some(idx) = active_sym_idx.take()
                && let Some(sym) = symbols.get_mut(idx)
            {
                sym.end_line = i + 1;
            }
            c += if ch < 0x80 { 1 } else { next_char_len(line, c) };
        }
    }

    if let Some(idx) = active_sym_idx
        && let Some(sym) = symbols.get_mut(idx)
    {
        sym.end_line = sym.start_line.max(lines.len());
    }
    symbols
}

struct YamlRawEntry {
    line_num: usize,
    indent: usize,
    key_name: String,
    has_inline_scalar_value: bool,
    is_doc_boundary: bool,
}

#[derive(Default)]
struct YamlFlowState {
    flow_depth: usize,
    multi_quote: Option<u8>,
}

fn scan_yaml_flow_from(
    text: &str,
    start_col: usize,
    initial_can_open: bool,
    state: &mut YamlFlowState,
) {
    let bytes = text.as_bytes();
    let mut line_quote: Option<u8> = None;
    let mut can_open = initial_can_open;
    let mut c = start_col;

    while c < bytes.len() {
        let ch = bytes[c];
        if let Some(q) = line_quote {
            if q == b'"' && ch == b'\\' {
                c += 1;
                if c < bytes.len() {
                    c += next_char_len(text, c);
                }
                continue;
            }
            if q == b'\'' && ch == b'\'' && bytes.get(c + 1).copied() == Some(b'\'') {
                c += 2;
                continue;
            }
            if ch == q {
                line_quote = None;
                can_open = false;
                c += 1;
                continue;
            }
            c += if ch < 0x80 { 1 } else { next_char_len(text, c) };
            continue;
        }
        if ch == b' ' || ch == b'\t' {
            c += 1;
            continue;
        }
        if ch == b'#' && (c == 0 || prev_char_is_ws(text, c)) {
            break;
        }
        if can_open && (ch == b'"' || ch == b'\'') {
            line_quote = Some(ch);
            can_open = false;
            c += 1;
            continue;
        }
        if can_open && (ch == b'{' || ch == b'[') {
            state.flow_depth += 1;
            can_open = true;
            c += 1;
            continue;
        }
        if ch == b'}' || ch == b']' {
            state.flow_depth = state.flow_depth.saturating_sub(1);
            can_open = false;
            if state.flow_depth == 0 {
                break;
            }
            c += 1;
            continue;
        }
        if ch == b',' {
            can_open = true;
            c += 1;
            continue;
        }
        if ch == b':' {
            let next_ok = text
                .get(c + 1..)
                .and_then(|s| s.chars().next())
                .is_none_or(|nc| is_js_whitespace(nc) || matches!(nc, ',' | '}' | ']'));
            if next_ok {
                can_open = true;
                c += 1;
                continue;
            }
        }
        // Inside a plain flow scalar/key (e.g. `[Don't panic, foo]`):
        // apostrophes and `{`/`[` mid-word do not start quotes or nested flow collections.
        can_open = false;
        c += if ch < 0x80 { 1 } else { next_char_len(text, c) };
    }

    if line_quote.is_some() {
        state.multi_quote = line_quote;
    }
}

/// Inspect a YAML value fragment starting at a valid token boundary (after `: `,
/// `- `, or trimmed line start outside flow). Only a leading quote (`'`/`"`) or
/// flow opener (`{`/`[`), optionally preceded by `!tag` / `&anchor`, enters
/// multiline quote or flow state; plain scalars like `Don't panic` or
/// `Use { for blocks` never trigger quotes or flow depth.
fn scan_yaml_value_boundary(value_text: &str, state: &mut YamlFlowState) {
    let bytes = value_text.as_bytes();
    let len = bytes.len();
    let mut c = 0usize;

    while c < len {
        while c < len && matches!(bytes[c], b' ' | b'\t') {
            c += 1;
        }
        if c >= len {
            return;
        }
        let ch = bytes[c];
        // Skip leading YAML tags (`!tag`, `!!str`) or anchors (`&anchor`).
        if ch == b'!' || ch == b'&' {
            while c < len && !matches!(bytes[c], b' ' | b'\t') {
                c += if bytes[c] < 0x80 {
                    1
                } else {
                    next_char_len(value_text, c)
                };
            }
            continue;
        }
        if ch == b'#' {
            return;
        }
        if ch == b'"' || ch == b'\'' {
            let q = ch;
            c += 1;
            while c < len {
                if q == b'"' && bytes[c] == b'\\' {
                    c += 1;
                    if c < len {
                        c += next_char_len(value_text, c);
                    }
                    continue;
                }
                if q == b'\'' && bytes[c] == b'\'' && bytes.get(c + 1).copied() == Some(b'\'') {
                    c += 2;
                    continue;
                }
                if bytes[c] == q {
                    return;
                }
                c += if bytes[c] < 0x80 {
                    1
                } else {
                    next_char_len(value_text, c)
                };
            }
            state.multi_quote = Some(q);
            return;
        }
        if ch == b'{' || ch == b'[' {
            state.flow_depth += 1;
            scan_yaml_flow_from(value_text, c + 1, true, state);
            return;
        }
        // Plain scalar: ignore any embedded apostrophes, quotes, `{`, or `[`.
        return;
    }
}

fn trim_trailing_blank_yaml_line(
    lines: &[String],
    start_line: usize,
    raw_end_line: usize,
) -> usize {
    let mut end = raw_end_line;
    while end > start_line {
        let is_blank = lines.get(end - 1).is_none_or(|l| js_trim(l).is_empty());
        if !is_blank {
            break;
        }
        end -= 1;
    }
    start_line.max(end)
}

pub(crate) fn extract_json_yaml_symbols(lines: &[String], is_json: bool) -> Vec<SymbolEntry> {
    if is_json {
        return extract_json_symbols(lines);
    }

    // YAML outlining with depth-1 section children, block-scalar skipping,
    // token-boundary quote/flow tracking (so unquoted apostrophes / `{`/`[` in prose
    // never latch across lines), and sequence-item map tracking.
    let mut raw_entries: Vec<YamlRawEntry> = Vec::new();
    let mut block_scalar_base_indent: Option<usize> = None;
    let mut flow_state = YamlFlowState::default();
    let mut seq_item_indent: Option<usize> = None;

    for (i, line) in lines.iter().enumerate() {
        let trimmed = js_trim(line);
        let bytes = line.as_bytes();

        let mut indent = 0usize;
        let mut ws_chars = 0usize;
        for &b in bytes {
            if b == b' ' {
                indent += 1;
                ws_chars += 1;
            } else if b == b'\t' {
                indent += 2;
                ws_chars += 1;
            } else {
                break;
            }
        }

        if let Some(base_ind) = block_scalar_base_indent {
            if trimmed.is_empty() || indent > base_ind {
                continue;
            }
            block_scalar_base_indent = None;
        }

        if let Some(mq) = flow_state.multi_quote {
            let mut resume_col: Option<usize> = None;
            let mut c = 0usize;
            while c < bytes.len() {
                if mq == b'"' && bytes[c] == b'\\' {
                    c += 1;
                    if c < bytes.len() {
                        c += next_char_len(line, c);
                    }
                    continue;
                }
                if mq == b'\'' && bytes[c] == b'\'' && bytes.get(c + 1).copied() == Some(b'\'') {
                    c += 2;
                    continue;
                }
                if bytes[c] == mq {
                    flow_state.multi_quote = None;
                    resume_col = Some(c + 1);
                    break;
                }
                c += if bytes[c] < 0x80 {
                    1
                } else {
                    next_char_len(line, c)
                };
            }
            if flow_state.multi_quote.is_none()
                && let Some(rc) = resume_col
                && flow_state.flow_depth > 0
            {
                scan_yaml_flow_from(line, rc, false, &mut flow_state);
            }
            continue;
        }

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if indent == 0 && re_is_match(&YAML_DOC_BOUNDARY_RE, trimmed) {
            raw_entries.push(YamlRawEntry {
                line_num: i + 1,
                indent: 0,
                key_name: String::new(),
                has_inline_scalar_value: false,
                is_doc_boundary: true,
            });
            flow_state.flow_depth = 0;
            seq_item_indent = None;
            continue;
        }

        let was_in_flow = flow_state.flow_depth > 0;
        let after_indent = line.get(ws_chars..).unwrap_or("");

        if was_in_flow {
            scan_yaml_flow_from(line, ws_chars, true, &mut flow_state);
            continue;
        }

        let is_seq_item = after_indent.strip_prefix('-').is_some_and(|rest| {
            rest.is_empty() || rest.chars().next().is_some_and(is_js_whitespace)
        });
        if is_seq_item {
            if seq_item_indent.is_none_or(|cur| indent < cur) {
                seq_item_indent = Some(indent);
            }
            let seq_rest = after_indent
                .get(1..)
                .unwrap_or("")
                .trim_start_matches(is_js_whitespace);
            if re_is_match(&YAML_BLOCK_SCALAR_TAIL_RE, seq_rest) {
                block_scalar_base_indent = Some(indent);
                continue;
            }
            if let Some(seq_key_match) = re_captures(&YAML_KEY_RE, seq_rest) {
                let seq_tail = js_trim(seq_key_match.get(4).map_or("", |m| m.as_str()));
                if re_is_match(&YAML_BLOCK_SCALAR_TAIL_RE, seq_tail) {
                    block_scalar_base_indent = Some(indent);
                    continue;
                }
                scan_yaml_value_boundary(seq_tail, &mut flow_state);
            } else {
                scan_yaml_value_boundary(seq_rest, &mut flow_state);
            }
            continue;
        }

        if seq_item_indent.is_some_and(|cur| indent <= cur) {
            seq_item_indent = None;
        }
        let inside_seq_item = seq_item_indent.is_some_and(|cur| indent > cur);

        let km = re_captures(&YAML_KEY_RE, after_indent);
        let matched_key = km.as_ref().and_then(|cap| {
            cap.get(1)
                .or_else(|| cap.get(2))
                .or_else(|| cap.get(3))
                .map(|m| m.as_str())
                .filter(|s| !s.is_empty())
        });
        let inline_tail = km
            .as_ref()
            .and_then(|cap| cap.get(4))
            .map_or("", |m| js_trim(m.as_str()));

        if let Some(key) = matched_key {
            if re_is_match(&YAML_BLOCK_SCALAR_TAIL_RE, inline_tail) {
                if !inside_seq_item {
                    raw_entries.push(YamlRawEntry {
                        line_num: i + 1,
                        indent,
                        key_name: key.to_string(),
                        has_inline_scalar_value: true,
                        is_doc_boundary: false,
                    });
                }
                block_scalar_base_indent = Some(indent);
                continue;
            }
            scan_yaml_value_boundary(inline_tail, &mut flow_state);
            if !inside_seq_item {
                raw_entries.push(YamlRawEntry {
                    line_num: i + 1,
                    indent,
                    key_name: key.to_string(),
                    has_inline_scalar_value: !inline_tail.is_empty()
                        && !inline_tail.starts_with('#'),
                    is_doc_boundary: false,
                });
            }
        } else {
            scan_yaml_value_boundary(after_indent, &mut flow_state);
        }
    }

    let top_indices: Vec<usize> = raw_entries
        .iter()
        .enumerate()
        .filter_map(|(r, entry)| (entry.indent == 0).then_some(r))
        .collect();

    let mut symbols: Vec<SymbolEntry> = Vec::new();
    for (t, &raw_idx) in top_indices.iter().enumerate() {
        let Some(entry) = raw_entries.get(raw_idx) else {
            continue;
        };
        if entry.is_doc_boundary {
            continue;
        }

        let next_top_raw_idx = top_indices.get(t + 1).copied();
        let raw_bound = next_top_raw_idx
            .and_then(|idx| raw_entries.get(idx))
            .map_or(lines.len(), |next| next.line_num.saturating_sub(1));
        let parent_end_line = trim_trailing_blank_yaml_line(lines, entry.line_num, raw_bound);

        symbols.push(SymbolEntry {
            kind: "key".to_string(),
            name: entry.key_name.clone(),
            start_line: entry.line_num,
            end_line: parent_end_line,
            depth: 0,
            detail: None,
        });

        if !entry.has_inline_scalar_value {
            let slice_end = next_top_raw_idx.unwrap_or(raw_entries.len());
            let sub_slice = raw_entries.get(raw_idx + 1..slice_end).unwrap_or(&[]);
            let child_indent = sub_slice
                .iter()
                .filter(|cand| cand.indent > 0)
                .map(|cand| cand.indent)
                .min();

            if let Some(ci) = child_indent {
                let children: Vec<&YamlRawEntry> =
                    sub_slice.iter().filter(|c| c.indent == ci).collect();
                let parent_span = parent_end_line.saturating_sub(entry.line_num);
                let should_expand_children = children.len() >= 2
                    || (children.len() == 1
                        && parent_span >= 3
                        && (YAML_SECTION_PARENTS.contains(&entry.key_name.as_str())
                            || parent_span >= 6));

                if should_expand_children {
                    for (c_idx, child) in children.iter().enumerate() {
                        let raw_child_end = children
                            .get(c_idx + 1)
                            .map_or(parent_end_line, |next| next.line_num.saturating_sub(1));
                        symbols.push(SymbolEntry {
                            kind: "section".to_string(),
                            name: format!("{}.{}", entry.key_name, child.key_name),
                            start_line: child.line_num,
                            end_line: trim_trailing_blank_yaml_line(
                                lines,
                                child.line_num,
                                raw_child_end,
                            ),
                            depth: 1,
                            detail: None,
                        });
                    }
                }
            }
        }
    }

    symbols
}

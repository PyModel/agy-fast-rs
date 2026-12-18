//! HTML, Vue/Svelte SFC, Astro, and CSS symbol outliners
//! (port of `src/tools/outliners/markup-sfc.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::brace_scanner::{
    LineRegexCache, create_line_regex_cache, find_brace_block_end,
    find_closing_regex_slash_on_line, is_jsx_self_closing_slash, is_regex_start_context,
    scan_braces_on_line,
};
use super::ts_js::extract_ts_js_symbols;
use super::types::{BraceLang, ScanState, SymbolEntry};
use crate::utils::utf16::{floor_boundary, is_js_whitespace, js_trim, slice_safe_chars, utf16_len};

const MAX_HTML_DEPTH: usize = 2;
const MAX_TAG_HEADER_SCAN: usize = 8192;

static WS_RUN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[\s\u{feff}]+").ok());
static AT_RULE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^@((?i-u:layer|media|keyframes|supports|container|font-face|theme))(?-u:\b)([^{;]*)",
    )
    .ok()
});
// Split the `html...` lookahead `(?=\s|[,{])` from TS line 25 into two alternatives.
static TOKEN_BLOCK_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:(:root(?-u:\b)|\[data-theme[^\]]*\]|body(?-u:\b))[^{;]*\{|(html(?:\[[^\]]+\]|\.[A-Za-z_-](?:(?-u:\w)|-)*)?)(?:\{|[\s\u{feff},][^{;]*\{))",
    )
    .ok()
});
static SECTION_COMMENT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^/\*[\s\u{feff}]*[=\-*#]*[\s\u{feff}]*([^*/=][^*/]{1,70}?)[\s\u{feff}]*[=\-*#]*[\s\u{feff}]*\*/$",
    )
    .ok()
});
static COMPONENT_LANDMARK_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[A-Z][A-Za-z0-9]*\.)?(?:[A-Z][A-Za-z0-9]*)?(?:Modal|Drawer|Dialog|Panel|Tabs?|View|Page|Form)$",
    )
    .ok()
});
static IGNORED_COMMENT_PREFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?i-u:eslint|prettier|istanbul|c8|v8|@ts-)").ok());

static CLOSE_SCRIPT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"</(?i-u:script)[\s\u{feff}]*>").ok());
static CLOSE_STYLE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"</(?i-u:style)[\s\u{feff}]*>").ok());
static CLOSE_TEXTAREA_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"</(?i-u:textarea)[\s\u{feff}]*>").ok());
static CLOSE_TITLE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"</(?i-u:title)[\s\u{feff}]*>").ok());
static CLOSE_XMP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"</(?i-u:xmp)[\s\u{feff}]*>").ok());
static CLOSE_NOEMBED_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"</(?i-u:noembed)[\s\u{feff}]*>").ok());
static CLOSE_NOFRAMES_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"</(?i-u:noframes)[\s\u{feff}]*>").ok());

#[inline]
fn next_char_at(text: &str, idx: usize) -> Option<(char, usize)> {
    let b = *text.as_bytes().get(idx)?;
    if b < 0x80 {
        return Some((char::from(b), 1));
    }
    let ch = text.get(idx..)?.chars().next()?;
    Some((ch, ch.len_utf8()))
}

#[inline]
fn prev_char_at(text: &str, idx: usize) -> Option<char> {
    text.get(..idx)?.chars().next_back()
}

#[inline]
fn find_in(text: &str, pat: &str, from: usize) -> Option<usize> {
    text.get(from..)?.find(pat).map(|rel| from + rel)
}

#[inline]
fn find_char_in(text: &str, ch: char, from: usize) -> Option<usize> {
    text.get(from..)?.find(ch).map(|rel| from + rel)
}

fn collapse_ws(text: &str) -> String {
    WS_RUN_RE.as_ref().map_or_else(
        || text.to_owned(),
        |re| re.replace_all(text, " ").into_owned(),
    )
}

fn has_alnum_or_cjk(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_ascii_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(&c))
}

fn is_html_void_element(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_html_raw_skip_tag(tag: &str) -> bool {
    matches!(tag, "textarea" | "title" | "xmp" | "noembed" | "noframes")
}

fn close_raw_skip_regex(lower_tag: &str) -> Option<&'static Regex> {
    match lower_tag {
        "textarea" => CLOSE_TEXTAREA_RE.as_ref(),
        "title" => CLOSE_TITLE_RE.as_ref(),
        "xmp" => CLOSE_XMP_RE.as_ref(),
        "noembed" => CLOSE_NOEMBED_RE.as_ref(),
        "noframes" => CLOSE_NOFRAMES_RE.as_ref(),
        _ => None,
    }
}

fn is_html_semantic_tag(tag: &str) -> bool {
    matches!(
        tag,
        "head"
            | "body"
            | "header"
            | "nav"
            | "main"
            | "aside"
            | "section"
            | "article"
            | "footer"
            | "form"
            | "dialog"
            | "template"
    )
}

fn is_html_container_tag(tag: &str) -> bool {
    matches!(tag, "div" | "ul" | "ol" | "table" | "fieldset" | "details")
}

fn is_tag_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-')
}

fn is_astro_fence(line: &str) -> bool {
    line.strip_prefix("---")
        .is_some_and(|rest| rest.chars().all(is_js_whitespace))
}

fn extract_css_symbols_inner(lines: &[String], compact_only: bool) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut state = ScanState::default();
    let mut brace_depth = 0usize;

    for (i, line_str) in lines.iter().enumerate() {
        let line = line_str.as_str();
        let trimmed = js_trim(line);
        let was_in_comment = state.in_block_comment;

        if !was_in_comment && brace_depth == 0 && !trimmed.is_empty() {
            if let Some(cm) = SECTION_COMMENT_RE
                .as_ref()
                .and_then(|re| re.captures(trimmed))
                && let Some(inner) = cm.get(1).map(|m| m.as_str())
                && has_alnum_or_cjk(inner)
            {
                let name = slice_safe_chars(js_trim(inner), 64).to_owned();
                symbols.push(SymbolEntry {
                    kind: "section".to_owned(),
                    name,
                    start_line: i + 1,
                    end_line: i + 1,
                    depth: 0,
                    detail: None,
                });
            } else if let Some(am) = AT_RULE_RE.as_ref().and_then(|re| re.captures(trimmed))
                && let Some(rule_name) = am.get(1).map(|m| m.as_str())
            {
                let end_line = if trimmed.contains('{') {
                    find_brace_block_end(lines, i, BraceLang::Css)
                } else {
                    i + 1
                };
                let rest_raw = am.get(2).map_or("", |m| m.as_str());
                let rest_collapsed = collapse_ws(js_trim(rest_raw));
                let rest = slice_safe_chars(&rest_collapsed, 56);
                let lower_rule = rule_name.to_ascii_lowercase();
                let kind = format!("@{lower_rule}");
                let name = if rest.is_empty() {
                    kind.clone()
                } else {
                    rest.to_owned()
                };
                symbols.push(SymbolEntry {
                    kind,
                    name,
                    start_line: i + 1,
                    end_line,
                    depth: 0,
                    detail: None,
                });
            } else if let Some(tm) = TOKEN_BLOCK_RE.as_ref().and_then(|re| re.captures(trimmed))
                && let Some(tok) = tm.get(1).or_else(|| tm.get(2)).map(|m| m.as_str())
            {
                let end_line = find_brace_block_end(lines, i, BraceLang::Css);
                let before_brace = trimmed
                    .find('{')
                    .and_then(|pos| trimmed.get(..pos))
                    .unwrap_or("");
                let header_collapsed = collapse_ws(js_trim(before_brace));
                let header = slice_safe_chars(&header_collapsed, 60);
                symbols.push(SymbolEntry {
                    kind: "tokens".to_owned(),
                    name: if header.is_empty() {
                        tok.to_owned()
                    } else {
                        header.to_owned()
                    },
                    start_line: i + 1,
                    end_line,
                    depth: 0,
                    detail: None,
                });
            }
        }

        let scan = scan_braces_on_line(line, &mut state, BraceLang::Css, false, false);
        brace_depth = (brace_depth + scan.open).saturating_sub(scan.close);
    }

    // If few structural blocks were found in a standalone CSS/SCSS file, sample top-level rule groups
    if !compact_only && symbols.len() < 10 {
        let mut fallback_state = ScanState::default();
        let mut depth = 0usize;
        let mut last_added_line: Option<usize> = None;
        let seen: HashSet<usize> = symbols.iter().map(|s| s.start_line).collect();

        for (i, line_str) in lines.iter().enumerate() {
            if symbols.len() >= 40 {
                break;
            }
            let line = line_str.as_str();
            let trimmed = js_trim(line);
            let was_in_comment = fallback_state.in_block_comment;
            let starts_selector = trimmed.as_bytes().first().copied().is_some_and(|b| {
                b.is_ascii_alphabetic() || matches!(b, b'.' | b'#' | b'[' | b'*' | b':')
            });

            if !was_in_comment
                && depth == 0
                && !seen.contains(&(i + 1))
                && last_added_line.is_none_or(|prev| i >= prev + 10)
                && starts_selector
                && !trimmed.starts_with('@')
                && let Some(brace_pos) = trimmed.find('{')
            {
                let before_brace = trimmed.get(..brace_pos).unwrap_or("");
                let sel_collapsed = collapse_ws(js_trim(before_brace));
                let sel = slice_safe_chars(&sel_collapsed, 60);
                if !sel.is_empty() {
                    let end_line = find_brace_block_end(lines, i, BraceLang::Css);
                    symbols.push(SymbolEntry {
                        kind: "rule".to_owned(),
                        name: sel.to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    last_added_line = Some(i);
                }
            }

            let scan = scan_braces_on_line(line, &mut fallback_state, BraceLang::Css, false, false);
            depth = (depth + scan.open).saturating_sub(scan.close);
        }

        symbols.sort_by_key(|s| s.start_line);
    }

    symbols
}

/// Extract structural symbols from CSS/SCSS/Less source lines.
#[must_use]
pub fn extract_css_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    extract_css_symbols_inner(lines, false)
}

fn leading_whitespace_cols(line: &str) -> usize {
    let mut cols = 0usize;
    for b in line.bytes() {
        if b == b' ' {
            cols += 1;
        } else if b == b'\t' {
            cols += 4;
        } else {
            break;
        }
    }
    cols
}

fn strip_leading_cols(line: &str, cols_to_strip: usize) -> String {
    if cols_to_strip == 0 {
        return line.to_owned();
    }
    let bytes = line.as_bytes();
    let mut cols = 0usize;
    let mut idx = 0usize;
    while cols < cols_to_strip {
        match bytes.get(idx).copied() {
            Some(b' ') => {
                cols += 1;
                idx += 1;
            }
            Some(b'\t') => {
                cols += 4;
                idx += 1;
            }
            _ => break,
        }
    }
    let rest = line.get(idx..).unwrap_or("");
    if cols > cols_to_strip {
        let mut out = " ".repeat(cols - cols_to_strip);
        out.push_str(rest);
        out
    } else {
        rest.to_owned()
    }
}

fn dedent_block_lines(lines: &[String], skip_first_line_for_indent: bool) -> Vec<String> {
    let start_idx = usize::from(skip_first_line_for_indent);
    let mut first_non_empty_indent: Option<usize> = None;
    let mut min_pos_cols: Option<usize> = None;

    for line in lines.iter().skip(start_idx) {
        if js_trim(line).is_empty() {
            continue;
        }
        let cols = leading_whitespace_cols(line);
        if first_non_empty_indent.is_none() {
            first_non_empty_indent = Some(cols);
        }
        if cols > 0 {
            min_pos_cols = Some(min_pos_cols.map_or(cols, |prev| prev.min(cols)));
        }
    }

    let (Some(first_indent), Some(min_cols)) = (first_non_empty_indent, min_pos_cols) else {
        return lines.to_vec();
    };
    if first_indent == 0 || min_cols == 0 {
        return lines.to_vec();
    }

    lines
        .iter()
        .enumerate()
        .map(|(idx, line)| {
            if idx < start_idx || js_trim(line).is_empty() {
                line.clone()
            } else {
                strip_leading_cols(line, min_cols)
            }
        })
        .collect()
}

fn find_matching_brace(text: &str, start: usize, max_lookahead: usize) -> Option<usize> {
    let limit = floor_boundary(text, start.saturating_add(max_lookahead));
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut i = start;

    while i < limit {
        let Some((ch, step)) = next_char_at(text, i) else {
            break;
        };
        if escape {
            escape = false;
        } else if let Some(q) = quote {
            if ch == '\\' {
                escape = true;
            } else if ch == q {
                quote = None;
            }
        } else if matches!(ch, '"' | '\'' | '`') {
            quote = Some(ch);
        } else if ch == '{' {
            depth += 1;
        } else if ch == '}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
        }
        i += step;
    }

    None
}

fn find_closing_mustache(text: &str, start: usize, max_lookahead: usize) -> Option<usize> {
    let limit = floor_boundary(text, start.saturating_add(max_lookahead));
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut i = start.saturating_add(2);

    while i.saturating_add(1) < limit {
        let Some((ch, step)) = next_char_at(text, i) else {
            break;
        };
        if escape {
            escape = false;
        } else if let Some(q) = quote {
            if ch == '\\' {
                escape = true;
            } else if ch == q {
                quote = None;
            }
        } else if matches!(ch, '"' | '\'' | '`') {
            quote = Some(ch);
        } else if ch == '}' && text.as_bytes().get(i + 1) == Some(&b'}') {
            return Some(i);
        }
        i += step;
    }

    None
}

struct ParsedAttrs<'a> {
    attrs: HashMap<String, &'a str>,
    vue_slot: Option<&'a str>,
}

fn parse_html_attrs(attr_text: &str) -> ParsedAttrs<'_> {
    let mut attrs: HashMap<String, &str> = HashMap::new();
    let mut vue_slot: Option<&str> = None;
    let len = attr_text.len();
    let mut i = 0usize;

    while i < len {
        while let Some((ch, step)) = next_char_at(attr_text, i) {
            if is_js_whitespace(ch) || ch == '/' {
                i += step;
            } else {
                break;
            }
        }
        if i >= len {
            break;
        }

        let name_start = i;
        while let Some((ch, step)) = next_char_at(attr_text, i) {
            if is_js_whitespace(ch) || matches!(ch, '=' | '/' | '>' | '"' | '\'' | '`') {
                break;
            }
            i += step;
        }
        let raw_name = attr_text.get(name_start..i).unwrap_or("");
        if raw_name.is_empty() {
            if let Some((_, step)) = next_char_at(attr_text, i) {
                i += step;
            } else {
                break;
            }
            continue;
        }

        let lower_name = raw_name.to_ascii_lowercase();
        if vue_slot.is_none() {
            if let Some(slot) = raw_name.strip_prefix('#')
                && !slot.is_empty()
            {
                vue_slot = Some(slot);
            } else if lower_name.starts_with("v-slot:")
                && raw_name.len() > 7
                && let Some(slot) = raw_name.get(7..)
            {
                vue_slot = Some(slot);
            }
        }

        while let Some((ch, step)) = next_char_at(attr_text, i) {
            if is_js_whitespace(ch) {
                i += step;
            } else {
                break;
            }
        }

        let mut value = "";
        if attr_text.as_bytes().get(i) == Some(&b'=') {
            i += 1;
            while let Some((ch, step)) = next_char_at(attr_text, i) {
                if is_js_whitespace(ch) {
                    i += step;
                } else {
                    break;
                }
            }
            if let Some((ch, step)) = next_char_at(attr_text, i) {
                if ch == '"' || ch == '\'' {
                    let quote = ch;
                    i += step;
                    let val_start = i;
                    while let Some((cur, c_step)) = next_char_at(attr_text, i) {
                        if cur == quote {
                            break;
                        }
                        i += c_step;
                    }
                    value = attr_text.get(val_start..i).unwrap_or("");
                    if let Some((_, q_step)) = next_char_at(attr_text, i) {
                        i += q_step;
                    }
                } else if ch == '{' {
                    if let Some(end_brace) = find_matching_brace(attr_text, i, 2000) {
                        value = attr_text.get(i..=end_brace).unwrap_or("");
                        i = end_brace + 1;
                    } else {
                        let val_start = i;
                        while let Some((cur, c_step)) = next_char_at(attr_text, i) {
                            if is_js_whitespace(cur) || matches!(cur, '/' | '>') {
                                break;
                            }
                            i += c_step;
                        }
                        value = attr_text.get(val_start..i).unwrap_or("");
                    }
                } else {
                    let val_start = i;
                    while let Some((cur, c_step)) = next_char_at(attr_text, i) {
                        if is_js_whitespace(cur) || matches!(cur, '/' | '>') {
                            break;
                        }
                        i += c_step;
                    }
                    value = attr_text.get(val_start..i).unwrap_or("");
                }
            }
        }

        attrs.entry(lower_name).or_insert(value);
    }

    ParsedAttrs { attrs, vue_slot }
}

fn normalize_inline_attr(value: Option<&str>, max_chars: usize) -> String {
    let Some(val) = value else {
        return String::new();
    };
    if val.is_empty() {
        return String::new();
    }
    let collapsed = collapse_ws(val);
    let compact = js_trim(&collapsed);
    if compact.is_empty() {
        String::new()
    } else {
        slice_safe_chars(compact, max_chars).to_owned()
    }
}

fn format_html_tag_label(
    display_tag: &str,
    lower_tag: &str,
    raw_attrs: &str,
    parsed: &ParsedAttrs<'_>,
) -> String {
    if lower_tag == "script" || lower_tag == "style" {
        let compact = normalize_inline_attr(Some(raw_attrs), 40);
        return if compact.is_empty() {
            format!("<{lower_tag}>")
        } else {
            format!("<{lower_tag} {compact}>")
        };
    }

    let id_val = normalize_inline_attr(parsed.attrs.get("id").copied(), 36);
    if !id_val.is_empty() {
        return format!("<{display_tag} #{id_val}>");
    }
    let test_id_val = normalize_inline_attr(parsed.attrs.get("data-testid").copied(), 36);
    if !test_id_val.is_empty() {
        return format!("<{display_tag} data-testid=\"{test_id_val}\">");
    }
    let role_val = normalize_inline_attr(parsed.attrs.get("role").copied(), 36);
    if !role_val.is_empty() {
        return format!("<{display_tag} role=\"{role_val}\">");
    }
    let slot_val = normalize_inline_attr(parsed.vue_slot, 36);
    if lower_tag == "template" && !slot_val.is_empty() {
        return format!("<template #{slot_val}>");
    }
    format!("<{display_tag}>")
}

fn is_js_script_type(type_attr: Option<&str>) -> bool {
    let Some(raw) = type_attr else {
        return true;
    };
    let lower = js_trim(raw).to_ascii_lowercase();
    let mime = lower.split(';').next().map_or("", js_trim);
    matches!(
        mime,
        "" | "module"
            | "text/javascript"
            | "application/javascript"
            | "text/ecmascript"
            | "application/ecmascript"
            | "text/typescript"
            | "ts"
            | "tsx"
            | "jsx"
    )
}

fn is_comment_decor_char(ch: char) -> bool {
    matches!(
        ch,
        '=' | '-' | '*' | '#' | '~' | ':' | ' ' | '\t' | '\r' | '\n'
    )
}

fn extract_comment_landmark(inner: &str) -> Option<&str> {
    let cleaned = inner.trim_matches(is_comment_decor_char);
    let u16_len = utf16_len(cleaned);
    if !(2..=60).contains(&u16_len) {
        return None;
    }
    if cleaned.contains('<') || cleaned.contains('>') {
        return None;
    }
    if IGNORED_COMMENT_PREFIX_RE
        .as_ref()
        .is_some_and(|re| re.is_match(cleaned))
    {
        return None;
    }
    if !has_alnum_or_cjk(cleaned) {
        return None;
    }
    Some(cleaned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemplateMode {
    Html,
    Vue,
    Svelte,
    Astro,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawBlockTag {
    Script,
    Style,
}

impl RawBlockTag {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Script => "script",
            Self::Style => "style",
        }
    }

    fn close_regex(self) -> Option<&'static Regex> {
        match self {
            Self::Script => CLOSE_SCRIPT_RE.as_ref(),
            Self::Style => CLOSE_STYLE_RE.as_ref(),
        }
    }
}

fn find_raw_block_close_tag(
    text: &str,
    content_start: usize,
    tag: RawBlockTag,
    allow_line_comments: bool,
) -> Option<(usize, usize)> {
    let quick_re = tag.close_regex()?;
    quick_re.find_at(text, content_start)?;

    let tag_str = tag.as_str();
    let tag_bytes = tag_str.as_bytes();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut pos = content_start;
    let mut line_start = text
        .get(..content_start)
        .and_then(|s| s.rfind('\n'))
        .map_or(0, |nl| nl + 1);
    let mut line_end: Option<usize> = None;
    let mut regex_cache: Option<LineRegexCache> = None;

    let mut in_block_comment = false;
    let mut quote: Option<char> = None;
    let mut in_template = false;
    let mut template_brace_stack: Vec<usize> = Vec::new();

    while let Some((ch, step)) = next_char_at(text, pos) {
        let next = next_char_at(text, pos + step).map(|(c, _)| c);

        if ch == '\n' {
            line_start = pos + 1;
            line_end = None;
            regex_cache = None;
            quote = None;
            pos += 1;
            continue;
        }

        if in_block_comment {
            if ch == '*' && next == Some('/') {
                in_block_comment = false;
                pos += 2;
            } else {
                pos += step;
            }
            continue;
        }

        if let Some(q) = quote {
            if ch == '\\' {
                pos += 1;
                if let Some((_, esc_step)) = next_char_at(text, pos) {
                    pos += esc_step;
                }
                continue;
            }
            if ch == q {
                quote = None;
            }
            pos += step;
            continue;
        }

        if in_template {
            if ch == '\\' {
                pos += 1;
                if let Some((_, esc_step)) = next_char_at(text, pos) {
                    pos += esc_step;
                }
                continue;
            }
            if ch == '`' {
                in_template = false;
                pos += 1;
                continue;
            }
            if ch == '$' && next == Some('{') {
                in_template = false;
                template_brace_stack.push(0);
                pos += 2;
                continue;
            }
            pos += step;
            continue;
        }

        if ch == '<' && next == Some('/') && template_brace_stack.is_empty() {
            let tag_end = pos + 2 + tag_bytes.len();
            if tag_end < len
                && bytes
                    .get(pos + 2..tag_end)
                    .is_some_and(|slice| slice.eq_ignore_ascii_case(tag_bytes))
            {
                let mut k = tag_end;
                while let Some((ws, ws_step)) = next_char_at(text, k) {
                    if is_js_whitespace(ws) {
                        k += ws_step;
                    } else {
                        break;
                    }
                }
                if bytes.get(k) == Some(&b'>') {
                    return Some((pos, k + 1));
                }
            }
        }

        if ch == '/' && next == Some('*') {
            in_block_comment = true;
            pos += 2;
            continue;
        }

        if allow_line_comments
            && ch == '/'
            && next == Some('/')
            && (tag == RawBlockTag::Script
                || pos == content_start
                || pos == line_start
                || prev_char_at(text, pos)
                    .is_some_and(|c| is_js_whitespace(c) || matches!(c, ';' | '{' | '}')))
        {
            let nl = find_char_in(text, '\n', pos + 2)?;
            line_start = nl + 1;
            line_end = None;
            regex_cache = None;
            pos = nl + 1;
            continue;
        }

        if tag == RawBlockTag::Script
            && ch == '/'
            && next != Some('/')
            && next != Some('*')
            && (pos == 0 || bytes.get(pos - 1) != Some(&b'<'))
            && !is_jsx_self_closing_slash(text, pos, line_start)
            && is_regex_start_context(text, pos, line_start)
        {
            let cur_line_end =
                *line_end.get_or_insert_with(|| find_char_in(text, '\n', pos).unwrap_or(len));
            let cache = regex_cache.get_or_insert_with(|| create_line_regex_cache(cur_line_end));
            if let Some(close_slash) =
                find_closing_regex_slash_on_line(text, pos, cur_line_end, Some(cache))
            {
                pos = close_slash + 1;
                continue;
            }
        }

        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            pos += 1;
            continue;
        }

        if tag == RawBlockTag::Script && ch == '`' {
            in_template = true;
            pos += 1;
            continue;
        }

        if let Some(top) = template_brace_stack.last_mut() {
            if ch == '{' {
                *top += 1;
            } else if ch == '}' {
                if *top == 0 {
                    template_brace_stack.pop();
                    in_template = true;
                } else {
                    *top -= 1;
                }
            }
        }

        pos += step;
    }

    None
}

struct OpenFrame {
    lower_tag: String,
    start_line: usize,
    emitted: bool,
    symbol_idx: Option<usize>,
}

fn push_frame(stack: &mut Vec<OpenFrame>, counts: &mut HashMap<String, usize>, frame: OpenFrame) {
    *counts.entry(frame.lower_tag.clone()).or_insert(0) += 1;
    stack.push(frame);
}

fn pop_frame(stack: &mut Vec<OpenFrame>, counts: &mut HashMap<String, usize>) -> Option<OpenFrame> {
    let frame = stack.pop()?;
    if let Some(count) = counts.get_mut(&frame.lower_tag) {
        if *count <= 1 {
            counts.remove(&frame.lower_tag);
        } else {
            *count -= 1;
        }
    }
    Some(frame)
}

#[inline]
fn offset_to_line_idx(line_starts: &[usize], pos: usize) -> usize {
    line_starts
        .partition_point(|&start| start <= pos)
        .saturating_sub(1)
}

fn strip_bom_first_line(raw_lines: &[String]) -> Vec<String> {
    if let Some(first) = raw_lines.first()
        && let Some(stripped) = first.strip_prefix('\u{feff}')
    {
        let mut out = Vec::with_capacity(raw_lines.len());
        out.push(stripped.to_owned());
        out.extend(raw_lines.iter().skip(1).cloned());
        return out;
    }
    raw_lines.to_vec()
}

fn extract_template_symbols(raw_lines: &[String], mode: TemplateMode) -> Vec<SymbolEntry> {
    if raw_lines.is_empty() {
        return Vec::new();
    }

    let lines = strip_bom_first_line(raw_lines);
    let text = lines.join("\n");
    let mut line_starts: Vec<usize> = Vec::with_capacity(lines.len());
    let mut acc = 0usize;
    for line in &lines {
        line_starts.push(acc);
        acc += line.len() + 1;
    }

    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut stack: Vec<OpenFrame> = Vec::new();
    let mut stack_tag_counts: HashMap<String, usize> = HashMap::new();

    let mut emitted_count = 0usize;
    let mut no_close_single = false;
    let mut no_close_double = false;
    let mut no_close_script = false;
    let mut no_close_style = false;
    let mut no_close_body_brace = false;
    let mut no_close_mustache = false;
    let mut no_close_raw_skip: HashSet<String> = HashSet::new();
    let mut next_right_brace = text.find('}');
    let mut next_close_mustache = if mode == TemplateMode::Vue {
        text.find("}}")
    } else {
        None
    };

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        let Some(lt) = find_char_in(&text, '<', i) else {
            break;
        };

        // Skip template expressions in Svelte (`{...}`) and Vue (`{{...}}`) body text
        if mode == TemplateMode::Svelte && !no_close_body_brace {
            if let Some(brace_pos) = find_char_in(&text, '{', i)
                && brace_pos < lt
            {
                if next_right_brace.is_some_and(|nrb| nrb < brace_pos) {
                    next_right_brace = find_char_in(&text, '}', brace_pos);
                }
                match next_right_brace {
                    None => {
                        no_close_body_brace = true;
                    }
                    Some(nrb) if nrb < brace_pos.saturating_add(2000) => {
                        i = find_matching_brace(&text, brace_pos, 2000)
                            .map_or(brace_pos + 1, |end_b| end_b + 1);
                        continue;
                    }
                    Some(nrb) if nrb < lt => {
                        i = nrb + 1;
                        continue;
                    }
                    Some(_) => {}
                }
            }
        } else if mode == TemplateMode::Vue
            && !no_close_mustache
            && let Some(mustache_pos) = find_in(&text, "{{", i)
            && mustache_pos < lt
        {
            if next_close_mustache.is_some_and(|ncm| ncm < mustache_pos + 2) {
                next_close_mustache = find_in(&text, "}}", mustache_pos + 2);
            }
            match next_close_mustache {
                None => {
                    no_close_mustache = true;
                }
                Some(ncm) if ncm < mustache_pos.saturating_add(2000) => {
                    i = find_closing_mustache(&text, mustache_pos, 2000)
                        .map_or(mustache_pos + 2, |end_m| end_m + 2);
                    continue;
                }
                Some(ncm) if ncm < lt => {
                    i = ncm + 2;
                    continue;
                }
                Some(_) => {}
            }
        }

        i = lt;
        let tail = text.get(i..).unwrap_or("");

        // 1. HTML comments: <!-- ... -->
        if tail.starts_with("<!--") {
            if tail.starts_with("<!-->") {
                i += 5;
                continue;
            }
            if tail.starts_with("<!--->") {
                i += 6;
                continue;
            }
            let start_line_idx = offset_to_line_idx(&line_starts, i);
            let std_close = find_in(&text, "-->", i + 4);
            let bang_close = find_in(&text, "--!>", i + 4);
            let close_choice = match (std_close, bang_close) {
                (Some(sc), Some(bc)) if sc <= bc => Some((sc, 3usize)),
                (_, Some(bc)) => Some((bc, 4usize)),
                (Some(sc), None) => Some((sc, 3usize)),
                (None, None) => None,
            };
            let Some((close_pos, close_len)) = close_choice else {
                break;
            };
            let end_line_idx = offset_to_line_idx(&line_starts, close_pos + close_len - 1);
            if start_line_idx == end_line_idx
                && close_len == 3
                && let Some(line_str) = lines.get(start_line_idx)
            {
                let line_trim = js_trim(line_str);
                if line_trim.starts_with("<!--")
                    && line_trim.ends_with("-->")
                    && find_in(line_trim, "-->", 4) == Some(line_trim.len().saturating_sub(3))
                    && let Some(inner) = text.get(i + 4..close_pos)
                    && let Some(landmark) = extract_comment_landmark(inner)
                {
                    let ln = start_line_idx + 1;
                    symbols.push(SymbolEntry {
                        kind: "section".to_owned(),
                        name: landmark.to_owned(),
                        start_line: ln,
                        end_line: ln,
                        depth: MAX_HTML_DEPTH.min(emitted_count),
                        detail: None,
                    });
                }
            }
            i = close_pos + close_len;
            continue;
        }

        // 2. CDATA: <![CDATA[ ... ]]>
        if tail.starts_with("<![CDATA[") {
            i = find_in(&text, "]]>", i + 9).map_or(len, |close_pos| close_pos + 3);
            continue;
        }

        // 3. Processing instruction <?...?> or Doctype/declaration <!...>
        let next_byte = bytes.get(i + 1).copied();
        if next_byte == Some(b'?') {
            i = find_in(&text, "?>", i + 2).map_or_else(
                || find_char_in(&text, '>', i + 2).map_or(len, |gt| gt + 1),
                |pi| pi + 2,
            );
            continue;
        }
        if next_byte == Some(b'!') {
            let mut quote: Option<u8> = None;
            let mut j = i + 2;
            while let Some(&b) = bytes.get(j) {
                if let Some(q) = quote {
                    if b == q || b == b'\n' {
                        quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    j += 1;
                    break;
                }
                j += 1;
            }
            i = j;
            continue;
        }

        // 4. Closing tag: </tagName>
        if next_byte == Some(b'/') {
            let name_start = i + 2;
            if !bytes.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
                i += 2;
                continue;
            }
            let mut j = name_start + 1;
            while bytes.get(j).copied().is_some_and(is_tag_name_byte) {
                j += 1;
            }
            let close_lower_tag = text.get(name_start..j).unwrap_or("").to_ascii_lowercase();
            while bytes.get(j).is_some_and(|&b| b != b'>') {
                j += 1;
            }
            if bytes.get(j) == Some(&b'>') {
                j += 1;
            }

            let close_line = offset_to_line_idx(&line_starts, i.max(j.saturating_sub(1))) + 1;

            if stack_tag_counts.get(&close_lower_tag).copied().unwrap_or(0) > 0
                && let Some(match_idx) = stack.iter().rposition(|f| f.lower_tag == close_lower_tag)
            {
                while stack.len() > match_idx + 1 {
                    if let Some(unclosed) = pop_frame(&mut stack, &mut stack_tag_counts)
                        && unclosed.emitted
                    {
                        emitted_count = emitted_count.saturating_sub(1);
                        if let Some(sym_idx) = unclosed.symbol_idx
                            && let Some(sym) = symbols.get_mut(sym_idx)
                        {
                            let candidate = if close_line > unclosed.start_line {
                                close_line - 1
                            } else {
                                unclosed.start_line
                            };
                            sym.end_line = sym.end_line.max(candidate);
                        }
                    }
                }
                if let Some(matched) = pop_frame(&mut stack, &mut stack_tag_counts)
                    && matched.emitted
                {
                    emitted_count = emitted_count.saturating_sub(1);
                    if let Some(sym_idx) = matched.symbol_idx
                        && let Some(sym) = symbols.get_mut(sym_idx)
                    {
                        sym.end_line = sym.end_line.max(close_line);
                    }
                }
            }

            i = j;
            continue;
        }

        // 5. Opening tag: <tagName ...> or <tagName ... />
        if !next_byte.is_some_and(|b| b.is_ascii_alphabetic()) {
            i += 1;
            continue;
        }

        let tag_start = i;
        let mut name_end = i + 1;
        while bytes.get(name_end).copied().is_some_and(is_tag_name_byte) {
            name_end += 1;
        }
        if let Some((after_ch, _)) = next_char_at(&text, name_end)
            && !(is_js_whitespace(after_ch) || matches!(after_ch, '/' | '>'))
        {
            i = name_end;
            continue;
        }

        let raw_tag = text.get(i + 1..name_end).unwrap_or("");
        let lower_tag = raw_tag.to_ascii_lowercase();

        // Scan tag header to unquoted closing `>` with bounded linear brace tracking
        let header_limit = floor_boundary(&text, name_end.saturating_add(MAX_TAG_HEADER_SCAN));
        let mut j = name_end;
        let mut quote: Option<char> = None;
        let mut brace_depth = 0usize;
        let mut brace_quote: Option<char> = None;
        let mut brace_escape = false;
        let mut last_unquoted_non_ws: Option<char> = None;
        let mut found_gt = false;

        while j < header_limit {
            let Some((c, step)) = next_char_at(&text, j) else {
                break;
            };
            if brace_depth > 0 {
                if brace_escape {
                    brace_escape = false;
                } else if let Some(bq) = brace_quote {
                    if c == '\\' {
                        brace_escape = true;
                    } else if c == bq {
                        brace_quote = None;
                    }
                } else if matches!(c, '"' | '\'' | '`') {
                    brace_quote = Some(c);
                } else if c == '{' {
                    brace_depth += 1;
                } else if c == '}' {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        last_unquoted_non_ws = Some('}');
                    }
                }
                j += step;
                continue;
            }
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                }
                j += step;
                continue;
            }
            if (c == '"' || c == '\'') && last_unquoted_non_ws == Some('=') {
                if (c == '"' && !no_close_double) || (c == '\'' && !no_close_single) {
                    quote = Some(c);
                }
                last_unquoted_non_ws = Some(c);
                j += 1;
                continue;
            }
            if c == '{' {
                if next_right_brace.is_some_and(|nrb| nrb < j) {
                    next_right_brace = find_char_in(&text, '}', j);
                }
                if next_right_brace.is_none_or(|nrb| nrb >= header_limit) {
                    found_gt = false;
                    break;
                }
                brace_depth = 1;
                brace_quote = None;
                brace_escape = false;
                j += 1;
                continue;
            }
            if c == '<' {
                found_gt = false;
                break;
            }
            if (c == '&' && bytes.get(j + 1) == Some(&b'&'))
                || (c == '|' && bytes.get(j + 1) == Some(&b'|'))
                || (c == '=' && bytes.get(j + 1) == Some(&b'>'))
            {
                found_gt = false;
                break;
            }
            if c == '>' {
                found_gt = true;
                break;
            }
            if !is_js_whitespace(c) {
                last_unquoted_non_ws = Some(c);
            }
            j += step;
        }

        if !found_gt {
            if j == len {
                if quote == Some('"') {
                    no_close_double = true;
                } else if quote == Some('\'') {
                    no_close_single = true;
                }
            }
            i = tag_start + 1;
            continue;
        }

        let gt_pos = j;
        let self_closing = last_unquoted_non_ws == Some('/');
        let attr_end = if self_closing {
            text.get(..gt_pos)
                .and_then(|s| s.rfind('/'))
                .unwrap_or(gt_pos)
        } else {
            gt_pos
        };
        let raw_attr_slice = text.get(name_end..attr_end).unwrap_or("");
        let start_line_idx = offset_to_line_idx(&line_starts, tag_start);
        let open_end_line_idx = offset_to_line_idx(&line_starts, gt_pos);
        let start_line = start_line_idx + 1;
        let open_end_line = open_end_line_idx + 1;

        // Raw-text / RCDATA elements skipped without parsing as markup
        if is_html_raw_skip_tag(&lower_tag) {
            if self_closing || no_close_raw_skip.contains(&lower_tag) {
                i = gt_pos + 1;
                continue;
            }
            if let Some(close_match) =
                close_raw_skip_regex(&lower_tag).and_then(|re| re.find_at(&text, gt_pos + 1))
            {
                i = close_match.end();
            } else {
                no_close_raw_skip.insert(lower_tag);
                i = gt_pos + 1;
            }
            continue;
        }

        // Raw-text blocks with recursive symbol extraction: <script> and <style>
        if let Some(raw_block_tag) = match lower_tag.as_str() {
            "script" => Some(RawBlockTag::Script),
            "style" => Some(RawBlockTag::Style),
            _ => None,
        } {
            let parsed = parse_html_attrs(raw_attr_slice);
            let tag_depth = MAX_HTML_DEPTH.min(emitted_count);
            let label = format_html_tag_label(&lower_tag, &lower_tag, raw_attr_slice, &parsed);

            if self_closing {
                symbols.push(SymbolEntry {
                    kind: lower_tag,
                    name: label,
                    start_line,
                    end_line: open_end_line,
                    depth: tag_depth,
                    detail: None,
                });
                i = gt_pos + 1;
                continue;
            }

            let no_close_latch = match raw_block_tag {
                RawBlockTag::Script => no_close_script,
                RawBlockTag::Style => no_close_style,
            };
            let mut close_info: Option<(usize, usize)> = None;
            if !no_close_latch {
                let allow_line_comments = match raw_block_tag {
                    RawBlockTag::Script => true,
                    RawBlockTag::Style => parsed.attrs.get("lang").copied().is_some_and(|lang| {
                        let norm = js_trim(lang).to_ascii_lowercase();
                        matches!(norm.as_str(), "scss" | "sass" | "less" | "stylus" | "styl")
                    }),
                };
                close_info =
                    find_raw_block_close_tag(&text, gt_pos + 1, raw_block_tag, allow_line_comments);
                if close_info.is_none() {
                    match raw_block_tag {
                        RawBlockTag::Script => no_close_script = true,
                        RawBlockTag::Style => no_close_style = true,
                    }
                }
            }

            let (close_start, end_line, next_pos) =
                if let Some((close_idx, close_end_pos)) = close_info {
                    (
                        close_idx,
                        start_line.max(offset_to_line_idx(&line_starts, close_end_pos - 1) + 1),
                        close_end_pos,
                    )
                } else if raw_block_tag == RawBlockTag::Script && parsed.attrs.contains_key("src") {
                    (gt_pos + 1, open_end_line, gt_pos + 1)
                } else {
                    (len, start_line.max(lines.len()), len)
                };

            symbols.push(SymbolEntry {
                kind: lower_tag,
                name: label,
                start_line,
                end_line,
                depth: tag_depth,
                detail: None,
            });

            let should_recurse = close_start > gt_pos + 1
                && (raw_block_tag == RawBlockTag::Style
                    || (!parsed.attrs.contains_key("src")
                        && is_js_script_type(parsed.attrs.get("type").copied())));

            if should_recurse {
                let close_line_idx = offset_to_line_idx(
                    &line_starts,
                    if close_start < len {
                        close_start
                    } else {
                        len.saturating_sub(1)
                    },
                );
                let mut inner_lines: Vec<String> = Vec::new();
                let inner_base_line_idx: usize;
                let mut has_first_rest = false;

                if open_end_line_idx == close_line_idx {
                    inner_base_line_idx = open_end_line_idx;
                    let single_inner = text.get(gt_pos + 1..close_start).unwrap_or("");
                    if !js_trim(single_inner).is_empty() {
                        inner_lines.push(single_inner.to_owned());
                    }
                } else {
                    let open_line_end = line_starts
                        .get(open_end_line_idx + 1)
                        .map_or(len, |&next_start| next_start.saturating_sub(1));
                    let first_rest = text.get(gt_pos + 1..open_line_end).unwrap_or("");
                    if js_trim(first_rest).is_empty() {
                        inner_base_line_idx = open_end_line_idx + 1;
                    } else {
                        inner_base_line_idx = open_end_line_idx;
                        inner_lines
                            .push(first_rest.trim_start_matches(is_js_whitespace).to_owned());
                        has_first_rest = true;
                    }
                    for line in lines
                        .iter()
                        .take(close_line_idx)
                        .skip(open_end_line_idx + 1)
                    {
                        inner_lines.push(line.clone());
                    }
                    if close_start < len {
                        let line_start_pos = line_starts.get(close_line_idx).copied().unwrap_or(0);
                        let last_prefix = text.get(line_start_pos..close_start).unwrap_or("");
                        if !js_trim(last_prefix).is_empty() {
                            inner_lines.push(last_prefix.to_owned());
                        }
                    } else if close_line_idx > open_end_line_idx
                        && let Some(last_line) = lines.get(close_line_idx)
                    {
                        inner_lines.push(last_line.clone());
                    }
                }

                if inner_lines.iter().any(|l| !js_trim(l).is_empty()) {
                    let dedented = dedent_block_lines(&inner_lines, has_first_rest);
                    let inner_syms = match raw_block_tag {
                        RawBlockTag::Script => extract_ts_js_symbols(&dedented),
                        RawBlockTag::Style => extract_css_symbols_inner(&dedented, true),
                    };
                    for sym in inner_syms {
                        let child_start = sym.start_line + inner_base_line_idx;
                        let child_end = child_start.max(sym.end_line + inner_base_line_idx);
                        symbols.push(SymbolEntry {
                            kind: sym.kind,
                            name: sym.name,
                            start_line: child_start,
                            end_line: child_end,
                            depth: MAX_HTML_DEPTH.min(tag_depth + 1 + sym.depth),
                            detail: None,
                        });
                    }
                }
            }

            i = next_pos;
            continue;
        }

        let is_void = is_html_void_element(&lower_tag);
        let is_component = COMPONENT_LANDMARK_RE
            .as_ref()
            .is_some_and(|re| re.is_match(raw_tag));
        let is_semantic = is_html_semantic_tag(&lower_tag);
        let is_container = is_html_container_tag(&lower_tag);

        let mut should_emit = false;
        let mut emitted_symbol_idx: Option<usize> = None;

        if is_component || is_semantic || is_container {
            let parsed = parse_html_attrs(raw_attr_slice);
            let has_identity_attr = parsed
                .attrs
                .get("id")
                .is_some_and(|v| !js_trim(v).is_empty())
                || parsed
                    .attrs
                    .get("data-testid")
                    .is_some_and(|v| !js_trim(v).is_empty())
                || parsed
                    .attrs
                    .get("role")
                    .is_some_and(|v| !js_trim(v).is_empty());
            let keep_template = lower_tag != "template"
                || emitted_count == 0
                || parsed.vue_slot.is_some()
                || has_identity_attr;

            if keep_template && (is_component || is_semantic || (is_container && has_identity_attr))
            {
                should_emit = true;
                let display_tag = if is_component {
                    raw_tag
                } else {
                    lower_tag.as_str()
                };
                let kind = if lower_tag == "template" {
                    "template"
                } else if is_component {
                    "component"
                } else {
                    "block"
                };
                symbols.push(SymbolEntry {
                    kind: kind.to_owned(),
                    name: format_html_tag_label(display_tag, &lower_tag, raw_attr_slice, &parsed),
                    start_line,
                    end_line: open_end_line,
                    depth: MAX_HTML_DEPTH.min(emitted_count),
                    detail: None,
                });
                emitted_symbol_idx = Some(symbols.len() - 1);
            }
        }

        if !self_closing && !is_void {
            push_frame(
                &mut stack,
                &mut stack_tag_counts,
                OpenFrame {
                    lower_tag,
                    start_line,
                    emitted: should_emit,
                    symbol_idx: emitted_symbol_idx,
                },
            );
            if should_emit {
                emitted_count += 1;
            }
        }

        i = gt_pos + 1;
    }

    // Unwind any unclosed tags cleanly at EOF
    let eof_line = lines.len();
    while let Some(frame) = pop_frame(&mut stack, &mut stack_tag_counts) {
        if frame.emitted
            && let Some(sym_idx) = frame.symbol_idx
            && let Some(sym) = symbols.get_mut(sym_idx)
        {
            sym.end_line = sym.end_line.max(eof_line);
        }
    }

    symbols
}

/// Extract structural symbols from HTML source lines.
#[must_use]
pub fn extract_html_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    extract_template_symbols(lines, TemplateMode::Html)
}

/// Extract structural symbols from a Vue or Svelte single-file component.
#[must_use]
pub fn extract_sfc_symbols(lines: &[String], kind: &str) -> Vec<SymbolEntry> {
    let mode = if kind == "svelte" {
        TemplateMode::Svelte
    } else {
        TemplateMode::Vue
    };
    let symbols = extract_template_symbols(lines, mode);
    if symbols.is_empty() {
        extract_ts_js_symbols(lines)
    } else {
        symbols
    }
}

/// Extract structural symbols from an Astro component (frontmatter + template).
#[must_use]
pub fn extract_astro_symbols(raw_lines: &[String]) -> Vec<SymbolEntry> {
    if raw_lines.is_empty() {
        return Vec::new();
    }
    let lines = strip_bom_first_line(raw_lines);

    let first_non_empty = lines.iter().position(|line| !js_trim(line).is_empty());
    if let Some(first_idx) = first_non_empty
        && lines.get(first_idx).is_some_and(|l| is_astro_fence(l))
    {
        let mut fm_state = ScanState::default();
        let mut close_fence: Option<usize> = None;
        for (k, line) in lines.iter().enumerate().skip(first_idx + 1) {
            let was_in_comment = fm_state.in_block_comment;
            let was_in_backtick = fm_state.in_backtick || !fm_state.template_expr_stack.is_empty();
            let _ = scan_braces_on_line(line, &mut fm_state, BraceLang::Js, false, false);
            if !was_in_comment && !was_in_backtick && is_astro_fence(line) {
                close_fence = Some(k);
                break;
            }
        }

        if let Some(close_idx) = close_fence
            && close_idx > first_idx
        {
            let mut symbols: Vec<SymbolEntry> = vec![SymbolEntry {
                kind: "frontmatter".to_owned(),
                name: "---".to_owned(),
                start_line: first_idx + 1,
                end_line: close_idx + 1,
                depth: 0,
                detail: None,
            }];

            let fm_inner = lines.get(first_idx + 1..close_idx).unwrap_or(&[]);
            if fm_inner.iter().any(|l| !js_trim(l).is_empty()) {
                let dedented = dedent_block_lines(fm_inner, false);
                let base_offset = first_idx + 1;
                for sym in extract_ts_js_symbols(&dedented) {
                    let child_start = sym.start_line + base_offset;
                    let child_end = child_start.max(sym.end_line + base_offset);
                    symbols.push(SymbolEntry {
                        kind: sym.kind,
                        name: sym.name,
                        start_line: child_start,
                        end_line: child_end,
                        depth: MAX_HTML_DEPTH.min(1 + sym.depth),
                        detail: None,
                    });
                }
            }

            let body_lines: Vec<String> = lines
                .iter()
                .enumerate()
                .map(|(idx, l)| {
                    if idx <= close_idx {
                        String::new()
                    } else {
                        l.clone()
                    }
                })
                .collect();
            symbols.extend(extract_template_symbols(&body_lines, TemplateMode::Astro));
            return symbols;
        }
    }

    extract_template_symbols(&lines, TemplateMode::Astro)
}

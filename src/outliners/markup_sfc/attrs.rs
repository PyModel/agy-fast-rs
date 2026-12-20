use std::collections::HashMap;

use regex::Regex;

use crate::outliners::brace_scanner::{
    LineRegexCache, create_line_regex_cache, find_closing_regex_slash_on_line,
    is_jsx_self_closing_slash, is_regex_start_context,
};
use crate::outliners::lex::next_char_at;
use crate::utils::utf16::{floor_boundary, is_js_whitespace, js_trim, slice_safe_chars, utf16_len};

use super::{
    CLOSE_SCRIPT_RE, CLOSE_STYLE_RE, IGNORED_COMMENT_PREFIX_RE, collapse_ws, find_char_in,
    has_alnum_or_cjk, prev_char_at,
};

pub(super) fn leading_whitespace_cols(line: &str) -> usize {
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

pub(super) fn strip_leading_cols(line: &str, cols_to_strip: usize) -> String {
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

pub(super) fn dedent_block_lines(
    lines: &[String],
    skip_first_line_for_indent: bool,
) -> Vec<String> {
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

pub(super) fn find_matching_brace(text: &str, start: usize, max_lookahead: usize) -> Option<usize> {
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

pub(super) fn find_closing_mustache(
    text: &str,
    start: usize,
    max_lookahead: usize,
) -> Option<usize> {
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

pub(super) struct ParsedAttrs<'a> {
    pub(super) attrs: HashMap<String, &'a str>,
    pub(super) vue_slot: Option<&'a str>,
}

pub(super) fn parse_html_attrs(attr_text: &str) -> ParsedAttrs<'_> {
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

pub(super) fn normalize_inline_attr(value: Option<&str>, max_chars: usize) -> String {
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

pub(super) fn format_html_tag_label(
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

pub(super) fn is_js_script_type(type_attr: Option<&str>) -> bool {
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

pub(super) fn extract_comment_landmark(inner: &str) -> Option<&str> {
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
pub(super) enum TemplateMode {
    Html,
    Vue,
    Svelte,
    Astro,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RawBlockTag {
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

pub(super) fn find_raw_block_close_tag(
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

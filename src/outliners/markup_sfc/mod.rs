//! HTML, Vue/Svelte SFC, Astro, and CSS symbol outliners
//! (port of `src/tools/outliners/markup-sfc.ts`).

mod attrs;
mod template;

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use crate::outliners::brace_scanner::{find_brace_block_end, scan_braces_on_line};
use crate::outliners::ts_js::extract_ts_js_symbols;
use crate::outliners::types::{BraceLang, ScanState, SymbolEntry};
use crate::utils::utf16::{is_js_whitespace, js_trim, slice_safe_chars};

use attrs::{TemplateMode, dedent_block_lines};
use template::{extract_template_symbols, strip_bom_first_line};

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

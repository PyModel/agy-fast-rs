//! Markdown, JSON, YAML, and TOML outliners (port of `src/tools/outliners/yaml.ts`).

mod json;
mod yaml_parse;

use std::sync::LazyLock;

use regex::Regex;

use crate::outliners::lex::re_captures;
use crate::outliners::types::SymbolEntry;
use crate::utils::utf16::{is_js_whitespace, js_trim};

pub(crate) use yaml_parse::extract_json_yaml_symbols;
use yaml_parse::{starts_yaml_block_scalar, trim_trailing_blank_yaml_line};

static MD_FENCE_CLOSE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(`{3,}|~{3,})\s*$").ok());
static MD_FENCE_OPEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(`{3,}|~{3,})(.*)$").ok());
static MD_HEADING_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(#{1,6})\s+(.+?)\s*$").ok());

struct MarkdownHeading {
    level: usize,
    text: String,
    line: usize,
}

/// Strip optional `CommonMark` closing `#` sequence from an `ATX` heading only when
/// preceded by whitespace (so `# Learn C#` preserves `C#`, while `# Title ##` -> `Title`).
fn strip_markdown_closing_hashes(raw: &str) -> &str {
    let trimmed = js_trim(raw);
    let without_hashes = trimmed.trim_end_matches('#');
    if without_hashes.len() < trimmed.len()
        && without_hashes
            .chars()
            .next_back()
            .is_some_and(is_js_whitespace)
    {
        js_trim(without_hashes)
    } else {
        trimmed
    }
}

#[must_use]
pub fn extract_markdown_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut headings: Vec<MarkdownHeading> = Vec::new();
    let mut active_fence_char: Option<u8> = None;
    let mut active_fence_len: usize = 0;

    // Skip YAML frontmatter (`---` on line 0 until closing `---` or `...`) so `#` comments
    // inside frontmatter are never emitted as Markdown H1 headings. Confirm the block is real
    // frontmatter: a Markdown fence before the closing delimiter means the opener was a
    // thematic break, not frontmatter, and delimiters inside fenced examples must not close it.
    let mut start_line_idx = 0usize;
    if lines.first().is_some_and(|l| js_trim(l) == "---") {
        let mut saw_markdown_fence = false;
        let mut yaml_block_scalar_indent: Option<usize> = None;
        for (idx, line) in lines.iter().enumerate().skip(1) {
            let raw_indent = line.chars().take_while(|c| *c == ' ' || *c == '\t').count();
            let t = js_trim(line);
            if let Some(base_indent) = yaml_block_scalar_indent {
                if t.is_empty() || raw_indent > base_indent {
                    continue;
                }
                yaml_block_scalar_indent = None;
            }
            if t == "---" || t == "..." {
                if !saw_markdown_fence {
                    start_line_idx = idx + 1;
                }
                break;
            }
            if starts_yaml_block_scalar(line) {
                yaml_block_scalar_indent = Some(raw_indent);
                continue;
            }
            if let Some(open_match) = re_captures(&MD_FENCE_OPEN_RE, t)
                && let Some(marker) = open_match.get(1).map(|m| m.as_str())
            {
                let info = open_match.get(2).map_or("", |m| m.as_str());
                let first = marker.as_bytes().first().copied();
                if first != Some(b'`') || !info.contains('`') {
                    saw_markdown_fence = true;
                }
            }
        }
    }

    for (i, line) in lines.iter().enumerate().skip(start_line_idx) {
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
            let clean = strip_markdown_closing_hashes(body.as_str());
            if !clean.is_empty() {
                headings.push(MarkdownHeading {
                    level: hashes.as_str().len(),
                    text: clean.to_string(),
                    line: i + 1,
                });
            }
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

/// Parse a TOML `[table]` or `[[array.of.tables]]` header line, ignoring trailing `#` comments.
fn parse_toml_header(trimmed: &str) -> Option<(&'static str, String)> {
    let (kind, rest, close_pat) = if let Some(after) = trimmed.strip_prefix("[[") {
        ("array", after, "]]")
    } else {
        ("section", trimmed.strip_prefix('[')?, "]")
    };

    let bytes = rest.as_bytes();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let mut escape = false;
    let mut close_idx: Option<usize> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if escape {
                escape = false;
            } else if q == b'"' && b == b'\\' {
                escape = true;
            } else if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
            i += 1;
            continue;
        }
        if b == b'#' {
            return None;
        }
        if rest.get(i..).is_some_and(|s| s.starts_with(close_pat)) {
            close_idx = Some(i);
            break;
        }
        i += 1;
    }

    let close_pos = close_idx?;
    let tail = js_trim(rest.get(close_pos + close_pat.len()..).unwrap_or(""));
    if !tail.is_empty() && !tail.starts_with('#') {
        return None;
    }
    let name = js_trim(rest.get(..close_pos).unwrap_or(""));
    if name.is_empty() {
        return None;
    }
    Some((kind, name.to_owned()))
}

fn advance_toml_multiline_state(
    line: &str,
    multi_quote: &mut Option<&'static [u8]>,
    array_depth: &mut usize,
) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut escape = false;
    let mut single_quote: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(mq) = *multi_quote {
            if escape {
                escape = false;
                i += 1;
                continue;
            }
            if mq == b"\"\"\"" && b == b'\\' {
                escape = true;
                i += 1;
                continue;
            }
            if bytes.get(i..i + 3) == Some(mq) {
                let quote = mq[0];
                let mut run = 3usize;
                while bytes.get(i + run).copied() == Some(quote) {
                    run += 1;
                }
                *multi_quote = None;
                i += run;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(q) = single_quote {
            if escape {
                escape = false;
            } else if q == b'"' && b == b'\\' {
                escape = true;
            } else if b == q {
                single_quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'#' {
            break;
        }
        if bytes.get(i..i + 3) == Some(b"\"\"\"") {
            *multi_quote = Some(b"\"\"\"");
            i += 3;
            continue;
        }
        if bytes.get(i..i + 3) == Some(b"'''") {
            *multi_quote = Some(b"'''");
            i += 3;
            continue;
        }
        if b == b'"' || b == b'\'' {
            single_quote = Some(b);
        } else if b == b'[' {
            *array_depth = array_depth.saturating_add(1);
        } else if b == b']' {
            *array_depth = array_depth.saturating_sub(1);
        }
        i += 1;
    }
}

/// Count unquoted `.` separators in a TOML section header to infer nesting depth.
fn toml_header_depth(name: &str) -> usize {
    let mut dots = 0usize;
    let mut quote: Option<u8> = None;
    let mut escape = false;
    for &b in name.as_bytes() {
        if let Some(q) = quote {
            if escape {
                escape = false;
            } else if q == b'"' && b == b'\\' {
                escape = true;
            } else if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'.' {
            dots += 1;
        }
    }
    dots.min(2)
}

/// Extract `[section]` and `[[array]]` symbols from TOML files (e.g. `Cargo.toml`, `pyproject.toml`).
#[must_use]
pub fn extract_toml_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut headers: Vec<(&'static str, String, usize)> = Vec::new();
    let mut multi_quote: Option<&'static [u8]> = None;
    let mut array_depth = 0usize;

    for (i, line) in lines.iter().enumerate() {
        let was_in_multi = multi_quote.is_some();
        if !was_in_multi && array_depth == 0 {
            let trimmed = js_trim(line);
            if !trimmed.is_empty()
                && !trimmed.starts_with('#')
                && let Some((kind, name)) = parse_toml_header(trimmed)
            {
                headers.push((kind, name, i + 1));
                continue;
            }
        }
        advance_toml_multiline_state(line, &mut multi_quote, &mut array_depth);
    }

    let mut symbols: Vec<SymbolEntry> = Vec::with_capacity(headers.len());
    for (idx, (kind, name, start_line)) in headers.iter().enumerate() {
        let raw_end = headers
            .get(idx + 1)
            .map_or(lines.len(), |next| next.2.saturating_sub(1));
        let end_line = trim_trailing_blank_yaml_line(lines, *start_line, raw_end);
        symbols.push(SymbolEntry {
            kind: (*kind).to_owned(),
            name: name.clone(),
            start_line: *start_line,
            end_line,
            depth: toml_header_depth(name),
            detail: None,
        });
    }

    symbols
}

//! `GDScript` symbol outliner (port of `src/tools/outliners/gdscript.ts`).

use std::sync::LazyLock;

use regex::Regex;

use super::types::SymbolEntry;
use crate::utils::utf16::js_trim;

static CLASS_NAME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^class_name\s+([A-Za-z_](?-u:\w)*)(?-u:\b)").ok());
static CLASS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^class\s+([A-Za-z_](?-u:\w)*)(?-u:\b)").ok());
static FUNC_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:static\s+)?func\s+([A-Za-z_](?-u:\w)*)\s*\(").ok());
static SIGNAL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^signal\s+([A-Za-z_](?-u:\w)*)(?-u:\b)").ok());
static ENUM_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^enum(?:\s+([A-Za-z_](?-u:\w)*))?\s*(?:\{|$|#)").ok());

fn strip_leading_gd_annotations(text: &str) -> &str {
    let mut rest = text;
    while rest.starts_with('@') {
        let bytes = rest.as_bytes();
        let Some(&lead) = bytes.get(1) else {
            break;
        };
        if !(lead.is_ascii_alphabetic() || lead == b'_') {
            break;
        }
        let mut idx = 2usize;
        while bytes
            .get(idx)
            .copied()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            idx += 1;
        }
        while matches!(bytes.get(idx), Some(b' ' | b'\t')) {
            idx += 1;
        }
        if bytes.get(idx) == Some(&b'(') {
            let mut depth = 0usize;
            let mut quote: Option<u8> = None;
            while idx < bytes.len() {
                let Some(&ch) = bytes.get(idx) else {
                    break;
                };
                if let Some(q) = quote {
                    if ch == b'\\' {
                        idx += 2;
                        continue;
                    }
                    if ch == q {
                        quote = None;
                    }
                } else if ch == b'"' || ch == b'\'' {
                    quote = Some(ch);
                } else if ch == b'(' {
                    depth += 1;
                } else if ch == b')' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        idx += 1;
                        break;
                    }
                }
                idx += 1;
            }
        }
        while matches!(bytes.get(idx), Some(b' ' | b'\t')) {
            idx += 1;
        }
        rest = rest.get(idx.min(bytes.len())..).unwrap_or("");
    }
    rest
}

fn leading_indent(line: &str) -> (&str, usize) {
    let bytes = line.as_bytes();
    let mut idx = 0usize;
    let mut cols = 0usize;
    while let Some(&b) = bytes.get(idx) {
        if b == b' ' {
            cols += 1;
            idx += 1;
        } else if b == b'\t' {
            cols += 4;
            idx += 1;
        } else {
            break;
        }
    }
    (line.get(idx..).unwrap_or(""), cols)
}

#[derive(Debug, Clone, Copy)]
struct GdLineInfo {
    starts_in_triple: bool,
    open_brace: i64,
    close_brace: i64,
    open_paren: i64,
    close_paren: i64,
    has_code: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GdRawKind {
    ClassName,
    Class,
    Func,
    Signal,
    Enum,
}

struct GdRawItem {
    indent: usize,
    raw_kind: GdRawKind,
    name: String,
    start_idx: usize,
}

struct ClassFrame {
    indent: usize,
    end_line: usize,
}

/// Extract structural symbols from `GDScript` source lines.
pub fn extract_gdscript_symbols(raw_lines: &[String]) -> Vec<SymbolEntry> {
    if raw_lines.is_empty() {
        return Vec::new();
    }

    let lines: Vec<&str> = raw_lines
        .iter()
        .enumerate()
        .map(|(idx, line)| {
            let clean = line.strip_suffix('\r').unwrap_or(line.as_str());
            if idx == 0 {
                clean.strip_prefix('\u{feff}').unwrap_or(clean)
            } else {
                clean
            }
        })
        .collect();

    let mut info: Vec<GdLineInfo> = Vec::with_capacity(lines.len());
    let mut active_triple: Option<&[u8]> = None;

    for &line in &lines {
        let starts_in_triple = active_triple.is_some();
        let mut open_brace = 0i64;
        let mut close_brace = 0i64;
        let mut open_paren = 0i64;
        let mut close_paren = 0i64;
        let mut has_code = starts_in_triple;

        let bytes = line.as_bytes();
        let mut j = 0usize;
        while let Some(&ch) = bytes.get(j) {
            if let Some(delim) = active_triple {
                if ch == b'\\' {
                    j += 2;
                    continue;
                }
                if bytes.get(j..).is_some_and(|rest| rest.starts_with(delim)) {
                    active_triple = None;
                    j += 3;
                    continue;
                }
                j += 1;
            } else {
                if ch == b'#' {
                    break;
                }
                let tail = bytes.get(j..).unwrap_or(&[]);
                if tail.starts_with(b"\"\"\"") {
                    active_triple = Some(b"\"\"\"");
                    has_code = true;
                    j += 3;
                    continue;
                }
                if tail.starts_with(b"'''") {
                    active_triple = Some(b"'''");
                    has_code = true;
                    j += 3;
                    continue;
                }
                if ch == b'"' || ch == b'\'' {
                    has_code = true;
                    j += 1;
                    while let Some(&cur) = bytes.get(j) {
                        if cur == ch {
                            j += 1;
                            break;
                        }
                        if cur == b'\\' {
                            j += 2;
                        } else {
                            j += 1;
                        }
                    }
                    continue;
                }
                if ch != b' ' && ch != b'\t' {
                    has_code = true;
                    match ch {
                        b'{' => open_brace += 1,
                        b'}' => close_brace += 1,
                        b'(' => open_paren += 1,
                        b')' => close_paren += 1,
                        _ => {}
                    }
                }
                j += 1;
            }
        }

        info.push(GdLineInfo {
            starts_in_triple,
            open_brace,
            close_brace,
            open_paren,
            close_paren,
            has_code,
        });
    }

    let mut raw: Vec<GdRawItem> = Vec::new();
    for (i, &line) in lines.iter().enumerate() {
        if info.get(i).is_none_or(|li| li.starts_in_triple) {
            continue;
        }
        let (after_indent, indent) = leading_indent(line);
        if after_indent.is_empty() || after_indent.starts_with('#') {
            continue;
        }

        let rest = strip_leading_gd_annotations(after_indent);
        if rest.is_empty() || rest.starts_with('#') {
            continue;
        }

        if let Some(name) = CLASS_NAME_RE
            .as_ref()
            .and_then(|re| re.captures(rest))
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str().to_owned())
        {
            raw.push(GdRawItem {
                indent,
                raw_kind: GdRawKind::ClassName,
                name,
                start_idx: i,
            });
            continue;
        }

        if let Some(name) = CLASS_RE
            .as_ref()
            .and_then(|re| re.captures(rest))
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str().to_owned())
        {
            raw.push(GdRawItem {
                indent,
                raw_kind: GdRawKind::Class,
                name,
                start_idx: i,
            });
            continue;
        }

        if let Some(name) = FUNC_RE
            .as_ref()
            .and_then(|re| re.captures(rest))
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str().to_owned())
        {
            raw.push(GdRawItem {
                indent,
                raw_kind: GdRawKind::Func,
                name,
                start_idx: i,
            });
            continue;
        }

        if let Some(name) = SIGNAL_RE
            .as_ref()
            .and_then(|re| re.captures(rest))
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str().to_owned())
        {
            raw.push(GdRawItem {
                indent,
                raw_kind: GdRawKind::Signal,
                name,
                start_idx: i,
            });
            continue;
        }

        if let Some(caps) = ENUM_RE.as_ref().and_then(|re| re.captures(rest)) {
            let opt_name = caps.get(1).map(|m| m.as_str().to_owned());
            if opt_name.is_none() && info.get(i).is_none_or(|li| li.open_brace == 0) {
                let mut next_code_idx = i + 1;
                while next_code_idx < lines.len()
                    && info.get(next_code_idx).is_none_or(|li| !li.has_code)
                {
                    next_code_idx += 1;
                }
                if next_code_idx >= lines.len()
                    || info.get(next_code_idx).is_none_or(|li| li.open_brace == 0)
                {
                    continue;
                }
            }
            raw.push(GdRawItem {
                indent,
                raw_kind: GdRawKind::Enum,
                name: opt_name.unwrap_or_else(|| "<anonymous>".to_owned()),
                start_idx: i,
            });
        }
    }

    let last_idx = lines.len().saturating_sub(1);
    let mut symbols: Vec<SymbolEntry> = Vec::with_capacity(raw.len());
    let mut class_stack: Vec<ClassFrame> = Vec::new();

    for item in raw {
        let start_info = info.get(item.start_idx).copied().unwrap_or(GdLineInfo {
            starts_in_triple: false,
            open_brace: 0,
            close_brace: 0,
            open_paren: 0,
            close_paren: 0,
            has_code: false,
        });
        let mut end_idx = item.start_idx;

        match item.raw_kind {
            GdRawKind::ClassName => {
                end_idx = item.start_idx;
            }
            GdRawKind::Signal => {
                let mut paren_depth = start_info.open_paren - start_info.close_paren;
                let max_sig_scan = last_idx.min(item.start_idx.saturating_add(40));
                while paren_depth > 0 && end_idx < max_sig_scan {
                    end_idx += 1;
                    if let Some(li) = info.get(end_idx) {
                        paren_depth += li.open_paren - li.close_paren;
                    }
                }
                if paren_depth > 0 {
                    end_idx = item.start_idx;
                }
            }
            GdRawKind::Enum => {
                let mut brace_depth = 0i64;
                let mut seen_open = false;
                let max_enum_scan = last_idx.min(item.start_idx.saturating_add(500));
                for k in item.start_idx..=max_enum_scan {
                    let Some(li) = info.get(k) else {
                        break;
                    };
                    if li.open_brace > 0 {
                        seen_open = true;
                    }
                    brace_depth += li.open_brace - li.close_brace;
                    if seen_open && brace_depth <= 0 {
                        end_idx = k;
                        break;
                    }
                    if !seen_open && k > item.start_idx && li.has_code && li.open_brace == 0 {
                        break;
                    }
                }
                if seen_open && brace_depth > 0 {
                    end_idx = max_enum_scan;
                }
            }
            GdRawKind::Class | GdRawKind::Func => {
                let mut header_end_idx = item.start_idx;
                let mut paren_depth = start_info.open_paren - start_info.close_paren;
                let max_header_scan = last_idx.min(item.start_idx.saturating_add(40));
                while paren_depth > 0 && header_end_idx < max_header_scan {
                    header_end_idx += 1;
                    if let Some(li) = info.get(header_end_idx) {
                        paren_depth += li.open_paren - li.close_paren;
                    }
                }
                if paren_depth > 0 {
                    header_end_idx = item.start_idx;
                }

                end_idx = last_idx;
                for j in (header_end_idx + 1)..lines.len() {
                    if info.get(j).is_none_or(|li| li.starts_in_triple) {
                        continue;
                    }
                    let Some(&line) = lines.get(j) else {
                        break;
                    };
                    let trimmed = js_trim(line);
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    let (_, cur_indent) = leading_indent(line);
                    if cur_indent <= item.indent {
                        end_idx = j - 1;
                        break;
                    }
                }

                while end_idx > header_end_idx {
                    if info.get(end_idx).is_some_and(|li| li.starts_in_triple) {
                        break;
                    }
                    let Some(&end_line_str) = lines.get(end_idx) else {
                        break;
                    };
                    let end_trimmed = js_trim(end_line_str);
                    if end_trimmed.is_empty() {
                        end_idx -= 1;
                        continue;
                    }
                    if end_trimmed.starts_with('#') {
                        let (_, comment_indent) = leading_indent(end_line_str);
                        if comment_indent <= item.indent {
                            end_idx -= 1;
                            continue;
                        }
                    }
                    break;
                }
            }
        }

        let start_line = item.start_idx + 1;
        let end_line = start_line.max(end_idx + 1);

        while class_stack
            .last()
            .is_some_and(|top| top.end_line < start_line || top.indent >= item.indent)
        {
            class_stack.pop();
        }

        let depth = if !class_stack.is_empty() {
            class_stack.len()
        } else if item.indent > 0 {
            (item.indent / 4).max(1)
        } else {
            0
        };

        let kind = match item.raw_kind {
            GdRawKind::ClassName => "class_name",
            GdRawKind::Class => "class",
            GdRawKind::Func => {
                if item.indent > 0 {
                    "method"
                } else {
                    "function"
                }
            }
            GdRawKind::Signal => "signal",
            GdRawKind::Enum => "enum",
        };

        symbols.push(SymbolEntry {
            kind: kind.to_owned(),
            name: item.name,
            start_line,
            end_line,
            depth,
            detail: None,
        });

        if item.raw_kind == GdRawKind::Class {
            class_stack.push(ClassFrame {
                indent: item.indent,
                end_line,
            });
        }
    }

    symbols
}

use std::collections::VecDeque;
use std::sync::LazyLock;

use regex::Regex;

use crate::outliners::brace_scanner::{find_brace_block_end, scan_braces_on_line};
use crate::outliners::lex::{next_char_len, re_captures, re_is_match};
use crate::outliners::types::{BraceLang, ScanState, SymbolEntry};
use crate::utils::utf16::{floor_boundary, is_js_whitespace, js_trim};

const SHELL_RESERVED: &[&str] = &[
    "if", "for", "while", "until", "case", "select", "function", "time", "coproc",
];

static SHELL_HEREDOC_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"^<<(-?)\s*(?:'([^']+)'|"([^"]+)"|\\?([A-Za-z_][A-Za-z0-9_-]*))"#).ok()
});
static SHELL_EMPTY_PARENS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\(\s*\)").ok());
static SHELL_SAME_LINE_FN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^[ \t]*(?:function\s+([A-Za-z_][A-Za-z0-9_.:-]*)(?:\s*\(\s*\))?|([A-Za-z_][A-Za-z0-9_.:-]*)\s*\(\s*\))\s*([{(])",
    )
    .ok()
});
static SHELL_HEADER_ONLY_FN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^[ \t]*(?:function\s+([A-Za-z_][A-Za-z0-9_.:-]*)(?:\s*\(\s*\))?|([A-Za-z_][A-Za-z0-9_.:-]*)\s*\(\s*\))\s*$",
    )
    .ok()
});

static PROTO_BLOCK_COMMENT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?s)/\*.*?\*/").ok());
static PROTO_LINE_COMMENT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"//.*$").ok());
static PROTO_PKG_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*package\s+([A-Za-z_][A-Za-z0-9_.]*)\s*;").ok());
static PROTO_BLOCK_DECL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\s*(message|service|enum|oneof|extend)\s+(\.?[A-Za-z_][A-Za-z0-9_.]*)(.*)$").ok()
});
static PROTO_RPC_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*rpc\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(").ok());

#[inline]
pub(super) fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(is_js_whitespace)
}

#[inline]
pub(super) fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_whitespace)
}

pub(super) struct HeredocDelim {
    pub(super) delim: String,
    pub(super) indented: bool,
}

#[derive(Default)]
struct ShellScanState {
    in_single_quote: bool,
    in_double_quote: bool,
    heredocs: VecDeque<HeredocDelim>,
}

struct ShellLineScan {
    code: String,
    open_brace: usize,
    close_brace: usize,
    open_paren: usize,
    close_paren: usize,
    was_in_heredoc_or_quote: bool,
}

fn scan_shell_line(line: &str, state: &mut ShellScanState) -> ShellLineScan {
    let mut code = String::new();
    let mut open_brace = 0usize;
    let mut close_brace = 0usize;
    let mut open_paren = 0usize;
    let mut close_paren = 0usize;

    if let Some(cur) = state.heredocs.front() {
        let candidate = if cur.indented {
            js_trim(line)
        } else {
            js_trim_end(line)
        };
        if candidate == cur.delim {
            state.heredocs.pop_front();
        }
        return ShellLineScan {
            code,
            open_brace,
            close_brace,
            open_paren,
            close_paren,
            was_in_heredoc_or_quote: true,
        };
    }

    let was_in_quote = state.in_single_quote || state.in_double_quote;
    let mut arith_depth = 0usize;
    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let ch = bytes[i];
        let next = bytes.get(i + 1).copied();

        if state.in_single_quote {
            if ch == b'\'' {
                state.in_single_quote = false;
            }
            i += if ch < 0x80 { 1 } else { next_char_len(line, i) };
            continue;
        }

        if state.in_double_quote {
            if ch == b'\\' {
                i += 1;
                if i < bytes.len() {
                    i += next_char_len(line, i);
                }
                continue;
            }
            if ch == b'"' {
                state.in_double_quote = false;
            }
            i += if ch < 0x80 { 1 } else { next_char_len(line, i) };
            continue;
        }

        if ch == b'\\' {
            i += 1;
            if i < bytes.len() {
                i += next_char_len(line, i);
            }
            continue;
        }

        if ch == b'#' {
            let starts_comment = i == 0
                || line
                    .get(..i)
                    .and_then(|s| s.chars().next_back())
                    .is_some_and(|pc| {
                        is_js_whitespace(pc) || matches!(pc, ';' | '&' | '|' | '(' | ')')
                    });
            if starts_comment {
                break;
            }
        }

        if ch == b'\'' {
            state.in_single_quote = true;
            code.push_str("''");
            i += 1;
            continue;
        }

        if ch == b'"' {
            state.in_double_quote = true;
            code.push_str("\"\"");
            i += 1;
            continue;
        }

        if ch == b'(' && next == Some(b'(') {
            arith_depth += 1;
            open_paren += 2;
            code.push_str("((");
            i += 2;
            continue;
        }
        if ch == b')' && next == Some(b')') && arith_depth > 0 {
            arith_depth -= 1;
            close_paren += 2;
            code.push_str("))");
            i += 2;
            continue;
        }

        if arith_depth == 0 && ch == b'<' && next == Some(b'<') {
            // Ignore bash here-strings (`<<<word` / `<<< "$var"`) — only true `<<` / `<<-` open heredocs.
            if bytes.get(i + 2).copied() == Some(b'<') {
                while i < bytes.len() && bytes[i] == b'<' {
                    code.push('<');
                    i += 1;
                }
                continue;
            }
            let win_end = floor_boundary(line, i.saturating_add(128));
            let window = line.get(i..win_end).unwrap_or("");
            if let Some(hm) = re_captures(&SHELL_HEREDOC_RE, window)
                && let Some(full) = hm.get(0)
            {
                let delim = hm
                    .get(2)
                    .or_else(|| hm.get(3))
                    .or_else(|| hm.get(4))
                    .map(|m| m.as_str())
                    .filter(|s| !s.is_empty());
                if let Some(d) = delim {
                    let indented = hm.get(1).is_some_and(|m| m.as_str() == "-");
                    state.heredocs.push_back(HeredocDelim {
                        delim: d.to_string(),
                        indented,
                    });
                    code.push_str("<<");
                    i += full.end();
                    continue;
                }
            }
        }

        if ch < 0x80 {
            let c = ch as char;
            code.push(c);
            match ch {
                b'{' => open_brace += 1,
                b'}' => close_brace += 1,
                b'(' => open_paren += 1,
                b')' => close_paren += 1,
                _ => {}
            }
            i += 1;
        } else if let Some(c) = line.get(i..).and_then(|s| s.chars().next()) {
            code.push(c);
            i += c.len_utf8();
        } else {
            i += 1;
        }
    }

    ShellLineScan {
        code,
        open_brace,
        close_brace,
        open_paren,
        close_paren,
        was_in_heredoc_or_quote: was_in_quote,
    }
}

fn find_shell_function_end(
    lines: &[String],
    start_idx: usize,
    body_kind: u8,
    open_line_idx: usize,
) -> usize {
    let mut state = ShellScanState::default();
    let mut depth: isize = 0;
    let mut seen_open = false;
    let max_scan = lines.len().min(start_idx.saturating_add(2_000));

    for (offset, line) in lines
        .get(start_idx..max_scan)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let i = start_idx + offset;
        let scan = scan_shell_line(line, &mut state);
        if i < open_line_idx {
            continue;
        }
        if body_kind == b'{' {
            if scan.open_brace > 0 {
                seen_open = true;
            }
            depth += isize::try_from(scan.open_brace).unwrap_or(isize::MAX)
                - isize::try_from(scan.close_brace).unwrap_or(isize::MAX);
        } else {
            let mut open_p = scan.open_paren;
            let mut close_p = scan.close_paren;
            if i == start_idx && open_line_idx == start_idx {
                // Subtract `()` signature parens if present on the header line before `(` body.
                let sig_parens = usize::from(re_is_match(&SHELL_EMPTY_PARENS_RE, &scan.code));
                open_p = open_p.saturating_sub(sig_parens);
                close_p = close_p.saturating_sub(sig_parens);
            }
            if open_p > 0 {
                seen_open = true;
            }
            depth += isize::try_from(open_p).unwrap_or(isize::MAX)
                - isize::try_from(close_p).unwrap_or(isize::MAX);
        }
        if seen_open && depth <= 0 && state.heredocs.is_empty() {
            return i + 1;
        }
    }

    if seen_open {
        lines.len().min(max_scan)
    } else {
        start_idx + 1
    }
}

#[must_use]
pub fn extract_shell_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut state = ShellScanState::default();

    for (i, line) in lines.iter().enumerate() {
        let scan = scan_shell_line(line, &mut state);
        if scan.was_in_heredoc_or_quote {
            continue;
        }
        let code = &scan.code;
        if js_trim(code).is_empty() {
            continue;
        }

        if let Some(m_same) = re_captures(&SHELL_SAME_LINE_FN_RE, code) {
            let fn_name = m_same
                .get(1)
                .or_else(|| m_same.get(2))
                .map(|m| m.as_str())
                .filter(|s| !s.is_empty());
            let opener = m_same
                .get(3)
                .and_then(|m| m.as_str().as_bytes().first().copied());
            if let (Some(name), Some(op)) = (fn_name, opener)
                && !SHELL_RESERVED.contains(&name)
            {
                symbols.push(SymbolEntry {
                    kind: "function".to_string(),
                    name: name.to_string(),
                    start_line: i + 1,
                    end_line: find_shell_function_end(lines, i, op, i),
                    depth: 0,
                    detail: None,
                });
                continue;
            }
        }

        if let Some(m_head) = re_captures(&SHELL_HEADER_ONLY_FN_RE, code) {
            let fn_name = m_head
                .get(1)
                .or_else(|| m_head.get(2))
                .map(|m| m.as_str())
                .filter(|s| !s.is_empty());
            if let Some(name) = fn_name
                && !SHELL_RESERVED.contains(&name)
            {
                let limit = lines.len().min(i.saturating_add(5));
                for (offset, next_line) in lines.get(i + 1..limit).unwrap_or(&[]).iter().enumerate()
                {
                    let k = i + 1 + offset;
                    let next_trim = js_trim(next_line);
                    if next_trim.is_empty() || next_trim.starts_with('#') {
                        continue;
                    }
                    if let Some(&first) = next_trim.as_bytes().first()
                        && (first == b'{' || first == b'(')
                    {
                        symbols.push(SymbolEntry {
                            kind: "function".to_string(),
                            name: name.to_string(),
                            start_line: i + 1,
                            end_line: find_shell_function_end(lines, i, first, k),
                            depth: 0,
                            detail: None,
                        });
                    }
                    break;
                }
            }
        }
    }

    symbols
}

fn strip_proto_inline_comments(s: &str) -> String {
    let no_block = PROTO_BLOCK_COMMENT_RE
        .as_ref()
        .map_or_else(|| s.to_string(), |re| re.replace_all(s, " ").into_owned());
    let no_line = PROTO_LINE_COMMENT_RE.as_ref().map_or_else(
        || no_block.clone(),
        |re| re.replace(&no_block, "").into_owned(),
    );
    js_trim(&no_line).to_string()
}

fn has_proto_open_brace_soon(lines: &[String], line_idx: usize, rest_after_name: &str) -> bool {
    let tail = strip_proto_inline_comments(rest_after_name);
    if tail.starts_with('{') {
        return true;
    }
    if !tail.is_empty() {
        return false;
    }
    let limit = lines.len().min(line_idx.saturating_add(4));
    for next_line in lines.get(line_idx + 1..limit).unwrap_or(&[]) {
        let next_trim = strip_proto_inline_comments(next_line);
        if next_trim.is_empty() {
            continue;
        }
        return next_trim.starts_with('{');
    }
    false
}

#[must_use]
pub fn extract_proto_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut state = ScanState::default();
    let mut brace_depth = 0usize;

    for (i, line) in lines.iter().enumerate() {
        let was_in_comment = state.in_block_comment;
        let depth_before_line = brace_depth;
        let scan = scan_braces_on_line(line, &mut state, BraceLang::C, false, false);
        brace_depth = brace_depth
            .saturating_add(scan.open)
            .saturating_sub(scan.close);

        if was_in_comment {
            continue;
        }
        let trimmed = js_trim(line);
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
        {
            continue;
        }

        if depth_before_line == 0
            && let Some(pm) = re_captures(&PROTO_PKG_RE, line)
            && let Some(name) = pm.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            symbols.push(SymbolEntry {
                kind: "package".to_string(),
                name: name.to_string(),
                start_line: i + 1,
                end_line: i + 1,
                depth: 0,
                detail: None,
            });
            continue;
        }

        if let Some(bm) = re_captures(&PROTO_BLOCK_DECL_RE, line)
            && let (Some(kind), Some(name)) = (
                bm.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty()),
                bm.get(2).map(|m| m.as_str()).filter(|s| !s.is_empty()),
            )
            && has_proto_open_brace_soon(lines, i, bm.get(3).map_or("", |m| m.as_str()))
        {
            symbols.push(SymbolEntry {
                kind: kind.to_string(),
                name: name.to_string(),
                start_line: i + 1,
                end_line: find_brace_block_end(lines, i, BraceLang::C),
                depth: 2.min(depth_before_line),
                detail: None,
            });
            continue;
        }

        if depth_before_line >= 1
            && let Some(rm) = re_captures(&PROTO_RPC_RE, line)
            && let Some(name) = rm.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            symbols.push(SymbolEntry {
                kind: "rpc".to_string(),
                name: name.to_string(),
                start_line: i + 1,
                end_line: find_brace_block_end(lines, i, BraceLang::C),
                depth: 2.min(depth_before_line),
                detail: None,
            });
        }
    }

    symbols
}

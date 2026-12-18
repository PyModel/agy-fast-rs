//! Shell, Protobuf, GraphQL, Terraform/HCL, and Dockerfile outliners
//! (port of `src/tools/outliners/devops-schema.ts`).

use std::collections::VecDeque;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::utils::utf16::{floor_boundary, is_js_whitespace, js_trim, slice_safe_chars};

use super::brace_scanner::{find_brace_block_end, scan_braces_on_line};
use super::types::{BraceLang, ScanState, SymbolEntry};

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

static GQL_TOP_DEF_START_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:extend\s+)?(?:type|input|interface|enum|union|scalar|directive|schema|fragment|query|mutation|subscription)(?-u:\b)",
    )
    .ok()
});
static GQL_ON_REPEATABLE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:on|repeatable)(?-u:\b)").ok());
static GQL_NAMED_TYPE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:extend\s+)?(type|input|interface|enum|union|scalar)\s+([A-Za-z_][A-Za-z0-9_]*)(?-u:\b)",
    )
    .ok()
});
static GQL_DIRECTIVE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^directive\s+(@[A-Za-z_][A-Za-z0-9_]*)(?-u:\b)").ok());
static GQL_SCHEMA_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:extend\s+)?schema(?-u:\b)(?:\s*@|\s*\{|\s*$)").ok());
static GQL_FRAGMENT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^fragment\s+([A-Za-z_][A-Za-z0-9_]*)\s+on\s+[A-Za-z_][A-Za-z0-9_]*").ok()
});
static GQL_OP_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(query|mutation|subscription)(?-u:\b)(?:\s+([A-Za-z_][A-Za-z0-9_]*))?\s*(?:[({@]|$)",
    )
    .ok()
});

static HCL_HEREDOC_HEAD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^<<(-?)([A-Za-z0-9_][A-Za-z0-9_-]*)").ok());
static HCL_HEREDOC_TAIL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*(?:#|//|$)").ok());
static HCL_TWO_LABEL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"^(resource|data)\s+(?:"([^"]+)"|([A-Za-z_][A-Za-z0-9_-]*))\s+(?:"([^"]+)"|([A-Za-z_][A-Za-z0-9_-]*))\s*\{"#,
    )
    .ok()
});
static HCL_ONE_LABEL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"^(variable|output|module|provider|check)\s+(?:"([^"]+)"|([A-Za-z_][A-Za-z0-9_-]*))\s*\{"#).ok()
});
static HCL_ZERO_LABEL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(locals|terraform|moved|import)\s*\{").ok());
static HCL_ASSIGN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z_][A-Za-z0-9_-]*)\s*=(?:[^=]|$)").ok());

static DOCKER_HEREDOC_HEAD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"^(-?)[ \t]*(?:'([A-Za-z0-9_][A-Za-z0-9_-]*)'|"([A-Za-z0-9_][A-Za-z0-9_-]*)"|([A-Za-z0-9_][A-Za-z0-9_-]*))"#,
    )
    .ok()
});
static DOCKER_ESCAPE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^#\s*(?i-u:escape)\s*=\s*([\\`])\s*$").ok());
static WS_RUN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\s+").ok());
static DOCKER_INSTR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z]+)\s+(.*)$").ok());
static DOCKER_FROM_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(\S+)(?:\s+(?i-u:AS)\s+([A-Za-z0-9_.-]+))?").ok());
static IDENT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").ok());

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
fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(is_js_whitespace)
}

#[inline]
fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_whitespace)
}

struct HeredocDelim {
    delim: String,
    indented: bool,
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

#[derive(Default)]
struct GraphqlScanState {
    in_block_string: bool,
}

struct GraphqlLineScan {
    code: String,
    open_brace: usize,
    close_brace: usize,
    open_paren: usize,
    close_paren: usize,
    last_token_char: Option<char>,
}

fn scan_graphql_line(line: &str, state: &mut GraphqlScanState) -> GraphqlLineScan {
    let mut code = String::new();
    let mut open_brace = 0usize;
    let mut close_brace = 0usize;
    let mut open_paren = 0usize;
    let mut close_paren = 0usize;
    let mut last_token_char: Option<char> = None;
    let mut in_single_line_str = false;
    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let ch = bytes[i];
        if state.in_block_string {
            if ch == b'\\' && bytes.get(i + 1..i + 4) == Some(b"\"\"\"") {
                i += 4;
                continue;
            }
            if bytes.get(i..i + 3) == Some(b"\"\"\"") {
                state.in_block_string = false;
                i += 3;
                continue;
            }
            i += if ch < 0x80 { 1 } else { next_char_len(line, i) };
            continue;
        }

        if in_single_line_str {
            if ch == b'\\' {
                i += 1;
                if i < bytes.len() {
                    i += next_char_len(line, i);
                }
                continue;
            }
            if ch == b'"' {
                in_single_line_str = false;
                last_token_char = Some('"');
            }
            i += if ch < 0x80 { 1 } else { next_char_len(line, i) };
            continue;
        }

        if ch == b'#' {
            break;
        }

        if bytes.get(i..i + 3) == Some(b"\"\"\"") {
            state.in_block_string = true;
            code.push(' ');
            i += 3;
            continue;
        }

        if ch == b'"' {
            in_single_line_str = true;
            code.push_str("\"\"");
            i += 1;
            continue;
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
            if !is_js_whitespace(c) {
                last_token_char = Some(c);
            }
            i += 1;
        } else if let Some(c) = line.get(i..).and_then(|s| s.chars().next()) {
            code.push(c);
            if !is_js_whitespace(c) {
                last_token_char = Some(c);
            }
            i += c.len_utf8();
        } else {
            i += 1;
        }
    }

    GraphqlLineScan {
        code,
        open_brace,
        close_brace,
        open_paren,
        close_paren,
        last_token_char,
    }
}

fn find_graphql_definition_end(
    lines: &[String],
    start_idx: usize,
    expects_brace_block: bool,
) -> usize {
    let mut state = GraphqlScanState::default();
    let mut brace_depth: isize = 0;
    let mut paren_depth = 0usize;
    let mut seen_brace = false;
    let mut end_line_idx = start_idx;
    let mut prev_last_char: Option<char> = None;
    let max_scan = lines.len().min(start_idx.saturating_add(2_000));

    for (offset, line) in lines
        .get(start_idx..max_scan)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let i = start_idx + offset;
        let was_in_block_str = state.in_block_string;
        let scan = scan_graphql_line(line, &mut state);
        let trimmed_code = js_trim(&scan.code);

        if i > start_idx
            && !seen_brace
            && paren_depth == 0
            && !was_in_block_str
            && !state.in_block_string
        {
            if trimmed_code.is_empty() {
                if !expects_brace_block
                    && prev_last_char != Some('=')
                    && prev_last_char != Some('|')
                {
                    return end_line_idx + 1;
                }
                continue;
            }
            if re_is_match(&GQL_TOP_DEF_START_RE, trimmed_code) {
                return end_line_idx + 1;
            }
            if !expects_brace_block
                && prev_last_char != Some('=')
                && prev_last_char != Some('|')
                && !trimmed_code.starts_with('|')
                && !trimmed_code.starts_with('@')
                && !trimmed_code.starts_with('=')
                && !re_is_match(&GQL_ON_REPEATABLE_RE, trimmed_code)
            {
                return end_line_idx + 1;
            }
        }

        if scan.open_brace > 0 {
            seen_brace = true;
        }
        brace_depth += isize::try_from(scan.open_brace).unwrap_or(isize::MAX)
            - isize::try_from(scan.close_brace).unwrap_or(isize::MAX);
        paren_depth = paren_depth
            .saturating_add(scan.open_paren)
            .saturating_sub(scan.close_paren);

        if !trimmed_code.is_empty() || was_in_block_str || state.in_block_string {
            end_line_idx = i;
        }
        if scan.last_token_char.is_some() {
            prev_last_char = scan.last_token_char;
        }

        if seen_brace && brace_depth <= 0 && paren_depth == 0 {
            return i + 1;
        }
    }

    end_line_idx + 1
}

#[must_use]
pub fn extract_graphql_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut state = GraphqlScanState::default();
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;

    for (i, line) in lines.iter().enumerate() {
        let was_in_block_string = state.in_block_string;
        let brace_before = brace_depth;
        let paren_before = paren_depth;
        let scan = scan_graphql_line(line, &mut state);

        brace_depth = brace_depth
            .saturating_add(scan.open_brace)
            .saturating_sub(scan.close_brace);
        paren_depth = paren_depth
            .saturating_add(scan.open_paren)
            .saturating_sub(scan.close_paren);

        if was_in_block_string || brace_before > 0 || paren_before > 0 {
            continue;
        }
        let code = js_trim(&scan.code);
        if code.is_empty() {
            continue;
        }

        if let Some(tm) = re_captures(&GQL_NAMED_TYPE_RE, code)
            && let (Some(kind), Some(name)) = (
                tm.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty()),
                tm.get(2).map(|m| m.as_str()).filter(|s| !s.is_empty()),
            )
        {
            let expects_brace = kind != "union" && kind != "scalar";
            symbols.push(SymbolEntry {
                kind: kind.to_string(),
                name: name.to_string(),
                start_line: i + 1,
                end_line: find_graphql_definition_end(lines, i, expects_brace),
                depth: 0,
                detail: None,
            });
            continue;
        }

        if let Some(dm) = re_captures(&GQL_DIRECTIVE_RE, code)
            && let Some(name) = dm.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            symbols.push(SymbolEntry {
                kind: "directive".to_string(),
                name: name.to_string(),
                start_line: i + 1,
                end_line: find_graphql_definition_end(lines, i, false),
                depth: 0,
                detail: None,
            });
            continue;
        }

        if re_is_match(&GQL_SCHEMA_RE, code) {
            symbols.push(SymbolEntry {
                kind: "schema".to_string(),
                name: "schema".to_string(),
                start_line: i + 1,
                end_line: find_graphql_definition_end(lines, i, true),
                depth: 0,
                detail: None,
            });
            continue;
        }

        if let Some(fm) = re_captures(&GQL_FRAGMENT_RE, code)
            && let Some(name) = fm.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            symbols.push(SymbolEntry {
                kind: "fragment".to_string(),
                name: name.to_string(),
                start_line: i + 1,
                end_line: find_graphql_definition_end(lines, i, true),
                depth: 0,
                detail: None,
            });
            continue;
        }

        if let Some(om) = re_captures(&GQL_OP_RE, code)
            && let Some(kind) = om.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            let name = om
                .get(2)
                .map(|m| m.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(kind);
            symbols.push(SymbolEntry {
                kind: kind.to_string(),
                name: name.to_string(),
                start_line: i + 1,
                end_line: find_graphql_definition_end(lines, i, true),
                depth: 0,
                detail: None,
            });
        }
    }

    symbols
}

#[derive(Default)]
struct HclScanState {
    in_block_comment: bool,
    in_string: bool,
    interp_brace_stack: Vec<usize>,
    heredoc: Option<HeredocDelim>,
}

struct HclLineScan {
    code: String,
    open_brace: usize,
    close_brace: usize,
    open_bracket: usize,
    close_bracket: usize,
    open_paren: usize,
    close_paren: usize,
    last_code_char: Option<char>,
}

fn scan_hcl_line(line: &str, state: &mut HclScanState) -> HclLineScan {
    let mut code = String::new();
    let mut open_brace = 0usize;
    let mut close_brace = 0usize;
    let mut open_bracket = 0usize;
    let mut close_bracket = 0usize;
    let mut open_paren = 0usize;
    let mut close_paren = 0usize;
    let mut last_code_char: Option<char> = None;

    if let Some(ref hd) = state.heredoc {
        let check = if hd.indented {
            js_trim(line)
        } else {
            js_trim_end(line)
        };
        if check == hd.delim {
            last_code_char = check.chars().next_back();
            state.heredoc = None;
        }
        return HclLineScan {
            code,
            open_brace,
            close_brace,
            open_bracket,
            close_bracket,
            open_paren,
            close_paren,
            last_code_char,
        };
    }

    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let ch = bytes[i];
        let next = bytes.get(i + 1).copied();

        if state.in_block_comment {
            if ch == b'*' && next == Some(b'/') {
                state.in_block_comment = false;
                i += 2;
            } else {
                i += if ch < 0x80 { 1 } else { next_char_len(line, i) };
            }
            continue;
        }

        if state.in_string {
            if ch == b'\\' {
                i += 1;
                if i < bytes.len() {
                    i += next_char_len(line, i);
                }
                continue;
            }
            if ch == b'$' && next == Some(b'{') {
                state.in_string = false;
                state.interp_brace_stack.push(0);
                i += 2;
                continue;
            }
            if ch == b'"' {
                state.in_string = false;
                last_code_char = Some('"');
            }
            i += if ch < 0x80 { 1 } else { next_char_len(line, i) };
            continue;
        }

        if ch == b'#' || (ch == b'/' && next == Some(b'/')) {
            break;
        }

        if ch == b'/' && next == Some(b'*') {
            state.in_block_comment = true;
            code.push(' ');
            i += 2;
            continue;
        }

        if ch == b'"' {
            state.in_string = true;
            if state.interp_brace_stack.is_empty() {
                let mut end_q = i + 1;
                while end_q < bytes.len() {
                    let qb = bytes[end_q];
                    if qb == b'\\' {
                        end_q += 1;
                        if end_q < bytes.len() {
                            end_q += next_char_len(line, end_q);
                        }
                        continue;
                    }
                    if qb == b'$' && bytes.get(end_q + 1).copied() == Some(b'{') {
                        break;
                    }
                    if qb == b'"' {
                        break;
                    }
                    end_q += if qb < 0x80 {
                        1
                    } else {
                        next_char_len(line, end_q)
                    };
                }
                if bytes.get(end_q).copied() == Some(b'"') {
                    if let Some(lit) = line.get(i..=end_q) {
                        code.push_str(lit);
                    }
                    state.in_string = false;
                    last_code_char = Some('"');
                    i = end_q + 1;
                    continue;
                }
            }
            code.push_str("\"\"");
            i += 1;
            continue;
        }

        if let Some(top) = state.interp_brace_stack.last_mut() {
            if ch == b'{' {
                *top += 1;
            } else if ch == b'}' {
                if *top == 0 {
                    state.interp_brace_stack.pop();
                    state.in_string = true;
                } else {
                    *top -= 1;
                }
            }
            i += if ch < 0x80 { 1 } else { next_char_len(line, i) };
            continue;
        }

        if ch == b'<' && next == Some(b'<') {
            // Ignore `<<<` sequences — only true `<<` / `<<-` open HCL heredocs.
            if bytes.get(i + 2).copied() == Some(b'<') {
                while i < bytes.len() && bytes[i] == b'<' {
                    code.push('<');
                    i += 1;
                }
                last_code_char = Some('<');
                continue;
            }
            let win_end = floor_boundary(line, i.saturating_add(128));
            let window = line.get(i..win_end).unwrap_or("");
            if let Some(hm) = re_captures(&HCL_HEREDOC_HEAD_RE, window)
                && let (Some(full), Some(delim_m)) = (hm.get(0), hm.get(2))
            {
                let rest = window.get(full.end()..).unwrap_or("");
                // Manual lookahead equivalent to `(?=\s*(?:#|//|$))` without consuming.
                if !delim_m.as_str().is_empty() && re_is_match(&HCL_HEREDOC_TAIL_RE, rest) {
                    let indented = hm.get(1).is_some_and(|m| m.as_str() == "-");
                    state.heredoc = Some(HeredocDelim {
                        delim: delim_m.as_str().to_string(),
                        indented,
                    });
                    code.push_str("<<");
                    last_code_char = Some('<');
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
                b'[' => open_bracket += 1,
                b']' => close_bracket += 1,
                b'(' => open_paren += 1,
                b')' => close_paren += 1,
                _ => {}
            }
            if !is_js_whitespace(c) {
                last_code_char = Some(c);
            }
            i += 1;
        } else if let Some(c) = line.get(i..).and_then(|s| s.chars().next()) {
            code.push(c);
            if !is_js_whitespace(c) {
                last_code_char = Some(c);
            }
            i += c.len_utf8();
        } else {
            i += 1;
        }
    }

    HclLineScan {
        code,
        open_brace,
        close_brace,
        open_bracket,
        close_bracket,
        open_paren,
        close_paren,
        last_code_char,
    }
}

fn find_hcl_end_line(lines: &[String], start_idx: usize, is_assignment: bool) -> usize {
    let mut state = HclScanState::default();
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut seen_open_brace = false;
    let max_scan = lines.len().min(start_idx.saturating_add(2_000));

    for (offset, line) in lines
        .get(start_idx..max_scan)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let i = start_idx + offset;
        let scan = scan_hcl_line(line, &mut state);
        if scan.open_brace > 0 {
            seen_open_brace = true;
        }
        brace_depth = brace_depth
            .saturating_add(scan.open_brace)
            .saturating_sub(scan.close_brace);
        bracket_depth = bracket_depth
            .saturating_add(scan.open_bracket)
            .saturating_sub(scan.close_bracket);
        paren_depth = paren_depth
            .saturating_add(scan.open_paren)
            .saturating_sub(scan.close_paren);

        if is_assignment {
            if i == start_idx && scan.last_code_char == Some('=') {
                continue;
            }
            if brace_depth == 0
                && bracket_depth == 0
                && paren_depth == 0
                && state.heredoc.is_none()
                && !state.in_block_comment
                && !state.in_string
                && state.interp_brace_stack.is_empty()
            {
                return i + 1;
            }
        } else if seen_open_brace
            && brace_depth == 0
            && bracket_depth == 0
            && paren_depth == 0
            && state.heredoc.is_none()
        {
            return i + 1;
        }
    }

    lines.len().min(max_scan)
}

#[must_use]
pub fn extract_terraform_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut state = HclScanState::default();
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;

    for (i, line) in lines.iter().enumerate() {
        let was_in_comment = state.in_block_comment;
        let was_in_heredoc = state.heredoc.is_some();
        let was_in_string = state.in_string || !state.interp_brace_stack.is_empty();
        let at_top = brace_depth == 0 && bracket_depth == 0 && paren_depth == 0;

        let scan = scan_hcl_line(line, &mut state);
        brace_depth = brace_depth
            .saturating_add(scan.open_brace)
            .saturating_sub(scan.close_brace);
        bracket_depth = bracket_depth
            .saturating_add(scan.open_bracket)
            .saturating_sub(scan.close_bracket);
        paren_depth = paren_depth
            .saturating_add(scan.open_paren)
            .saturating_sub(scan.close_paren);

        if !at_top || was_in_comment || was_in_heredoc || was_in_string {
            continue;
        }
        let code = js_trim(&scan.code);
        if code.is_empty() {
            continue;
        }

        if let Some(m2) = re_captures(&HCL_TWO_LABEL_RE, code)
            && let Some(kind) = m2.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            let type_name = m2
                .get(2)
                .or_else(|| m2.get(3))
                .map(|m| m.as_str())
                .filter(|s| !s.is_empty());
            let local_name = m2
                .get(4)
                .or_else(|| m2.get(5))
                .map(|m| m.as_str())
                .filter(|s| !s.is_empty());
            if let (Some(tn), Some(ln)) = (type_name, local_name) {
                symbols.push(SymbolEntry {
                    kind: kind.to_string(),
                    name: format!("{tn}.{ln}"),
                    start_line: i + 1,
                    end_line: find_hcl_end_line(lines, i, false),
                    depth: 0,
                    detail: None,
                });
                continue;
            }
        }

        if let Some(m1) = re_captures(&HCL_ONE_LABEL_RE, code)
            && let Some(kind) = m1.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            let label = m1
                .get(2)
                .or_else(|| m1.get(3))
                .map(|m| m.as_str())
                .filter(|s| !s.is_empty());
            if let Some(lbl) = label {
                symbols.push(SymbolEntry {
                    kind: kind.to_string(),
                    name: lbl.to_string(),
                    start_line: i + 1,
                    end_line: find_hcl_end_line(lines, i, false),
                    depth: 0,
                    detail: None,
                });
                continue;
            }
        }

        if let Some(m0) = re_captures(&HCL_ZERO_LABEL_RE, code)
            && let Some(kind) = m0.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            symbols.push(SymbolEntry {
                kind: kind.to_string(),
                name: kind.to_string(),
                start_line: i + 1,
                end_line: find_hcl_end_line(lines, i, false),
                depth: 0,
                detail: None,
            });
            continue;
        }

        if let Some(ma) = re_captures(&HCL_ASSIGN_RE, code)
            && let Some(name) = ma.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            symbols.push(SymbolEntry {
                kind: "key".to_string(),
                name: name.to_string(),
                start_line: i + 1,
                end_line: find_hcl_end_line(lines, i, true),
                depth: 0,
                detail: None,
            });
        }
    }

    symbols
}

fn find_dockerfile_heredoc_delims(instruction: &str) -> Vec<HeredocDelim> {
    let mut delims: Vec<HeredocDelim> = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let bytes = instruction.as_bytes();
    let mut c = 0usize;

    while c < bytes.len() {
        let ch = bytes[c];
        if in_single {
            if ch == b'\'' {
                in_single = false;
            }
            c += if ch < 0x80 {
                1
            } else {
                next_char_len(instruction, c)
            };
            continue;
        }
        if in_double {
            if ch == b'\\' {
                c += 1;
                if c < bytes.len() {
                    c += next_char_len(instruction, c);
                }
                continue;
            }
            if ch == b'"' {
                in_double = false;
            }
            c += if ch < 0x80 {
                1
            } else {
                next_char_len(instruction, c)
            };
            continue;
        }
        if ch == b'\\' {
            c += 1;
            if c < bytes.len() {
                c += next_char_len(instruction, c);
            }
            continue;
        }
        if ch == b'\'' {
            in_single = true;
            c += 1;
            continue;
        }
        if ch == b'"' {
            in_double = true;
            c += 1;
            continue;
        }
        if ch == b'#' {
            let starts_comment = c == 0
                || instruction
                    .get(..c)
                    .and_then(|s| s.chars().next_back())
                    .is_some_and(is_js_whitespace);
            if starts_comment {
                break;
            }
        }
        if ch == b'<' && bytes.get(c + 1).copied() == Some(b'<') {
            // Ignore bash here-strings (`<<<word`) — only true `<<` / `<<-` open heredocs.
            if bytes.get(c + 2).copied() == Some(b'<') {
                while c < bytes.len() && bytes[c] == b'<' {
                    c += 1;
                }
                continue;
            }
            let start = c + 2;
            let win_end = floor_boundary(instruction, c.saturating_add(130));
            let window = instruction.get(start..win_end).unwrap_or("");
            if let Some(hm) = re_captures(&DOCKER_HEREDOC_HEAD_RE, window)
                && let Some(full) = hm.get(0)
            {
                let delim = hm
                    .get(2)
                    .or_else(|| hm.get(3))
                    .or_else(|| hm.get(4))
                    .map(|m| m.as_str())
                    .filter(|s| !s.is_empty());
                // Manual lookahead equivalent to `(?=\s|$|;|&|\||>|<|\))` without consuming.
                let tail_ok = window
                    .get(full.end()..)
                    .and_then(|s| s.chars().next())
                    .is_none_or(|nc| {
                        is_js_whitespace(nc) || matches!(nc, ';' | '&' | '|' | '>' | '<' | ')')
                    });
                if let Some(d) = delim
                    && tail_ok
                {
                    let indented = hm.get(1).is_some_and(|m| m.as_str() == "-");
                    delims.push(HeredocDelim {
                        delim: d.to_string(),
                        indented,
                    });
                    c += 2 + full.end();
                    continue;
                }
            }
        }
        c += if ch < 0x80 {
            1
        } else {
            next_char_len(instruction, c)
        };
    }

    delims
}

pub fn extract_dockerfile_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut stage_indices: Vec<usize> = Vec::new();
    let mut escape_char = b'\\';

    // Check optional Dockerfile parser directive `# escape=\` or `# escape=\`` at top of file.
    for line in lines.iter().take(5) {
        let trimmed = js_trim(line);
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with('#') {
            break;
        }
        if let Some(esc_match) = re_captures(&DOCKER_ESCAPE_RE, trimmed)
            && let Some(&b) = esc_match.get(1).and_then(|m| m.as_str().as_bytes().first())
        {
            escape_char = b;
            break;
        }
    }

    let mut i = 0usize;
    let mut has_active_stage = false;

    while i < lines.len() {
        let trimmed = js_trim(&lines[i]);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }

        let start_idx = i;
        let mut parts: Vec<String> = Vec::new();
        let mut end_idx = i;

        while end_idx < lines.len() {
            let cur = &lines[end_idx];
            let cur_trim = js_trim(cur);
            if end_idx > start_idx && cur_trim.starts_with('#') {
                end_idx += 1;
                continue;
            }
            let rtrimmed = js_trim_end(cur);
            let rbytes = rtrimmed.as_bytes();
            let has_cont = !rbytes.is_empty()
                && rbytes.last().copied() == Some(escape_char)
                && (rbytes.len() < 2 || rbytes.get(rbytes.len() - 2).copied() != Some(escape_char));
            let clean_part = if has_cont {
                js_trim(rtrimmed.get(..rtrimmed.len() - 1).unwrap_or(""))
            } else {
                cur_trim
            };
            if !clean_part.is_empty() {
                parts.push(clean_part.to_string());
            }

            if has_cont {
                end_idx += 1;
                continue;
            }
            break;
        }

        let raw_joined = parts.join(" ");
        let joined_owned = WS_RUN_RE.as_ref().map_or_else(
            || raw_joined.clone(),
            |re| re.replace_all(&raw_joined, " ").into_owned(),
        );
        let joined = js_trim(&joined_owned);

        let heredoc_delims = find_dockerfile_heredoc_delims(joined);
        for hd in heredoc_delims {
            end_idx += 1;
            while end_idx < lines.len() {
                let hd_line = if hd.indented {
                    js_trim(&lines[end_idx])
                } else {
                    js_trim_end(&lines[end_idx])
                };
                if hd_line == hd.delim {
                    break;
                }
                end_idx += 1;
            }
        }

        if let Some(instr_match) = re_captures(&DOCKER_INSTR_RE, joined)
            && let (Some(kw_m), Some(rest_m)) = (instr_match.get(1), instr_match.get(2))
        {
            let kw = kw_m.as_str().to_ascii_uppercase();
            let mut rest = js_trim(rest_m.as_str());

            if kw == "FROM" {
                while rest.starts_with("--") {
                    let Some(sp) = rest.find(is_js_whitespace) else {
                        break;
                    };
                    rest = js_trim_start(rest.get(sp..).unwrap_or(""));
                }
                let from_match = re_captures(&DOCKER_FROM_RE, rest);
                let image = from_match
                    .as_ref()
                    .and_then(|c| c.get(1))
                    .map_or(rest, |m| m.as_str());
                let alias = from_match
                    .as_ref()
                    .and_then(|c| c.get(2))
                    .map(|m| m.as_str())
                    .filter(|s| !s.is_empty());
                let stage_name = match alias {
                    Some(a) => format!("{image} AS {a}"),
                    None => image.to_string(),
                };
                let sym_idx = symbols.len();
                symbols.push(SymbolEntry {
                    kind: "stage".to_string(),
                    name: slice_safe_chars(&stage_name, 64).to_string(),
                    start_line: start_idx + 1,
                    end_line: lines.len().min(end_idx + 1),
                    depth: 0,
                    detail: None,
                });
                stage_indices.push(sym_idx);
                has_active_stage = true;
            } else if kw == "ARG" {
                let arg_names: Vec<&str> = rest
                    .split(is_js_whitespace)
                    .filter(|tok| !tok.is_empty())
                    .map(|tok| js_trim(tok.split('=').next().unwrap_or("")))
                    .filter(|n| re_is_match(&IDENT_RE, n))
                    .collect();
                let label = if arg_names.is_empty() {
                    slice_safe_chars(rest, 48).to_string()
                } else {
                    arg_names.join(", ")
                };
                if !label.is_empty() {
                    symbols.push(SymbolEntry {
                        kind: "arg".to_string(),
                        name: label,
                        start_line: start_idx + 1,
                        end_line: lines.len().min(end_idx + 1),
                        depth: usize::from(has_active_stage),
                        detail: None,
                    });
                }
            } else if kw == "ENTRYPOINT" || kw == "CMD" {
                symbols.push(SymbolEntry {
                    kind: kw.to_ascii_lowercase(),
                    name: slice_safe_chars(rest, 60).to_string(),
                    start_line: start_idx + 1,
                    end_line: lines.len().min(end_idx + 1),
                    depth: usize::from(has_active_stage),
                    detail: None,
                });
            }
        }

        i = (start_idx + 1).max(end_idx + 1);
    }

    for (idx, &sym_idx) in stage_indices.iter().enumerate() {
        let Some(start_line) = symbols.get(sym_idx).map(|s| s.start_line) else {
            continue;
        };
        let mut bound = stage_indices
            .get(idx + 1)
            .and_then(|&next_idx| symbols.get(next_idx))
            .map_or(lines.len(), |next| next.start_line.saturating_sub(1));
        while bound > start_line {
            let line_trim = lines.get(bound - 1).map_or("", |l| js_trim(l));
            if !line_trim.is_empty() && !line_trim.starts_with('#') {
                break;
            }
            bound -= 1;
        }
        if let Some(stage) = symbols.get_mut(sym_idx) {
            stage.end_line = start_line.max(bound);
        }
    }

    symbols
}

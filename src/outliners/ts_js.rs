//! TypeScript and JavaScript symbol outliner (`src/tools/outliners/ts-js.ts`).

use std::sync::LazyLock;

use regex::Regex;

use crate::utils::utf16::{ceil_boundary, is_js_whitespace, js_trim, slice_safe_chars};

use super::brace_scanner::{find_brace_block_end, find_brace_block_end_from, scan_braces_on_line};
use super::types::{BraceLang, ScanState, SymbolEntry};

static TYPE_HEADER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:export\s+)?(?:declare\s+)?type\s+([A-Za-z_$][A-Za-z0-9_$]*)").ok()
});
static TYPE_CONT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[ \t]+(?:[|&?:]|[A-Za-z0-9_]+\s*\?*:|\})").ok());
static CONST_ASSIGN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)(?-u:\b)").ok()
});
static CJS_MODULE_EXPORTS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^module\.exports\s*=(?:[^=>]|$)").ok());
static CJS_NAMED_EXPORT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:module\.)?exports\.([A-Za-z_$][A-Za-z0-9_$]*)\s*=(?:[^=>]|$)").ok()
});
static NAMESPACE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:export\s+)?(?:declare\s+)?namespace\s+([A-Za-z_$][A-Za-z0-9_$.]*)").ok()
});
static DECLARE_MODULE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"^(?:export\s+)?(?:declare\s+)?module\s+(?:['"]([^'"]+)['"]|([A-Za-z_$][A-Za-z0-9_$.]*))"#,
    )
    .ok()
});
static TS_COMPONENT_WRAPPER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:(?:React\s*\.\s*)?(?:memo|forwardRef|lazy)|defineComponent|defineAsyncComponent|observer)(?-u:\b)",
    )
    .ok()
});
static TS_STATE_CONFIG_WRAPPER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:(?:React\s*\.\s*)?createContext|defineStore|createStore|defineConfig|createSlice|createAsyncThunk)(?-u:\b)",
    )
    .ok()
});
static CLASS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:export\s+(?:default\s+)?)?(?:declare\s+)?(?:abstract\s+)?class\s+([A-Za-z_$][A-Za-z0-9_$]*)",
    )
    .ok()
});
static INTERFACE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:export\s+)?(?:declare\s+)?interface\s+([A-Za-z_$][A-Za-z0-9_$]*)").ok()
});
static ENUM_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:export\s+)?(?:declare\s+)?(?:const\s+)?enum\s+([A-Za-z_$][A-Za-z0-9_$]*)").ok()
});
static FUNC_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:export\s+(?:default\s+)?)?(?:declare\s+)?(?:async\s+)?function\*?\s+([A-Za-z_$][A-Za-z0-9_$]*)",
    )
    .ok()
});
static CLASS_MEMBER_START_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^([ \t]{1,6})(?:(?:public|private|protected|static|readonly|override|abstract|async|get|set)\s+)*(\*\s*)?(#?[A-Za-z_$][A-Za-z0-9_$]*|\[[^\]\r\n]+\])",
    )
    .ok()
});
static ROUTE_REGISTER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"^[ \t]{0,6}(?:app|router|server|fastify)\.(get|post|put|patch|delete|all|route)\s*(?:<[^>]*>)?\s*\(\s*['"`]([^'"`]+)['"`]"#,
    )
    .ok()
});
static TEST_SUITE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"^(?:describe|suite)(?:\.(?:only|skip))?\s*\(\s*['"`]([^'"`]+)['"`]"#).ok()
});
static TEST_CASE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"^[ \t]{0,4}(?:it|test)(?:\.(?:only|skip))?\s*\(\s*['"`]([^'"`]+)['"`]"#).ok()
});
// Lookahead `/^\*\s+(?![#A-Za-z_$][\w$]*\s*(?:<|\())/` split into positive + negative check.
static JSDOC_STAR_SPACE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^\*\s+").ok());
static JSDOC_STAR_GEN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\*\s+(?:[#A-Za-z_$][A-Za-z0-9_$]*|\[[^\]\r\n]+\])\s*(?:<|\()").ok()
});
static EXPORT_DEFAULT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^export\s+default\s+").ok());
static DEFAULT_FUNC_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:async\s+)?function\*?\s*(?:[A-Za-z_$][A-Za-z0-9_$]*\s*)?(?:<|\()").ok()
});
static DEFAULT_CLASS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:abstract\s+)?class(?-u:\b)").ok());
static ANY_CALL_WRAP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z_$][A-Za-z0-9_$.]*)").ok());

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
fn skip_ws_from(text: &str, start_col: usize) -> usize {
    let mut col = ceil_boundary(text, start_col.min(text.len()));
    while let Some((ch, len)) = next_char_at(text, col) {
        if !is_js_whitespace(ch) {
            break;
        }
        col += len;
    }
    col
}

#[inline]
fn advance_escape(text: &str, backslash_idx: usize) -> usize {
    let after = backslash_idx + 1;
    match next_char_at(text, after) {
        Some((_, len)) => after + len,
        None => text.len(),
    }
}

#[inline]
fn is_ident_lead(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

#[inline]
fn is_ident_part(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

#[inline]
fn is_control_keyword(word: &str) -> bool {
    matches!(
        word,
        "if" | "for"
            | "while"
            | "switch"
            | "catch"
            | "else"
            | "try"
            | "return"
            | "new"
            | "throw"
            | "await"
            | "super"
            | "typeof"
            | "delete"
    )
}

#[inline]
fn delta_isize(open: usize, close: usize) -> isize {
    isize::try_from(open)
        .unwrap_or(isize::MAX)
        .saturating_sub(isize::try_from(close).unwrap_or(isize::MAX))
}

fn skip_balanced_type_params(
    lines: &[String],
    start_line_idx: usize,
    start_col: usize,
    max_lines: usize,
) -> Option<(usize, usize)> {
    let first_line = lines.get(start_line_idx).map_or("", String::as_str);
    let i = skip_ws_from(first_line, start_col);
    if first_line.as_bytes().get(i) != Some(&b'<') {
        return Some((start_line_idx, i));
    }
    if lines.is_empty() {
        return None;
    }

    let mut angle_depth: isize = 0;
    let mut paren_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut quote: Option<char> = None;
    let mut in_block_comment = false;
    let limit_line = (lines.len() - 1).min(start_line_idx.saturating_add(max_lines));

    for ln in start_line_idx..=limit_line {
        let text = lines.get(ln).map_or("", String::as_str);
        let bytes = text.as_bytes();
        let mut c = if ln == start_line_idx { i } else { 0 };
        while c < bytes.len() {
            let Some((ch, ch_len)) = next_char_at(text, c) else {
                break;
            };
            let prev = if c > 0 {
                bytes.get(c - 1).copied()
            } else {
                None
            };
            let next = bytes.get(c + ch_len).copied();
            if in_block_comment {
                if ch == '*' && next == Some(b'/') {
                    in_block_comment = false;
                    c += 2;
                } else {
                    c += ch_len;
                }
                continue;
            }
            if let Some(q) = quote {
                if ch == '\\' {
                    c = advance_escape(text, c);
                    continue;
                }
                if ch == q {
                    quote = None;
                }
                c += ch_len;
                continue;
            }
            if matches!(ch, '\'' | '"' | '`') {
                quote = Some(ch);
                c += 1;
                continue;
            }
            if ch == '/' && next == Some(b'/') {
                break;
            }
            if ch == '/' && next == Some(b'*') {
                in_block_comment = true;
                c += 2;
                continue;
            }
            match ch {
                '(' => paren_depth += 1,
                ')' => paren_depth = paren_depth.saturating_sub(1),
                '{' => brace_depth += 1,
                '}' => brace_depth = brace_depth.saturating_sub(1),
                '<' => angle_depth += 1,
                '>' if prev != Some(b'=') => {
                    angle_depth -= 1;
                    if angle_depth == 0 && paren_depth == 0 && brace_depth == 0 {
                        return Some((ln, c + 1));
                    }
                }
                _ => {}
            }
            c += ch_len;
        }
    }
    None
}

fn find_type_alias_equals_pos(lines: &[String], start_idx: usize) -> Option<(usize, usize)> {
    let first_line = lines.get(start_idx).map_or("", String::as_str);
    let head_match = TYPE_HEADER_RE.as_ref()?.find(first_line)?;
    let (ag_line, ag_col) = skip_balanced_type_params(lines, start_idx, head_match.end(), 16)?;
    if lines.is_empty() {
        return None;
    }

    let limit_line = (lines.len() - 1).min(ag_line.saturating_add(2));
    for ln in ag_line..=limit_line {
        let text = lines.get(ln).map_or("", String::as_str);
        let col = skip_ws_from(text, if ln == ag_line { ag_col } else { 0 });
        if col < text.len() {
            let bytes = text.as_bytes();
            if bytes.get(col) == Some(&b'=') && bytes.get(col + 1) != Some(&b'>') {
                return Some((ln, col));
            }
            return None;
        }
    }
    None
}

fn find_type_alias_end(lines: &[String], start_idx: usize) -> usize {
    if lines.is_empty() {
        return start_idx + 1;
    }
    let eq_pos = find_type_alias_equals_pos(lines, start_idx);
    let eq_line_idx = eq_pos.map_or(start_idx, |(ln, _)| ln);
    let eq_start_col = eq_pos.map_or(0, |(_, col)| col + 1);
    let eq_line = lines.get(eq_line_idx).map_or("", String::as_str);
    let rhs = eq_pos
        .and_then(|(_, col)| eq_line.get(col + 1..))
        .unwrap_or(eq_line);
    let mut state = ScanState::default();
    let first_scan = scan_braces_on_line(rhs, &mut state, BraceLang::Js, false, false);
    if first_scan.open > first_scan.close {
        // AR-36: scan from after `=` so a closing `}` from a multiline generic constraint
        // on the same line (e.g. `}> = {`) never cancels the RHS opening `{`.
        return find_brace_block_end_from(lines, eq_line_idx, eq_start_col, BraceLang::Js);
    }
    if first_scan.ends_with_semi && first_scan.open_paren <= first_scan.close_paren {
        return eq_line_idx + 1;
    }

    // Handle multiline union/intersection/mapped types without braces (including semi: false style).
    let mut end_idx = eq_line_idx;
    let mut paren_bal = delta_isize(first_scan.open_paren, first_scan.close_paren);
    let mut prev_last = first_scan.last_code_char;
    let max_scan = (lines.len() - 1).min(start_idx.saturating_add(40));
    while end_idx < max_scan {
        let next_line = lines.get(end_idx + 1).map_or("", String::as_str);
        if js_trim(next_line).is_empty() {
            break;
        }
        let is_continuation = paren_bal > 0
            || matches!(prev_last, Some('=' | '|' | '&' | '?' | ':'))
            || TYPE_CONT_RE
                .as_ref()
                .is_some_and(|re| re.is_match(next_line));
        if !is_continuation {
            break;
        }
        end_idx += 1;
        let scan = scan_braces_on_line(next_line, &mut state, BraceLang::Js, false, false);
        if scan.open > scan.close {
            return find_brace_block_end(lines, end_idx, BraceLang::Js);
        }
        paren_bal = paren_bal.saturating_add(delta_isize(scan.open_paren, scan.close_paren));
        prev_last = scan.last_code_char;
        if scan.ends_with_semi && paren_bal <= 0 {
            break;
        }
    }
    end_idx + 1
}

fn find_paren_call_end(lines: &[String], start_idx: usize) -> usize {
    let mut state = ScanState::default();
    let mut seen_paren = false;
    let max_scan = lines.len().min(start_idx.saturating_add(2000));
    for (offset, line) in lines
        .get(start_idx..max_scan)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let i = start_idx + offset;
        let scan = scan_braces_on_line(line, &mut state, BraceLang::Js, false, false);
        if scan.open_paren > 0 {
            seen_paren = true;
        }
        if seen_paren && state.paren_depth == 0 {
            return i + 1;
        }
    }
    start_idx + 1
}

fn find_js_balanced_expr_end(lines: &[String], from_line_idx: usize, from_col: usize) -> usize {
    let mut state = ScanState::default();
    let mut brace_depth: isize = 0;
    let mut paren_depth: isize = 0;
    let mut bracket_depth: isize = 0;
    let mut seen_open = false;
    let max_scan = lines.len().min(from_line_idx.saturating_add(2000));

    for (offset, line) in lines
        .get(from_line_idx..max_scan)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let i = from_line_idx + offset;
        let slice = if i == from_line_idx {
            let col = ceil_boundary(line, from_col.min(line.len()));
            line.get(col..).unwrap_or("")
        } else {
            line.as_str()
        };
        let scan = scan_braces_on_line(slice, &mut state, BraceLang::Js, false, false);
        if scan.open > 0 || scan.open_paren > 0 || scan.open_bracket > 0 {
            seen_open = true;
        }
        brace_depth = brace_depth.saturating_add(delta_isize(scan.open, scan.close));
        paren_depth = paren_depth.saturating_add(delta_isize(scan.open_paren, scan.close_paren));
        bracket_depth =
            bracket_depth.saturating_add(delta_isize(scan.open_bracket, scan.close_bracket));
        if seen_open
            && brace_depth <= 0
            && paren_depth <= 0
            && bracket_depth <= 0
            && !state.in_block_comment
            && !state.in_backtick
            && state.template_expr_stack.is_empty()
        {
            return i + 1;
        }
    }

    if seen_open {
        lines.len().min(max_scan)
    } else {
        from_line_idx + 1
    }
}

/// Find the assignment `=` on a `const`/`let`/`var` line, skipping any `: Type`
/// annotation (including function-type arrows like `(r: Req) => Promise<void>`).
fn find_assign_eq_from(line: &str, start_col: usize) -> Option<usize> {
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;
    let mut quote: Option<char> = None;
    let bytes = line.as_bytes();
    let mut k = start_col;
    while k < bytes.len() {
        let Some((ch, ch_len)) = next_char_at(line, k) else {
            break;
        };
        let prev = if k > 0 {
            bytes.get(k - 1).copied()
        } else {
            None
        };
        if let Some(q) = quote {
            if ch == '\\' {
                k = advance_escape(line, k);
                continue;
            }
            if ch == q {
                quote = None;
            }
            k += ch_len;
            continue;
        }
        if matches!(ch, '\'' | '"' | '`') {
            quote = Some(ch);
            k += 1;
            continue;
        }
        if ch == '/' && bytes.get(k + 1) == Some(&b'/') {
            break;
        }
        match ch {
            '(' => paren += 1,
            ')' => paren = paren.saturating_sub(1),
            '{' => brace += 1,
            '}' => brace = brace.saturating_sub(1),
            '[' => bracket += 1,
            ']' => bracket = bracket.saturating_sub(1),
            '<' => angle += 1,
            '>' if prev != Some(b'=') && angle > 0 => angle -= 1,
            '=' if prev != Some(b'=')
                && prev != Some(b'!')
                && bytes.get(k + 1) != Some(&b'=')
                && bytes.get(k + 1) != Some(&b'>')
                && angle == 0
                && paren == 0
                && brace == 0
                && bracket == 0 =>
            {
                return Some(k);
            }
            _ => {}
        }
        k += ch_len;
    }
    None
}

fn find_const_assign_eq(line: &str) -> Option<(String, usize)> {
    let m = CONST_ASSIGN_RE.as_ref()?.captures(line)?;
    let full = m.get(0)?;
    let name = m.get(1)?.as_str();
    let eq_col = find_assign_eq_from(line, full.end())?;
    Some((name.to_owned(), eq_col))
}

fn match_wrapper_call_end(
    lines: &[String],
    line_idx: usize,
    col_after_wrapper: usize,
) -> Option<usize> {
    let (ag_line, ag_col) = skip_balanced_type_params(lines, line_idx, col_after_wrapper, 8)?;
    if lines.is_empty() {
        return None;
    }
    let limit = (lines.len() - 1).min(ag_line.saturating_add(2));
    for ln in ag_line..=limit {
        let text = lines.get(ln).map_or("", String::as_str);
        let c = skip_ws_from(text, if ln == ag_line { ag_col } else { 0 });
        if c < text.len() {
            return if text.as_bytes().get(c) == Some(&b'(') {
                Some(find_js_balanced_expr_end(lines, ln, c))
            } else {
                None
            };
        }
    }
    None
}

/// Starting at `(rhs_line_idx, rhs_col)` (the first non-ws token of a JS/TS expression),
/// check whether it is an arrow function (including `async`, generic `<T ... extends>`,
/// multi-line parameter lists, and return type annotations). If so, return the
/// `(arrow_line_idx, col_after_arrow)` immediately after the `=>` token.
fn match_arrow_expr_rhs(
    lines: &[String],
    rhs_line_idx: usize,
    rhs_col: usize,
    max_lookahead: usize,
) -> Option<(usize, usize)> {
    let first_line = lines.get(rhs_line_idx)?.as_str();
    let mut cur_line = rhs_line_idx;
    let mut cur_col = skip_ws_from(first_line, rhs_col);

    // Optional `async` keyword followed by whitespace, `<`, or `(`.
    // `async => ...` is a non-async arrow whose parameter is named `async`, not a modifier.
    let slice = lines.get(cur_line)?.get(cur_col..).unwrap_or("");
    if let Some(after_async) = slice.strip_prefix("async")
        && after_async
            .as_bytes()
            .first()
            .copied()
            .is_some_and(|b| b.is_ascii_whitespace() || b == b'<' || b == b'(')
        && !after_async
            .as_bytes()
            .get(skip_ws_from(after_async, 0)..)
            .is_some_and(|rest| rest.starts_with(b"=>"))
    {
        cur_col = skip_ws_from(lines.get(cur_line)?.as_str(), cur_col + 5);
    }

    // Optional generic type parameters `<T, U extends Foo>` before `(`.
    let after_gen_line_text = lines.get(cur_line)?.as_str();
    if after_gen_line_text.as_bytes().get(cur_col) == Some(&b'<') {
        let (gl, gc) = skip_balanced_type_params(lines, cur_line, cur_col, 10)?;
        cur_line = gl;
        cur_col = skip_ws_from(lines.get(cur_line)?.as_str(), gc);
        if cur_col >= lines.get(cur_line)?.len() && cur_line + 1 < lines.len() {
            cur_line += 1;
            cur_col = skip_ws_from(lines.get(cur_line)?.as_str(), 0);
        }
        // Generic arrow MUST be followed by `(`.
        if lines.get(cur_line)?.as_bytes().get(cur_col) != Some(&b'(') {
            return None;
        }
    }

    let line_bytes = lines.get(cur_line)?.as_bytes();
    let lead = *line_bytes.get(cur_col)?;

    // Single-identifier arrow: `x => ...`
    if is_ident_lead(lead) {
        let mut p = cur_col + 1;
        while p < line_bytes.len() && is_ident_part(line_bytes[p]) {
            p += 1;
        }
        let ident = lines.get(cur_line)?.get(cur_col..p).unwrap_or("");
        if is_control_keyword(ident) || ident == "function" || ident == "class" {
            return None;
        }
        p = skip_ws_from(lines.get(cur_line)?.as_str(), p);
        if line_bytes.get(p..p + 2) == Some(b"=>") {
            return Some((cur_line, p + 2));
        }
        return None;
    }

    if lead != b'(' {
        return None;
    }

    // Scan balanced `(...)` params, optional `: ReturnType`, until top-level `=>`.
    let limit = lines.len().min(cur_line.saturating_add(max_lookahead));
    let mut paren_depth = 0usize;
    let mut closed_params = false;
    let mut angle_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut quote: Option<char> = None;
    let mut in_block_comment = false;
    let mut in_return_type = false;

    for (offset, text) in lines.get(cur_line..limit).unwrap_or(&[]).iter().enumerate() {
        let ln = cur_line + offset;
        let bytes = text.as_bytes();
        let mut c = if offset == 0 { cur_col } else { 0 };
        while c < bytes.len() {
            let Some((ch, ch_len)) = next_char_at(text, c) else {
                break;
            };
            let next = bytes.get(c + ch_len).copied();
            let prev = if c > 0 {
                bytes.get(c - 1).copied()
            } else {
                None
            };
            if in_block_comment {
                if ch == '*' && next == Some(b'/') {
                    in_block_comment = false;
                    c += 2;
                } else {
                    c += ch_len;
                }
                continue;
            }
            if let Some(q) = quote {
                if ch == '\\' {
                    c = advance_escape(text, c);
                    continue;
                }
                if ch == q {
                    quote = None;
                }
                c += ch_len;
                continue;
            }
            if matches!(ch, '\'' | '"' | '`') {
                quote = Some(ch);
                c += 1;
                continue;
            }
            if ch == '/' && next == Some(b'/') {
                break;
            }
            if ch == '/' && next == Some(b'*') {
                in_block_comment = true;
                c += 2;
                continue;
            }

            if !closed_params {
                match ch {
                    '(' => paren_depth += 1,
                    ')' => {
                        paren_depth = paren_depth.saturating_sub(1);
                        if paren_depth == 0 {
                            closed_params = true;
                        }
                    }
                    _ => {}
                }
                c += ch_len;
                continue;
            }

            // After parameter list closed: only whitespace, a TypeScript return-type
            // annotation introduced by `:`, or `=>` itself can continue this arrow header.
            // Anything else (e.g. the next class field/declaration) ends the probe.
            if !in_return_type {
                if ch == '='
                    && next == Some(b'>')
                    && paren_depth == 0
                    && brace_depth == 0
                    && bracket_depth == 0
                    && angle_depth == 0
                {
                    return Some((ln, c + 2));
                }
                if ch == ':'
                    && paren_depth == 0
                    && brace_depth == 0
                    && bracket_depth == 0
                    && angle_depth == 0
                {
                    in_return_type = true;
                    c += ch_len;
                    continue;
                }
                if is_js_whitespace(ch) {
                    c += ch_len;
                } else {
                    return None;
                }
                continue;
            }

            // Inside a TypeScript return-type annotation: allow tokens until a top-level `=>`.
            if ch == '='
                && next == Some(b'>')
                && paren_depth == 0
                && brace_depth == 0
                && bracket_depth == 0
                && angle_depth == 0
            {
                return Some((ln, c + 2));
            }
            match ch {
                '(' => paren_depth += 1,
                ')' => paren_depth = paren_depth.saturating_sub(1),
                '{' => brace_depth += 1,
                '}' => brace_depth = brace_depth.saturating_sub(1),
                '[' => bracket_depth += 1,
                ']' => bracket_depth = bracket_depth.saturating_sub(1),
                '<' => angle_depth += 1,
                '>' if prev != Some(b'=') && angle_depth > 0 => angle_depth -= 1,
                ';' if paren_depth == 0
                    && brace_depth == 0
                    && bracket_depth == 0
                    && angle_depth == 0 =>
                {
                    return None;
                }
                _ => {}
            }
            c += ch_len;
        }
    }
    None
}

/// Find the 1-based end line of an arrow function given the position immediately
/// after `=>`. Handles block bodies (`=> { ... }`), parenthesized/array expression
/// bodies (`=> (\n...\n)`), and `semi: false` bare expression bodies (`=> x * 2`)
/// without scanning into a subsequent declaration.
fn find_arrow_body_end(lines: &[String], arrow_line_idx: usize, col_after_arrow: usize) -> usize {
    let mut body_line = arrow_line_idx;
    let mut body_col = skip_ws_from(
        lines.get(body_line).map_or("", String::as_str),
        col_after_arrow,
    );
    let line_tail = lines
        .get(body_line)
        .and_then(|l| l.get(body_col..))
        .unwrap_or("");
    if (line_tail.is_empty() || line_tail.starts_with("//")) && body_line + 1 < lines.len() {
        body_line += 1;
        body_col = skip_ws_from(lines.get(body_line).map_or("", String::as_str), 0);
    }

    let first_byte = lines
        .get(body_line)
        .and_then(|l| l.as_bytes().get(body_col))
        .copied();
    match first_byte {
        Some(b'{') => find_brace_block_end_from(lines, body_line, body_col, BraceLang::Js),
        Some(b'(' | b'[') => find_js_balanced_expr_end(lines, body_line, body_col),
        _ => {
            // Bare expression body (possibly multiline via binary/ternary/chain or template literal).
            let mut state = ScanState::default();
            let mut brace_depth: isize = 0;
            let mut paren_depth: isize = 0;
            let mut bracket_depth: isize = 0;
            let max_scan = lines.len().min(body_line.saturating_add(40));

            for (offset, line) in lines
                .get(body_line..max_scan)
                .unwrap_or(&[])
                .iter()
                .enumerate()
            {
                let i = body_line + offset;
                let slice = if offset == 0 {
                    let col = ceil_boundary(line, body_col.min(line.len()));
                    line.get(col..).unwrap_or("")
                } else {
                    line.as_str()
                };
                let scan = scan_braces_on_line(slice, &mut state, BraceLang::Js, false, false);
                brace_depth = brace_depth.saturating_add(delta_isize(scan.open, scan.close));
                paren_depth =
                    paren_depth.saturating_add(delta_isize(scan.open_paren, scan.close_paren));
                bracket_depth = bracket_depth
                    .saturating_add(delta_isize(scan.open_bracket, scan.close_bracket));

                let balanced = brace_depth <= 0
                    && paren_depth <= 0
                    && bracket_depth <= 0
                    && !state.in_block_comment
                    && !state.in_backtick
                    && state.template_expr_stack.is_empty();
                if balanced {
                    if scan.ends_with_semi {
                        return i + 1;
                    }
                    let trailing_cont = matches!(
                        scan.last_code_char,
                        Some('+' | '-' | '*' | '/' | '?' | ':' | '&' | '|' | '.' | ',' | '=')
                    );
                    let next_starts_cont = lines.get(i + 1).is_some_and(|nl| {
                        let nt = js_trim(nl);
                        (nl.starts_with(' ') || nl.starts_with('\t'))
                            && (nt.starts_with('.')
                                || nt.starts_with("?.")
                                || nt.starts_with('?')
                                || nt.starts_with(':')
                                || nt.starts_with("&&")
                                || nt.starts_with("||")
                                || nt.starts_with("??"))
                    });
                    if !trailing_cont && !next_starts_cont {
                        return i + 1;
                    }
                }
            }
            body_line + 1
        }
    }
}

/// Check whether a class method header starting at `start_idx` (after any generic params)
/// has a `{` body within `max_lookahead` lines, stopping early on `semi: false` overload
/// signatures so they never scan into the following implementation's `{` (AR-62).
fn class_method_has_body(
    lines: &[String],
    start_idx: usize,
    start_col: usize,
    max_lookahead: usize,
) -> Option<(usize, usize)> {
    let mut seen_paren = false;
    let mut paren_depth: isize = 0;
    let mut bracket_depth: isize = 0;
    let mut angle_depth: isize = 0;
    let mut type_brace_depth: isize = 0;
    let mut in_return_type = false;
    let mut prev_sig: Option<char> = None;
    let mut prev_was_arrow = false;
    let mut block_comment_depth = 0usize;
    let mut prev_line_continues = true;
    let end = lines.len().min(start_idx.saturating_add(max_lookahead));

    for (offset, line) in lines.get(start_idx..end).unwrap_or(&[]).iter().enumerate() {
        let trimmed = js_trim(line);
        if offset > 0
            && seen_paren
            && paren_depth <= 0
            && bracket_depth <= 0
            && angle_depth <= 0
            && type_brace_depth <= 0
        {
            if trimmed.is_empty() {
                return None;
            }
            let starts_continuation = trimmed.starts_with('{')
                || trimmed.starts_with('|')
                || trimmed.starts_with('&')
                || trimmed.starts_with(':')
                || trimmed.starts_with("=>");
            if !prev_line_continues && !starts_continuation {
                // Previous line ended a complete `semi: false` overload/abstract signature.
                return None;
            }
        }

        let bytes = line.as_bytes();
        let mut i = if offset == 0 {
            start_col.min(bytes.len())
        } else {
            0usize
        };
        let mut quote: Option<u8> = None;
        let mut escape = false;
        let mut last_code_on_line: Option<char> = None;

        while i < bytes.len() {
            let b = bytes[i];
            if block_comment_depth > 0 {
                if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    block_comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if escape {
                escape = false;
                i += 1;
                continue;
            }
            if let Some(q) = quote {
                if b == b'\\' {
                    escape = true;
                } else if b == q {
                    quote = None;
                    let completed = char::from(q);
                    prev_sig = Some(completed);
                    prev_was_arrow = false;
                    last_code_on_line = Some(completed);
                }
                i += 1;
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                break;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_comment_depth += 1;
                i += 2;
                continue;
            }
            if matches!(b, b'\'' | b'"' | b'`') {
                quote = Some(b);
                i += 1;
                continue;
            }
            let Some((ch, ch_len)) = next_char_at(line, i) else {
                break;
            };
            let prev = if i > 0 {
                bytes.get(i - 1).copied()
            } else {
                None
            };
            if !is_js_whitespace(ch) {
                last_code_on_line = Some(ch);
            }

            if type_brace_depth > 0 {
                if ch == '{' {
                    type_brace_depth += 1;
                } else if ch == '}' {
                    type_brace_depth -= 1;
                    if type_brace_depth == 0 {
                        prev_sig = Some('}');
                        prev_was_arrow = false;
                    }
                }
                i += ch_len;
                continue;
            }

            if !seen_paren {
                if angle_depth > 0 {
                    if ch == '<' {
                        angle_depth += 1;
                    } else if ch == '>' && prev != Some(b'=') {
                        angle_depth -= 1;
                    }
                    i += ch_len;
                    continue;
                }
                match ch {
                    '(' => {
                        seen_paren = true;
                        paren_depth = 1;
                    }
                    '<' => angle_depth += 1,
                    '>' if prev != Some(b'=') && angle_depth > 0 => {
                        angle_depth -= 1;
                    }
                    _ => {}
                }
                i += ch_len;
                continue;
            }

            if paren_depth > 0 {
                match ch {
                    '(' => paren_depth += 1,
                    ')' => paren_depth = paren_depth.saturating_sub(1),
                    _ => {}
                }
                i += ch_len;
                continue;
            }

            if !in_return_type {
                if ch == ':' {
                    in_return_type = true;
                    prev_sig = Some(':');
                    prev_was_arrow = false;
                } else if ch == '{' {
                    return Some((start_idx + offset, i));
                } else if ch == ';' {
                    return None;
                } else if !is_js_whitespace(ch) {
                    prev_sig = Some(ch);
                }
                i += ch_len;
                continue;
            }

            // Inside a TypeScript return-type annotation.
            if bracket_depth > 0 || angle_depth > 0 || paren_depth > 0 {
                if ch == '{' {
                    type_brace_depth = 1;
                } else if ch == '(' {
                    paren_depth += 1;
                } else if ch == ')' {
                    paren_depth = paren_depth.saturating_sub(1);
                } else if ch == '[' {
                    bracket_depth += 1;
                } else if ch == ']' {
                    bracket_depth = bracket_depth.saturating_sub(1);
                } else if ch == '<' {
                    angle_depth += 1;
                } else if ch == '>' && prev != Some(b'=') && angle_depth > 0 {
                    angle_depth -= 1;
                }
                if !is_js_whitespace(ch) {
                    prev_sig = Some(ch);
                    prev_was_arrow = false;
                }
                i += ch_len;
                continue;
            }

            if ch == '=' && bytes.get(i + 1) == Some(&b'>') {
                prev_sig = Some('>');
                prev_was_arrow = true;
                last_code_on_line = Some('>');
                i += 2;
                continue;
            }
            match ch {
                ';' => return None,
                '{' => {
                    let starts_type_literal = prev_was_arrow
                        || matches!(prev_sig, Some(':' | '|' | '&' | '<' | '(' | '[' | ','));
                    if starts_type_literal {
                        type_brace_depth = 1;
                        prev_sig = Some('{');
                        prev_was_arrow = false;
                    } else {
                        return Some((start_idx + offset, i));
                    }
                }
                '(' => {
                    paren_depth += 1;
                    prev_sig = Some('(');
                    prev_was_arrow = false;
                }
                '[' => {
                    bracket_depth += 1;
                    prev_sig = Some('[');
                    prev_was_arrow = false;
                }
                '<' => {
                    angle_depth += 1;
                    prev_sig = Some('<');
                    prev_was_arrow = false;
                }
                _ => {
                    if !is_js_whitespace(ch) {
                        prev_sig = Some(ch);
                        prev_was_arrow = false;
                    }
                }
            }
            i += ch_len;
        }

        prev_line_continues = matches!(
            last_code_on_line,
            Some(':' | '|' | '&' | ',' | '<' | '(' | '=' | '?')
        );
    }
    None
}

/// Classify a RHS expression starting at `(rhs_line_idx, rhs_col)` for `const`/`let`/`var`
/// or CJS `module.exports` / `exports.foo` assignments.
/// Returns `Some((kind, end_line))` when the RHS is a function, arrow, class, wrapper, or balanced literal.
fn classify_rhs_assignment(
    lines: &[String],
    rhs_line_idx: usize,
    rhs_col: usize,
    allow_literal_export: bool,
) -> Option<(&'static str, usize)> {
    let rhs_slice = lines
        .get(rhs_line_idx)
        .and_then(|l| l.get(rhs_col..))
        .unwrap_or("");

    // `function` / `async function` expression
    if DEFAULT_FUNC_RE
        .as_ref()
        .is_some_and(|re| re.is_match(rhs_slice))
    {
        return Some((
            "function",
            find_brace_block_end_from(lines, rhs_line_idx, rhs_col, BraceLang::Js),
        ));
    }

    // `class` expression
    if DEFAULT_CLASS_RE
        .as_ref()
        .is_some_and(|re| re.is_match(rhs_slice))
    {
        return Some((
            "class",
            find_brace_block_end_from(lines, rhs_line_idx, rhs_col, BraceLang::Js),
        ));
    }

    // Arrow function (including `async`, generic `<T ... extends>`, and multiline params)
    if let Some((arrow_line, after_arrow_col)) =
        match_arrow_expr_rhs(lines, rhs_line_idx, rhs_col, 14)
    {
        let end_line = find_arrow_body_end(lines, arrow_line, after_arrow_col);
        return Some(("function", end_line));
    }

    // Component / state / config wrappers (`React.memo(...)`, `defineStore(...)`, etc.)
    let comp_match = TS_COMPONENT_WRAPPER_RE
        .as_ref()
        .and_then(|re| re.find(rhs_slice));
    let wrapper_match = comp_match.or_else(|| {
        TS_STATE_CONFIG_WRAPPER_RE
            .as_ref()
            .and_then(|re| re.find(rhs_slice))
    });
    if let Some(wm) = wrapper_match
        && let Some(end_line) = match_wrapper_call_end(lines, rhs_line_idx, rhs_col + wm.end())
    {
        let kind = if comp_match.is_some() {
            "component"
        } else {
            "const"
        };
        return Some((kind, end_line));
    }

    if allow_literal_export {
        if rhs_slice.starts_with('{') || rhs_slice.starts_with('[') {
            return Some((
                "export",
                find_js_balanced_expr_end(lines, rhs_line_idx, rhs_col),
            ));
        }
        return Some(("export", rhs_line_idx + 1));
    }

    None
}

/// Extract TypeScript/JavaScript classes, interfaces, enums, types, namespaces,
/// modules, functions, arrows, CJS exports, component/state wrappers, default
/// exports, class methods, routes, and tests.
pub fn extract_ts_js_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols = Vec::new();
    let patterns: [(&LazyLock<Option<Regex>>, &str); 4] = [
        (&CLASS_RE, "class"),
        (&INTERFACE_RE, "interface"),
        (&ENUM_RE, "enum"),
        (&FUNC_RE, "function"),
    ];

    let mut current_class_end: Option<usize> = None;
    let mut current_class_indent: Option<usize> = None;
    let mut current_class_last_method_end: usize = 0;
    let mut current_fn_end: Option<usize> = None;
    let mut current_suite_end: Option<usize> = None;
    let mut comment_state = ScanState::default();

    for (i, line) in lines.iter().enumerate() {
        let was_in_comment = comment_state.in_block_comment;
        let was_in_backtick = comment_state.in_backtick;
        scan_braces_on_line(line, &mut comment_state, BraceLang::Js, false, false);
        if was_in_comment || was_in_backtick {
            continue;
        }

        let trimmed = js_trim(line);
        // Skip blank lines, comments, and orphan JSDoc `* ` / `*/` lines without
        // dropping bare generator class methods like `*items() { yield 1; }` or `* items() {`.
        let is_jsdoc_star = JSDOC_STAR_SPACE_RE
            .as_ref()
            .is_some_and(|re| re.is_match(trimmed))
            && !JSDOC_STAR_GEN_RE
                .as_ref()
                .is_some_and(|re| re.is_match(trimmed));
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with("/*")
            || trimmed == "*"
            || trimmed.starts_with("*/")
            || is_jsdoc_star
        {
            continue;
        }

        let mut matched_top = false;
        if !line.starts_with(' ') && !line.starts_with('\t') {
            for &(re_cell, kind) in &patterns {
                if let Some(m) = re_cell.as_ref().and_then(|re| re.captures(line))
                    && let Some(name_m) = m.get(1)
                {
                    let end_line = find_brace_block_end(lines, i, BraceLang::Js);
                    symbols.push(SymbolEntry {
                        kind: kind.to_owned(),
                        name: name_m.as_str().to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    if kind == "class" {
                        current_class_end = Some(end_line);
                        current_class_indent = None;
                        current_class_last_method_end = 0;
                    } else if kind == "function" && end_line.saturating_sub(i + 1) >= 40 {
                        current_fn_end = Some(end_line);
                    }
                    matched_top = true;
                    break;
                }
            }

            // `export namespace Auth {}` / `declare namespace Foo {}`
            if !matched_top
                && let Some(mn) = NAMESPACE_RE.as_ref().and_then(|re| re.captures(line))
                && let Some(name_m) = mn.get(1)
            {
                let end_line = find_brace_block_end(lines, i, BraceLang::Js);
                symbols.push(SymbolEntry {
                    kind: "namespace".to_owned(),
                    name: name_m.as_str().to_owned(),
                    start_line: i + 1,
                    end_line,
                    depth: 0,
                    detail: None,
                });
                matched_top = true;
            }

            // `declare module "..." {}` / `module Foo {}`
            if !matched_top
                && let Some(mm) = DECLARE_MODULE_RE.as_ref().and_then(|re| re.captures(line))
                && let Some(name_m) = mm.get(1).or_else(|| mm.get(2))
            {
                let end_line = find_brace_block_end(lines, i, BraceLang::Js);
                symbols.push(SymbolEntry {
                    kind: "module".to_owned(),
                    name: name_m.as_str().to_owned(),
                    start_line: i + 1,
                    end_line,
                    depth: 0,
                    detail: None,
                });
                matched_top = true;
            }

            if !matched_top
                && let Some(mtp) = TYPE_HEADER_RE.as_ref().and_then(|re| re.captures(line))
                && let Some(name_m) = mtp.get(1)
                && find_type_alias_equals_pos(lines, i).is_some()
            {
                let end_line = find_type_alias_end(lines, i);
                symbols.push(SymbolEntry {
                    kind: "type".to_owned(),
                    name: name_m.as_str().to_owned(),
                    start_line: i + 1,
                    end_line,
                    depth: 0,
                    detail: None,
                });
                matched_top = true;
            }

            // `const`/`let`/`var` assignments: functions, generic/typed arrows, multiline arrows,
            // and component/state wrappers — all routed through `find_const_assign_eq`.
            if !matched_top && let Some((assign_name, eq_col)) = find_const_assign_eq(line) {
                let mut rhs_line_idx = i;
                let mut rhs_col = skip_ws_from(line, eq_col + 1);
                if rhs_col >= line.len()
                    && let Some(next_l) = lines.get(i + 1)
                {
                    rhs_line_idx = i + 1;
                    rhs_col = skip_ws_from(next_l, 0);
                }
                if let Some((kind, end_line)) =
                    classify_rhs_assignment(lines, rhs_line_idx, rhs_col, false)
                {
                    symbols.push(SymbolEntry {
                        kind: kind.to_owned(),
                        name: assign_name,
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    if kind == "class" {
                        current_class_end = Some(end_line);
                        current_class_indent = None;
                        current_class_last_method_end = 0;
                    } else if end_line.saturating_sub(i + 1) >= 40 {
                        current_fn_end = Some(end_line);
                    }
                    matched_top = true;
                }
            }

            // CommonJS: `module.exports = ...`
            if !matched_top
                && let Some(me) = CJS_MODULE_EXPORTS_RE.as_ref().and_then(|re| re.find(line))
                && let Some(eq_col) = line.get(..me.end()).and_then(|s| s.rfind('='))
            {
                let mut rhs_line_idx = i;
                let mut rhs_col = skip_ws_from(line, eq_col + 1);
                if rhs_col >= line.len()
                    && let Some(next_l) = lines.get(i + 1)
                {
                    rhs_line_idx = i + 1;
                    rhs_col = skip_ws_from(next_l, 0);
                }
                if let Some((kind, end_line)) =
                    classify_rhs_assignment(lines, rhs_line_idx, rhs_col, true)
                {
                    symbols.push(SymbolEntry {
                        kind: kind.to_owned(),
                        name: "module.exports".to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    if kind == "class" {
                        current_class_end = Some(end_line);
                        current_class_indent = None;
                        current_class_last_method_end = 0;
                    }
                    matched_top = true;
                }
            }

            // CommonJS: `exports.foo = ...` / `module.exports.foo = ...`
            if !matched_top
                && let Some(ne) = CJS_NAMED_EXPORT_RE
                    .as_ref()
                    .and_then(|re| re.captures(line))
                && let (Some(full), Some(name_m)) = (ne.get(0), ne.get(1))
                && let Some(eq_col) = line.get(..full.end()).and_then(|s| s.rfind('='))
            {
                let mut rhs_line_idx = i;
                let mut rhs_col = skip_ws_from(line, eq_col + 1);
                if rhs_col >= line.len()
                    && let Some(next_l) = lines.get(i + 1)
                {
                    rhs_line_idx = i + 1;
                    rhs_col = skip_ws_from(next_l, 0);
                }
                if let Some((kind, end_line)) =
                    classify_rhs_assignment(lines, rhs_line_idx, rhs_col, true)
                {
                    symbols.push(SymbolEntry {
                        kind: kind.to_owned(),
                        name: name_m.as_str().to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    if kind == "class" {
                        current_class_end = Some(end_line);
                        current_class_indent = None;
                        current_class_last_method_end = 0;
                    }
                    matched_top = true;
                }
            }

            if !matched_top
                && let Some(prefix_match) = EXPORT_DEFAULT_RE.as_ref().and_then(|re| re.find(line))
            {
                let rest_col = prefix_match.end();
                let rest = line.get(rest_col..).unwrap_or("");
                if DEFAULT_FUNC_RE.as_ref().is_some_and(|re| re.is_match(rest)) {
                    let end_line = find_brace_block_end(lines, i, BraceLang::Js);
                    symbols.push(SymbolEntry {
                        kind: "function".to_owned(),
                        name: "default".to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    matched_top = true;
                } else if DEFAULT_CLASS_RE
                    .as_ref()
                    .is_some_and(|re| re.is_match(rest))
                {
                    let end_line = find_brace_block_end(lines, i, BraceLang::Js);
                    symbols.push(SymbolEntry {
                        kind: "class".to_owned(),
                        name: "default".to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    current_class_end = Some(end_line);
                    current_class_indent = None;
                    current_class_last_method_end = 0;
                    matched_top = true;
                } else if let Some((arrow_line, after_arrow_col)) =
                    match_arrow_expr_rhs(lines, i, rest_col, 14)
                {
                    let end_line = find_arrow_body_end(lines, arrow_line, after_arrow_col);
                    symbols.push(SymbolEntry {
                        kind: "function".to_owned(),
                        name: "default".to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    matched_top = true;
                } else if rest.starts_with('{') || rest.starts_with('[') {
                    let end_line = find_js_balanced_expr_end(lines, i, rest_col);
                    symbols.push(SymbolEntry {
                        kind: "export".to_owned(),
                        name: "default".to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    matched_top = true;
                } else if let Some(comp_wrap) = TS_COMPONENT_WRAPPER_RE
                    .as_ref()
                    .and_then(|re| re.find(rest))
                {
                    if let Some(end_line) =
                        match_wrapper_call_end(lines, i, rest_col + comp_wrap.end())
                    {
                        symbols.push(SymbolEntry {
                            kind: "component".to_owned(),
                            name: "default".to_owned(),
                            start_line: i + 1,
                            end_line,
                            depth: 0,
                            detail: None,
                        });
                        matched_top = true;
                    }
                } else if let Some(any_call_wrap) =
                    ANY_CALL_WRAP_RE.as_ref().and_then(|re| re.captures(rest))
                    && let Some(full) = any_call_wrap.get(0)
                    && let Some(end_line) = match_wrapper_call_end(lines, i, rest_col + full.end())
                {
                    symbols.push(SymbolEntry {
                        kind: "export".to_owned(),
                        name: "default".to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    matched_top = true;
                }
            }

            // Top-level route registrations (`app.get('/health', ...)`, `router.post(...)`)
            if !matched_top
                && let Some(mr) = ROUTE_REGISTER_RE.as_ref().and_then(|re| re.captures(line))
                && let (Some(verb_m), Some(path_m)) = (mr.get(1), mr.get(2))
            {
                let end_line = find_paren_call_end(lines, i);
                symbols.push(SymbolEntry {
                    kind: "route".to_owned(),
                    name: format!(
                        "{} {}",
                        verb_m.as_str().to_ascii_uppercase(),
                        path_m.as_str()
                    ),
                    start_line: i + 1,
                    end_line,
                    depth: 0,
                    detail: None,
                });
                matched_top = true;
            }

            if !matched_top
                && let Some(ms) = TEST_SUITE_RE.as_ref().and_then(|re| re.captures(line))
                && let Some(name_m) = ms.get(1)
            {
                let end_line = find_paren_call_end(lines, i);
                symbols.push(SymbolEntry {
                    kind: "suite".to_owned(),
                    name: slice_safe_chars(name_m.as_str(), 64).to_owned(),
                    start_line: i + 1,
                    end_line,
                    depth: 0,
                    detail: None,
                });
                current_suite_end = Some(end_line);
                matched_top = true;
            }
        }

        if matched_top {
            continue;
        }

        if current_class_end.is_some_and(|end| i < end) {
            if i < current_class_last_method_end {
                continue;
            }
            if let Some(mm) = CLASS_MEMBER_START_RE
                .as_ref()
                .and_then(|re| re.captures(line))
                && let (Some(full), Some(indent_m), Some(member_m)) =
                    (mm.get(0), mm.get(1), mm.get(3))
            {
                let member_name = member_m.as_str();
                if !is_control_keyword(member_name) {
                    let indent_width: usize = indent_m
                        .as_str()
                        .bytes()
                        .map(|b| if b == b'\t' { 2 } else { 1 })
                        .sum();
                    let after_gen = skip_balanced_type_params(lines, i, full.end(), 4);
                    let tail_on_line = after_gen
                        .and_then(|(ln, col)| {
                            let target = if ln == i {
                                line.as_str()
                            } else {
                                lines.get(ln).map_or("", String::as_str)
                            };
                            target.get(col..)
                        })
                        .unwrap_or("")
                        .trim_start_matches(is_js_whitespace);
                    let is_method_call_sig = tail_on_line.starts_with('(');
                    let arrow_prop_rhs = if mm.get(2).is_none() && !is_method_call_sig {
                        find_assign_eq_from(line, full.end()).and_then(|eq_col| {
                            let mut r_line = i;
                            let mut r_col = skip_ws_from(line, eq_col + 1);
                            if r_col >= line.len()
                                && let Some(nl) = lines.get(i + 1)
                            {
                                r_line = i + 1;
                                r_col = skip_ws_from(nl, 0);
                            }
                            match_arrow_expr_rhs(lines, r_line, r_col, 10)
                        })
                    } else {
                        None
                    };

                    if is_method_call_sig || arrow_prop_rhs.is_some() {
                        let expected_indent = *current_class_indent.get_or_insert(indent_width);
                        if indent_width == expected_indent {
                            if let Some((arrow_line, after_arrow_col)) = arrow_prop_rhs {
                                let end_line =
                                    find_arrow_body_end(lines, arrow_line, after_arrow_col);
                                symbols.push(SymbolEntry {
                                    kind: "method".to_owned(),
                                    name: member_name.to_owned(),
                                    start_line: i + 1,
                                    end_line,
                                    depth: 1,
                                    detail: None,
                                });
                                current_class_last_method_end = end_line;
                            } else {
                                let (probe_line, probe_col) = after_gen.unwrap_or((i, 0));
                                if let Some((body_line, body_col)) =
                                    class_method_has_body(lines, probe_line, probe_col, 10)
                                {
                                    let end_line = find_brace_block_end_from(
                                        lines,
                                        body_line,
                                        body_col,
                                        BraceLang::Js,
                                    );
                                    symbols.push(SymbolEntry {
                                        kind: "method".to_owned(),
                                        name: member_name.to_owned(),
                                        start_line: i + 1,
                                        end_line,
                                        depth: 1,
                                        detail: None,
                                    });
                                    current_class_last_method_end = end_line;
                                }
                            }
                        }
                    }
                }
            }
        } else if current_fn_end.is_some_and(|end| i < end) {
            if let Some(mr) = ROUTE_REGISTER_RE.as_ref().and_then(|re| re.captures(line))
                && let (Some(verb_m), Some(path_m)) = (mr.get(1), mr.get(2))
            {
                let end_line = find_paren_call_end(lines, i);
                symbols.push(SymbolEntry {
                    kind: "route".to_owned(),
                    name: format!(
                        "{} {}",
                        verb_m.as_str().to_ascii_uppercase(),
                        path_m.as_str()
                    ),
                    start_line: i + 1,
                    end_line,
                    depth: 1,
                    detail: None,
                });
            }
        } else if let Some(mt) = TEST_CASE_RE.as_ref().and_then(|re| re.captures(line))
            && let Some(name_m) = mt.get(1)
        {
            let end_line = find_paren_call_end(lines, i);
            symbols.push(SymbolEntry {
                kind: "test".to_owned(),
                name: slice_safe_chars(name_m.as_str(), 64).to_owned(),
                start_line: i + 1,
                end_line,
                depth: usize::from(current_suite_end.is_some_and(|end| i < end)),
                detail: None,
            });
        }
    }

    symbols
}

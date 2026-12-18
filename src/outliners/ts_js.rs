//! TypeScript and JavaScript symbol outliner (`src/tools/outliners/ts-js.ts`).

use std::sync::LazyLock;

use regex::Regex;

use crate::utils::utf16::{ceil_boundary, is_js_whitespace, js_trim, slice_safe_chars};

use super::brace_scanner::{find_brace_block_end, scan_braces_on_line};
use super::types::{BraceLang, ScanState, SymbolEntry};

static TYPE_HEADER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:export\s+)?(?:declare\s+)?type\s+([A-Za-z_$][A-Za-z0-9_$]*)").ok()
});
static TYPE_CONT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[ \t]+(?:[|&?:]|[A-Za-z0-9_]+\s*\?*:)").ok());
static CONST_ASSIGN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)(?-u:\b)").ok()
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
static ARROW_VAR_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*(?::[^=]+)?=\s*(?:async\s+)?(?:function(?-u:\b)|\([^)]*\)\s*(?::[^=]+)?=>|[A-Za-z_$][A-Za-z0-9_$]*\s*=>)",
    )
    .ok()
});
static MULTILINE_ARROW_START_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*(?::[^=]+)?=\s*(?:async\s+)?\(",
    )
    .ok()
});
static CLASS_MEMBER_START_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^([ \t]{1,6})(?:(?:public|private|protected|static|readonly|override|abstract|async|get|set)\s+)*(\*\s*)?(#?[A-Za-z_$][A-Za-z0-9_$]*)",
    )
    .ok()
});
static ROUTE_REGISTER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"^[ \t]{1,6}(?:app|router|server|fastify)\.(get|post|put|patch|delete|all|route)\s*(?:<[^>]*>)?\s*\(\s*['"`]([^'"`]+)['"`]"#,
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
static JSDOC_STAR_GEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\*\s+[#A-Za-z_$][A-Za-z0-9_$]*\s*(?:<|\()").ok());
static EXPORT_DEFAULT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^export\s+default\s+").ok());
static DEFAULT_FUNC_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:async\s+)?function\*?\s*\(").ok());
static DEFAULT_CLASS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:abstract\s+)?class(?-u:\b)").ok());
static DEFAULT_ARROW_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:async\s+)?(?:\([^)]*\)\s*(?::[^=]+)?=>|[A-Za-z_$][A-Za-z0-9_$]*\s*=>)").ok()
});
static DEFAULT_ASYNC_PAREN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:async\s+)?\(").ok());
static ANY_CALL_WRAP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z_$][A-Za-z0-9_$.]*)").ok());
static ARROW_PROP_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\s*(?::[^=]+)?=\s*(?:async\s+)?(?:\(|[A-Za-z_$][A-Za-z0-9_$]*\s*=>)").ok()
});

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
    let mut quote: Option<char> = None;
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
            if ch == '/' && bytes.get(c + 1) == Some(&b'/') {
                break;
            }
            match ch {
                '(' => paren_depth += 1,
                ')' => paren_depth = paren_depth.saturating_sub(1),
                '<' => angle_depth += 1,
                '>' if prev != Some(b'=') => {
                    angle_depth -= 1;
                    if angle_depth == 0 && paren_depth == 0 {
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
    let (ag_line, ag_col) = skip_balanced_type_params(lines, start_idx, head_match.end(), 6)?;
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
    let eq_line = lines.get(eq_line_idx).map_or("", String::as_str);
    let rhs = eq_pos
        .and_then(|(_, col)| eq_line.get(col + 1..))
        .unwrap_or(eq_line);
    let mut state = ScanState::default();
    let first_scan = scan_braces_on_line(rhs, &mut state, BraceLang::Js, false, false);
    if first_scan.open > first_scan.close {
        return find_brace_block_end(lines, eq_line_idx, BraceLang::Js);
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
        if seen_open && brace_depth <= 0 && paren_depth <= 0 && bracket_depth <= 0 {
            return i + 1;
        }
    }

    if seen_open {
        lines.len().min(max_scan)
    } else {
        from_line_idx + 1
    }
}

fn find_const_assign_eq(line: &str) -> Option<(String, usize)> {
    let m = CONST_ASSIGN_RE.as_ref()?.captures(line)?;
    let full = m.get(0)?;
    let name = m.get(1)?.as_str();
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;
    let mut quote: Option<char> = None;
    let bytes = line.as_bytes();
    let mut k = full.end();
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
                return Some((name.to_owned(), k));
            }
            _ => {}
        }
        k += ch_len;
    }
    None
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

fn has_arrow_or_brace_within(
    lines: &[String],
    start_idx: usize,
    max_lookahead: usize,
) -> (bool, bool) {
    let mut state = ScanState::default();
    let mut paren_depth: isize = 0;
    let mut seen_paren = false;
    let mut has_arrow = false;
    let end = lines.len().min(start_idx.saturating_add(max_lookahead));
    for line in lines.get(start_idx..end).unwrap_or(&[]) {
        let scan = scan_braces_on_line(line, &mut state, BraceLang::Js, false, false);
        if scan.open_paren > 0 {
            seen_paren = true;
        }
        paren_depth = paren_depth.saturating_add(delta_isize(scan.open_paren, scan.close_paren));
        if line.contains("=>") {
            has_arrow = true;
        }
        if scan.open > 0 && (!seen_paren || paren_depth <= 0) {
            return (has_arrow, true);
        }
        if seen_paren && paren_depth <= 0 && scan.ends_with_semi {
            return (has_arrow, false);
        }
    }
    (has_arrow, false)
}

/// Extract TypeScript/JavaScript classes, interfaces, enums, types, functions,
/// component/state wrappers, default exports, class methods, routes, and tests.
pub fn extract_ts_js_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols = Vec::new();
    let patterns: [(&LazyLock<Option<Regex>>, &str); 5] = [
        (&CLASS_RE, "class"),
        (&INTERFACE_RE, "interface"),
        (&ENUM_RE, "enum"),
        (&FUNC_RE, "function"),
        (&ARROW_VAR_RE, "function"),
    ];

    let mut current_class_end: Option<usize> = None;
    let mut current_class_indent: Option<usize> = None;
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
                    } else if kind == "function" && end_line.saturating_sub(i + 1) >= 40 {
                        current_fn_end = Some(end_line);
                    }
                    matched_top = true;
                    break;
                }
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

            if !matched_top
                && let Some(ma) = MULTILINE_ARROW_START_RE
                    .as_ref()
                    .and_then(|re| re.captures(line))
                && let Some(name_m) = ma.get(1)
            {
                let (has_arrow, _) = has_arrow_or_brace_within(lines, i, 12);
                if has_arrow {
                    let end_line = find_brace_block_end(lines, i, BraceLang::Js);
                    symbols.push(SymbolEntry {
                        kind: "function".to_owned(),
                        name: name_m.as_str().to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    if end_line.saturating_sub(i + 1) >= 40 {
                        current_fn_end = Some(end_line);
                    }
                    matched_top = true;
                }
            }

            if !matched_top && let Some((assign_name, eq_col)) = find_const_assign_eq(line) {
                let mut rhs_line_idx = i;
                let mut rhs_col = skip_ws_from(line, eq_col + 1);
                if rhs_col >= line.len()
                    && let Some(next_l) = lines.get(i + 1)
                {
                    rhs_line_idx = i + 1;
                    rhs_col = skip_ws_from(next_l, 0);
                }
                let rhs_slice = lines
                    .get(rhs_line_idx)
                    .and_then(|l| l.get(rhs_col..))
                    .unwrap_or("");
                let comp_match = TS_COMPONENT_WRAPPER_RE
                    .as_ref()
                    .and_then(|re| re.find(rhs_slice));
                let wrapper_match = comp_match.or_else(|| {
                    TS_STATE_CONFIG_WRAPPER_RE
                        .as_ref()
                        .and_then(|re| re.find(rhs_slice))
                });
                if let Some(wrapper_match) = wrapper_match
                    && let Some(end_line) =
                        match_wrapper_call_end(lines, rhs_line_idx, rhs_col + wrapper_match.end())
                {
                    symbols.push(SymbolEntry {
                        kind: if comp_match.is_some() {
                            "component"
                        } else {
                            "const"
                        }
                        .to_owned(),
                        name: assign_name,
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    if end_line.saturating_sub(i + 1) >= 40 {
                        current_fn_end = Some(end_line);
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
                    matched_top = true;
                } else if DEFAULT_ARROW_RE
                    .as_ref()
                    .is_some_and(|re| re.is_match(rest))
                    || (DEFAULT_ASYNC_PAREN_RE
                        .as_ref()
                        .is_some_and(|re| re.is_match(rest))
                        && has_arrow_or_brace_within(lines, i, 12).0)
                {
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
                    let rest_after_name = line.get(full.end()..).unwrap_or("");
                    let is_arrow_prop = mm.get(2).is_none()
                        && ARROW_PROP_RE
                            .as_ref()
                            .is_some_and(|re| re.is_match(rest_after_name));

                    if is_method_call_sig || is_arrow_prop {
                        let expected_indent = *current_class_indent.get_or_insert(indent_width);
                        if indent_width == expected_indent {
                            let probe_line = after_gen.map_or(i, |(ln, _)| ln);
                            let (has_arrow, has_brace) =
                                has_arrow_or_brace_within(lines, probe_line, 10);
                            if if is_method_call_sig {
                                has_brace
                            } else {
                                has_arrow
                            } {
                                let end_line = find_brace_block_end(lines, i, BraceLang::Js);
                                symbols.push(SymbolEntry {
                                    kind: "method".to_owned(),
                                    name: member_name.to_owned(),
                                    start_line: i + 1,
                                    end_line,
                                    depth: 1,
                                    detail: None,
                                });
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

use crate::outliners::brace_scanner::{
    find_brace_block_end, find_brace_block_end_from, scan_braces_on_line,
};
use crate::outliners::lex::{advance_escape, next_char_at};
use crate::outliners::types::{BraceLang, ScanState};
use crate::utils::utf16::{ceil_boundary, is_js_whitespace, js_trim};

use super::{CONST_ASSIGN_RE, TYPE_CONT_RE, TYPE_HEADER_RE};

pub(super) fn skip_ws_from(text: &str, start_col: usize) -> usize {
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
pub(super) fn is_ident_lead(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

#[inline]
pub(super) fn is_ident_part(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

#[inline]
pub(super) fn is_control_keyword(word: &str) -> bool {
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
pub(super) fn delta_isize(open: usize, close: usize) -> isize {
    isize::try_from(open)
        .unwrap_or(isize::MAX)
        .saturating_sub(isize::try_from(close).unwrap_or(isize::MAX))
}

pub(super) fn skip_balanced_type_params(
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

pub(super) fn find_type_alias_equals_pos(
    lines: &[String],
    start_idx: usize,
) -> Option<(usize, usize)> {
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

pub(super) fn find_type_alias_end(lines: &[String], start_idx: usize) -> usize {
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

pub(super) fn find_paren_call_end(lines: &[String], start_idx: usize) -> usize {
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

pub(super) fn find_js_balanced_expr_end(
    lines: &[String],
    from_line_idx: usize,
    from_col: usize,
) -> usize {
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
pub(super) fn find_assign_eq_from(line: &str, start_col: usize) -> Option<usize> {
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

pub(super) fn find_const_assign_eq(line: &str) -> Option<(String, usize)> {
    let m = CONST_ASSIGN_RE.as_ref()?.captures(line)?;
    let full = m.get(0)?;
    let name = m.get(1)?.as_str();
    let eq_col = find_assign_eq_from(line, full.end())?;
    Some((name.to_owned(), eq_col))
}

pub(super) fn match_wrapper_call_end(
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

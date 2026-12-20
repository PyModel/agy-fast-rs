use crate::outliners::brace_scanner::{find_brace_block_end_from, scan_braces_on_line};
use crate::outliners::lex::{advance_escape, next_char_at};
use crate::outliners::types::{BraceLang, ScanState};
use crate::utils::utf16::{ceil_boundary, is_js_whitespace, js_trim};

use super::expr::{
    delta_isize, find_js_balanced_expr_end, is_control_keyword, is_ident_lead, is_ident_part,
    match_wrapper_call_end, skip_balanced_type_params, skip_ws_from,
};
use super::{
    DEFAULT_CLASS_RE, DEFAULT_FUNC_RE, TS_COMPONENT_WRAPPER_RE, TS_STATE_CONFIG_WRAPPER_RE,
};

/// Starting at `(rhs_line_idx, rhs_col)` (the first non-ws token of a JS/TS expression),
/// check whether it is an arrow function (including `async`, generic `<T ... extends>`,
/// multi-line parameter lists, and return type annotations). If so, return the
/// `(arrow_line_idx, col_after_arrow)` immediately after the `=>` token.
pub(super) fn match_arrow_expr_rhs(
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
pub(super) fn find_arrow_body_end(
    lines: &[String],
    arrow_line_idx: usize,
    col_after_arrow: usize,
) -> usize {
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
pub(super) fn class_method_has_body(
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
pub(super) fn classify_rhs_assignment(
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

use crate::utils::utf16::is_js_whitespace;

#[derive(Debug, Default)]
pub(super) struct CLikeScanState {
    pub(super) in_block_comment: bool,
    pub(super) raw_string_delim: Option<String>,
    pub(super) in_verbatim_string: bool,
    pub(super) in_preprocessor_cont: bool,
}

pub(super) struct CLikeLineScan {
    pub(super) code: String,
    /// Exact 0-based raw byte offset in the source line for every byte of `code`.
    pub(super) code_cols: Vec<usize>,
    pub(super) open_brace: i64,
    pub(super) close_brace: i64,
    pub(super) open_paren: i64,
    pub(super) close_paren: i64,
    pub(super) is_preprocessor: bool,
}

#[inline]
pub(super) fn is_space_byte(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c | 0x0b)
}

#[inline]
pub(super) fn is_ident_part_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
pub(super) fn is_ident_lead_byte(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
pub(super) fn is_cpp_op_byte(b: u8) -> bool {
    matches!(
        b,
        b'+' | b'-'
            | b'*'
            | b'/'
            | b'%'
            | b'^'
            | b'&'
            | b'|'
            | b'~'
            | b'!'
            | b'='
            | b'<'
            | b'>'
            | b'['
            | b']'
    )
}

pub(super) fn is_clike_excluded_name(name: &str) -> bool {
    matches!(
        name,
        "if" | "for"
            | "while"
            | "switch"
            | "catch"
            | "else"
            | "do"
            | "try"
            | "lock"
            | "using"
            | "fixed"
            | "checked"
            | "unchecked"
            | "unsafe"
            | "foreach"
            | "when"
            | "return"
            | "sizeof"
            | "alignof"
            | "decltype"
            | "typeof"
            | "nameof"
            | "static_assert"
            | "assert"
            | "new"
            | "delete"
            | "throw"
            | "typedef"
            | "case"
            | "requires"
            | "noexcept"
    )
}

pub(super) fn is_clike_modifier(name: &str) -> bool {
    matches!(
        name,
        "public"
            | "private"
            | "protected"
            | "internal"
            | "file"
            | "static"
            | "final"
            | "abstract"
            | "sealed"
            | "override"
            | "virtual"
            | "inline"
            | "__inline"
            | "__forceinline"
            | "constexpr"
            | "consteval"
            | "constinit"
            | "explicit"
            | "extern"
            | "async"
            | "synchronized"
            | "native"
            | "unsafe"
            | "readonly"
            | "new"
            | "partial"
            | "friend"
            | "open"
            | "suspend"
            | "mutating"
    )
}

fn empty_preprocessor_scan() -> CLikeLineScan {
    CLikeLineScan {
        code: String::new(),
        code_cols: Vec::new(),
        open_brace: 0,
        close_brace: 0,
        open_paren: 0,
        close_paren: 0,
        is_preprocessor: true,
    }
}

pub(super) fn scan_c_like_line(line: &str, state: &mut CLikeScanState) -> CLikeLineScan {
    if state.in_preprocessor_cont {
        state.in_preprocessor_cont = line.trim_end_matches(is_js_whitespace).ends_with('\\');
        return empty_preprocessor_scan();
    }

    if !state.in_block_comment
        && state.raw_string_delim.is_none()
        && !state.in_verbatim_string
        && line.trim_start_matches(is_js_whitespace).starts_with('#')
    {
        state.in_preprocessor_cont = line.trim_end_matches(is_js_whitespace).ends_with('\\');
        return empty_preprocessor_scan();
    }

    let mut code = String::with_capacity(line.len());
    let mut code_cols: Vec<usize> = Vec::with_capacity(line.len());
    let mut open_brace = 0i64;
    let mut close_brace = 0i64;
    let mut open_paren = 0i64;
    let mut close_paren = 0i64;

    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;

    while let Some(ch) = line.get(i..).and_then(|s| s.chars().next()) {
        let ch_len = ch.len_utf8();
        let next = line.get(i + ch_len..).and_then(|s| s.chars().next());

        if state.in_block_comment {
            if ch == '*' && next == Some('/') {
                state.in_block_comment = false;
                code.push(' ');
                code_cols.push(i);
                i += 2;
            } else {
                i += ch_len;
            }
            continue;
        }

        if let Some(ref delim) = state.raw_string_delim {
            let close_seq = format!("){delim}\"");
            if ch == ')'
                && line
                    .get(i..)
                    .is_some_and(|rest| rest.starts_with(&close_seq))
            {
                i += close_seq.len();
                state.raw_string_delim = None;
                code.push_str("\"\"");
                code_cols.push(i - close_seq.len());
                code_cols.push(i - close_seq.len());
            } else {
                i += ch_len;
            }
            continue;
        }

        if state.in_verbatim_string {
            if ch == '"' && next == Some('"') {
                i += 2;
                continue;
            }
            if ch == '"' {
                state.in_verbatim_string = false;
            }
            i += ch_len;
            continue;
        }

        if in_single {
            if ch == '\\' {
                i += 1;
                if let Some(esc) = line.get(i..).and_then(|s| s.chars().next()) {
                    i += esc.len_utf8();
                }
                continue;
            }
            if ch == '\'' {
                in_single = false;
            }
            i += ch_len;
            continue;
        }

        if in_double {
            if ch == '\\' {
                i += 1;
                if let Some(esc) = line.get(i..).and_then(|s| s.chars().next()) {
                    i += esc.len_utf8();
                }
                continue;
            }
            if ch == '"' {
                in_double = false;
            }
            i += ch_len;
            continue;
        }

        if ch == '/' && next == Some('/') {
            break;
        }
        if ch == '/' && next == Some('*') {
            state.in_block_comment = true;
            code.push(' ');
            code_cols.push(i);
            i += 2;
            continue;
        }

        // C++11 raw string literal: R"delim(...)delim"
        if ch == 'R'
            && next == Some('"')
            && (i == 0 || !bytes.get(i - 1).copied().is_some_and(is_ident_part_byte))
            && let Some(after_quote) = line.get(i + 2..)
            && let Some(rel_paren) = after_quote.find('(')
            && rel_paren <= 16
            && let Some(delim) = after_quote.get(..rel_paren)
            && delim.bytes().all(is_ident_part_byte)
        {
            state.raw_string_delim = Some(delim.to_owned());
            code.push_str("\"\"");
            code_cols.push(i);
            code_cols.push(i);
            i = i + 2 + rel_paren + 1;
            continue;
        }

        // C# verbatim string: @"..." / $@"..." / @$"..."
        let third = bytes.get(i + 2).copied();
        if (ch == '@' && next == Some('"'))
            || (ch == '$' && next == Some('@') && third == Some(b'"'))
            || (ch == '@' && next == Some('$') && third == Some(b'"'))
        {
            state.in_verbatim_string = true;
            code.push_str("\"\"");
            code_cols.push(i);
            code_cols.push(i);
            i += if ch == '@' && next == Some('"') { 2 } else { 3 };
            continue;
        }

        if ch == '\'' {
            in_single = true;
            code.push_str("''");
            code_cols.push(i);
            code_cols.push(i);
            i += 1;
            continue;
        }

        if ch == '"' {
            in_double = true;
            code.push_str("\"\"");
            code_cols.push(i);
            code_cols.push(i);
            i += 1;
            continue;
        }

        code.push(ch);
        code_cols.extend(std::iter::repeat_n(i, ch_len));
        match ch {
            '{' => open_brace += 1,
            '}' => close_brace += 1,
            '(' => open_paren += 1,
            ')' => close_paren += 1,
            _ => {}
        }
        i += ch_len;
    }

    CLikeLineScan {
        code,
        code_cols,
        open_brace,
        close_brace,
        open_paren,
        close_paren,
        is_preprocessor: false,
    }
}

pub(super) struct CLikeBlockEnd {
    pub(super) end_line: usize,
    pub(super) has_brace: bool,
    pub(super) close_line_code: String,
}

pub(super) fn find_c_like_block_end(
    lines: &[String],
    start_idx: usize,
    start_from_line_idx: usize,
    start_from_col: usize,
) -> CLikeBlockEnd {
    let mut state = CLikeScanState::default();
    let mut brace_depth = 0i64;
    let mut paren_depth = 0i64;
    let mut seen_open = false;
    let max_scan = lines.len().min(start_idx.saturating_add(2000));

    for i in start_from_line_idx..max_scan {
        let Some(line_str) = lines.get(i) else {
            break;
        };
        let raw_line = if i == start_from_line_idx {
            line_str.get(start_from_col..).unwrap_or("")
        } else {
            line_str.as_str()
        };
        let scan = scan_c_like_line(raw_line, &mut state);
        if scan.is_preprocessor {
            continue;
        }

        if scan.open_brace > 0 {
            seen_open = true;
        }
        brace_depth += scan.open_brace - scan.close_brace;
        paren_depth = (paren_depth + scan.open_paren - scan.close_paren).max(0);

        if seen_open && brace_depth <= 0 {
            return CLikeBlockEnd {
                end_line: i + 1,
                has_brace: true,
                close_line_code: scan.code,
            };
        }
        // Hit an enclosing container's closing `}` before seeing any opening `{`
        if !seen_open && brace_depth < 0 {
            return CLikeBlockEnd {
                end_line: (start_idx + 1).max(i),
                has_brace: false,
                close_line_code: String::new(),
            };
        }
        if !seen_open
            && paren_depth == 0
            && scan.code.trim_end_matches(is_js_whitespace).ends_with(';')
        {
            return CLikeBlockEnd {
                end_line: i + 1,
                has_brace: false,
                close_line_code: scan.code,
            };
        }
        if !seen_open && i > start_idx.saturating_add(40) {
            return CLikeBlockEnd {
                end_line: start_idx + 1,
                has_brace: false,
                close_line_code: String::new(),
            };
        }
    }

    CLikeBlockEnd {
        end_line: if seen_open {
            lines.len().min(max_scan)
        } else {
            start_idx + 1
        },
        has_brace: seen_open,
        close_line_code: String::new(),
    }
}

pub(super) fn find_c_like_callable_body_end(
    lines: &[String],
    start_idx: usize,
    open_paren_col_on_scan_code: usize,
    first_line_scan: &CLikeLineScan,
    allow_cxx_init_list: bool,
) -> Option<usize> {
    let mut state = CLikeScanState::default();
    let mut paren_depth = 0usize;
    let mut closed_params = false;
    let mut in_init_list = false;
    let mut init_brace_depth = 0usize;
    let mut saw_fat_arrow = false;
    let max_header_line = lines.len().min(start_idx.saturating_add(16));

    for i in start_idx..max_header_line {
        let owned_scan;
        let scan = if i == start_idx {
            first_line_scan
        } else {
            let line_str = lines.get(i)?;
            owned_scan = scan_c_like_line(line_str, &mut state);
            if owned_scan.is_preprocessor {
                continue;
            }
            &owned_scan
        };

        let bytes = scan.code.as_bytes();
        let code_cols = &scan.code_cols;
        let start_col = if i == start_idx {
            open_paren_col_on_scan_code
        } else {
            0
        };

        let mut c = start_col;
        while let Some(&ch) = bytes.get(c) {
            let next = bytes.get(c + 1).copied();

            if !closed_params {
                if ch == b'(' {
                    paren_depth += 1;
                } else if ch == b')' {
                    paren_depth = paren_depth.saturating_sub(1);
                    if paren_depth == 0 {
                        closed_params = true;
                    }
                }
                c += 1;
                continue;
            }

            if saw_fat_arrow {
                if ch == b'{' {
                    let raw_col = code_cols.get(c).copied().unwrap_or(0);
                    return Some(find_c_like_block_end(lines, start_idx, i, raw_col).end_line);
                }
                if ch == b'(' {
                    paren_depth += 1;
                } else if ch == b')' {
                    paren_depth = paren_depth.saturating_sub(1);
                } else if ch == b';' && paren_depth == 0 {
                    return Some(i + 1);
                } else if ch == b'}' && paren_depth == 0 {
                    return None;
                }
                c += 1;
                continue;
            }

            if ch == b'=' && next == Some(b'>') {
                saw_fat_arrow = true;
                c += 2;
                continue;
            }

            if allow_cxx_init_list && ch == b':' && next != Some(b':') && !in_init_list {
                in_init_list = true;
                c += 1;
                continue;
            }

            if in_init_list {
                if ch == b'(' {
                    paren_depth += 1;
                } else if ch == b')' {
                    paren_depth = paren_depth.saturating_sub(1);
                } else if ch == b'{' {
                    let mut prev_byte = None;
                    let mut prev_idx = c;
                    while prev_idx > start_col {
                        prev_idx -= 1;
                        if let Some(&b) = bytes.get(prev_idx)
                            && !is_space_byte(b)
                        {
                            prev_byte = Some(b);
                            break;
                        }
                    }
                    if init_brace_depth > 0
                        || prev_byte.is_some_and(|b| is_ident_part_byte(b) || b == b'>')
                    {
                        init_brace_depth += 1;
                    } else {
                        let raw_col = code_cols.get(c).copied().unwrap_or(0);
                        return Some(find_c_like_block_end(lines, start_idx, i, raw_col).end_line);
                    }
                } else if ch == b'}' && init_brace_depth > 0 {
                    init_brace_depth -= 1;
                } else if (ch == b';' || ch == b'}') && paren_depth == 0 && init_brace_depth == 0 {
                    return None;
                }
                c += 1;
                continue;
            }

            if ch == b';' || ch == b'}' {
                return None;
            }
            if ch == b'{' {
                let raw_col = code_cols.get(c).copied().unwrap_or(0);
                return Some(find_c_like_block_end(lines, start_idx, i, raw_col).end_line);
            }
            c += 1;
        }
    }

    None
}

//! C-like language symbol outliner: C/C++, C#, Java, Kotlin, Swift
//! (port of `src/tools/outliners/c-like.ts`).

use std::sync::LazyLock;

use regex::Regex;

use super::types::SymbolEntry;
use crate::utils::utf16::{is_js_whitespace, js_trim};

/// Dialect for C-like symbol extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CLikeDialect {
    CSharp,
    Java,
    Kotlin,
    Swift,
    CCpp,
}

static TEMPLATE_PREFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[\s\u{feff}]*template[\s\u{feff}]*<").ok());
static MOD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"^([A-Za-z_](?-u:\w)*)(?-u:\b)[\s\u{feff}]*(?:"C"[\s\u{feff}]*)?"#).ok()
});
static KW_FUNC_PREFIX_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^[\s\u{feff}]*(?:(?:public|private|protected|internal|fileprivate|open|static|final|override|virtual|inline|noinline|crossinline|tailrec|operator|infix|external|actual|expect|abstract|async|suspend|mutating|nonmutating|nonisolated)[\s\u{feff}]+)*(?:fun|func)[\s\u{feff}]+",
    )
    .ok()
});
static SIG_CONT_KW_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:where|throws|rethrows|async)(?-u:\b)").ok());
static TRAILING_WHERE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)where$").ok());
static NAMESPACE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^[\s\u{feff}]*(?:inline[\s\u{feff}]+)?namespace[\s\u{feff}]+([A-Za-z_](?:(?-u:\w)|[:.])*)[\s\u{feff}]*(\{|;|$)").ok()
});
static TYPEDEF_BLOCK_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^[\s\u{feff}]*typedef[\s\u{feff}]+(struct|enum|union)(?:[\s\u{feff}]+([A-Za-z_](?-u:\w)*))?[\s\u{feff}]*\{").ok()
});
static TYPEDEF_ALIAS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\}[\s\u{feff}]*([A-Za-z_](?-u:\w)*)[\s\u{feff}]*;").ok());
static TYPE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^[\s\u{feff}]*(?:(?:public|private|protected|internal|file|fileprivate|static|final|abstract|sealed|data|open|export|partial|readonly|unsafe|ref|actor)[\s\u{feff}]+)*(?:(record)[\s\u{feff}]+(?:class[\s\u{feff}]+|struct[\s\u{feff}]+)?([A-Za-z_](?-u:\w)*)|(enum)[\s\u{feff}]+(?:class[\s\u{feff}]+|struct[\s\u{feff}]+)?([A-Za-z_](?-u:\w)*)|(class|interface|struct|protocol)[\s\u{feff}]+([A-Za-z_](?-u:\w)*))",
    )
    .ok()
});
static BARE_FORWARD_DECL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^[\s\u{feff}]*(?:class|struct)[\s\u{feff}]+[A-Za-z_](?-u:\w)*[\s\u{feff}]*;").ok()
});

#[derive(Debug, Default)]
struct CLikeScanState {
    in_block_comment: bool,
    raw_string_delim: Option<String>,
    in_verbatim_string: bool,
    in_preprocessor_cont: bool,
}

struct CLikeLineScan {
    code: String,
    /// Exact 0-based raw byte offset in the source line for every byte of `code`.
    code_cols: Vec<usize>,
    open_brace: i64,
    close_brace: i64,
    open_paren: i64,
    close_paren: i64,
    is_preprocessor: bool,
}

#[inline]
fn is_space_byte(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c | 0x0b)
}

#[inline]
fn is_ident_part_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
fn is_ident_lead_byte(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
fn is_cpp_op_byte(b: u8) -> bool {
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

fn is_clike_excluded_name(name: &str) -> bool {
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

fn is_clike_modifier(name: &str) -> bool {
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

fn scan_c_like_line(line: &str, state: &mut CLikeScanState) -> CLikeLineScan {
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

struct CLikeBlockEnd {
    end_line: usize,
    has_brace: bool,
    close_line_code: String,
}

fn find_c_like_block_end(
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

fn find_c_like_callable_body_end(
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

/// Strip leading inline attributes/annotations (`[[...]]`, `[Attr]`, `@Ann`).
/// Returns the remaining slice and its exact byte offset inside `code`.
fn strip_leading_c_like_attributes(code: &str) -> (&str, usize) {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;

    while pos < len {
        while bytes.get(pos).copied().is_some_and(is_space_byte) {
            pos += 1;
        }
        let Some(&ch) = bytes.get(pos) else {
            break;
        };

        if ch == b'[' {
            let mut depth = 0usize;
            let mut next_pos = None;
            for k in pos..len {
                match bytes.get(k).copied() {
                    Some(b'[') => depth += 1,
                    Some(b']') => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            next_pos = Some(k + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(np) = next_pos else {
                return ("", len);
            };
            pos = np;
            continue;
        }

        if ch == b'@' {
            let mut k = pos + 1;
            if !bytes.get(k).copied().is_some_and(is_ident_lead_byte) {
                break;
            }
            while bytes
                .get(k)
                .copied()
                .is_some_and(|b| is_ident_part_byte(b) || b == b'.' || b == b':')
            {
                k += 1;
            }
            let mut next_pos = k;
            while bytes.get(next_pos).copied().is_some_and(is_space_byte) {
                next_pos += 1;
            }
            if bytes.get(next_pos) == Some(&b'(') {
                let mut p_depth = 0usize;
                let mut closed = false;
                for m in next_pos..len {
                    match bytes.get(m).copied() {
                        Some(b'(') => p_depth += 1,
                        Some(b')') => {
                            p_depth = p_depth.saturating_sub(1);
                            if p_depth == 0 {
                                k = m + 1;
                                closed = true;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if !closed {
                    return ("", len);
                }
            }
            pos = k;
            continue;
        }

        break;
    }

    (code.get(pos..).unwrap_or(""), pos)
}

fn strip_inline_template_prefix(code: &str) -> (&str, usize, bool) {
    let Some(m) = TEMPLATE_PREFIX_RE.as_ref().and_then(|re| re.find(code)) else {
        return (code, 0, false);
    };
    let bytes = code.as_bytes();
    let mut angle = 0usize;
    let mut paren = 0usize;
    for i in (m.end().saturating_sub(1))..bytes.len() {
        match bytes.get(i).copied() {
            Some(b'(') => paren += 1,
            Some(b')') => paren = paren.saturating_sub(1),
            Some(b'<') if paren == 0 => angle += 1,
            Some(b'>') if paren == 0 => {
                angle = angle.saturating_sub(1);
                if angle == 0 {
                    return (code.get(i + 1..).unwrap_or(""), i + 1, true);
                }
            }
            _ => {}
        }
    }
    ("", bytes.len(), true)
}

/// Scan backwards from `end_idx` (exclusive) over an optional balanced `<...>`
/// generic argument list (bounded to `max_span` bytes).
fn skip_trailing_balanced_angle_backward(code: &str, end_idx: usize, max_span: usize) -> usize {
    let bytes = code.as_bytes();
    let mut p = end_idx.min(bytes.len());
    while p > 0 && bytes.get(p - 1).copied().is_some_and(is_space_byte) {
        p -= 1;
    }
    if p == 0 || bytes.get(p - 1) != Some(&b'>') {
        return p;
    }
    let gt_idx = p - 1;
    let min_p = gt_idx.saturating_sub(max_span);
    let mut d = 0usize;
    for k in (min_p..=gt_idx).rev() {
        match bytes.get(k).copied() {
            Some(b'>') => d += 1,
            Some(b'<') => {
                d = d.saturating_sub(1);
                if d == 0 {
                    let mut q = k;
                    while q > 0 && bytes.get(q - 1).copied().is_some_and(is_space_byte) {
                        q -= 1;
                    }
                    return q;
                }
            }
            _ => {}
        }
    }
    gt_idx + 1
}

/// Check backwards from `end_idx` (exclusive) for a C++ `operator...` token.
fn match_cpp_operator_backward(code: &str, end_idx: usize) -> Option<(String, usize)> {
    let bytes = code.as_bytes();
    let mut p = end_idx.min(bytes.len());
    while p > 0 && bytes.get(p - 1).copied().is_some_and(is_space_byte) {
        p -= 1;
    }
    if p == 0 {
        return None;
    }
    let last_idx = p - 1;
    let op_end = p;

    let op_start = if (bytes.get(last_idx) == Some(&b')')
        && last_idx > 0
        && bytes.get(last_idx - 1) == Some(&b'('))
        || (bytes.get(last_idx) == Some(&b']')
            && last_idx > 0
            && bytes.get(last_idx - 1) == Some(&b'['))
    {
        last_idx - 1
    } else if bytes.get(last_idx).copied().is_some_and(is_cpp_op_byte) {
        let min_op = last_idx.saturating_sub(4);
        let mut q = last_idx;
        while q > min_op && bytes.get(q - 1).copied().is_some_and(is_cpp_op_byte) {
            q -= 1;
        }
        q
    } else {
        return None;
    };

    let mut kw_end_excl = op_start;
    while kw_end_excl > 0
        && bytes
            .get(kw_end_excl - 1)
            .copied()
            .is_some_and(is_space_byte)
    {
        kw_end_excl -= 1;
    }
    let kw_start = kw_end_excl.checked_sub(8)?; // "operator".len() == 8
    if code.get(kw_start..kw_end_excl) != Some("operator") {
        return None;
    }
    if kw_start > 0 && !bytes.get(kw_start - 1).copied().is_some_and(is_space_byte) {
        return None;
    }

    let op_str = code.get(op_start..op_end)?;
    Some((format!("operator{op_str}"), kw_start))
}

fn is_callable_name_before_paren(code: &str, paren_idx: usize) -> bool {
    let bytes = code.as_bytes();
    let after_angle_end = skip_trailing_balanced_angle_backward(code, paren_idx, 512);
    let mut p = after_angle_end;
    while p > 0 && bytes.get(p - 1).copied().is_some_and(is_space_byte) {
        p -= 1;
    }
    if p == 0 {
        return false;
    }

    if match_cpp_operator_backward(code, p).is_some() {
        return true;
    }

    let ident_end = p;
    if !bytes
        .get(ident_end - 1)
        .copied()
        .is_some_and(is_ident_part_byte)
    {
        return false;
    }
    while p > 0 && bytes.get(p - 1).copied().is_some_and(is_ident_part_byte) {
        p -= 1;
    }
    if p > 0 && bytes.get(p - 1) == Some(&b'~') {
        p -= 1;
    }
    let ident_start = p;
    let Some(&lead) = bytes.get(ident_start) else {
        return false;
    };
    if !(is_ident_lead_byte(lead) || lead == b'~') {
        return false;
    }

    let Some(word) = code.get(ident_start..ident_end) else {
        return false;
    };
    if word == "operator" {
        return false;
    }
    !is_clike_modifier(word)
}

fn has_disallowed_prefix_token(rem: &str) -> bool {
    let bytes = rem.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(b, b'=' | b';' | b'{' | b'}') {
            return true;
        }
        if (b == b'&' || b == b'|') && bytes.get(idx + 1) == Some(&b) {
            return true;
        }
    }
    false
}

struct CallableHeader {
    name: String,
    open_paren_col: usize,
    is_constructor: bool,
}

fn match_c_like_callable_header(
    code: &str,
    in_type_scope: bool,
    current_type_name: Option<&str>,
) -> Option<CallableHeader> {
    let trimmed = code.trim_start_matches(is_js_whitespace);
    if trimmed.is_empty()
        || trimmed.starts_with('}')
        || trimmed.starts_with(';')
        || trimmed.starts_with(':')
    {
        return None;
    }

    let bytes = code.as_bytes();
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut cand_paren_col: Option<usize> = None;

    for (i, &ch) in bytes.iter().enumerate() {
        if ch == b'<' && paren == 0 {
            angle += 1;
        } else if ch == b'>' && paren == 0 && angle > 0 {
            angle -= 1;
        } else if ch == b'(' {
            if paren == 0 && angle == 0 && is_callable_name_before_paren(code, i) {
                cand_paren_col = Some(i);
                break;
            }
            paren += 1;
        } else if ch == b')' {
            paren = paren.saturating_sub(1);
        }
    }

    let cand_paren_col = cand_paren_col?;

    let mut head_end = skip_trailing_balanced_angle_backward(code, cand_paren_col, 512);
    while head_end > 0 && bytes.get(head_end - 1).copied().is_some_and(is_space_byte) {
        head_end -= 1;
    }
    if head_end == 0 {
        return None;
    }

    let (raw_name, name_start) = if let Some(op_back) = match_cpp_operator_backward(code, head_end)
    {
        op_back
    } else {
        let mut p = head_end;
        if !bytes.get(p - 1).copied().is_some_and(is_ident_part_byte) {
            return None;
        }
        while p > 0 && bytes.get(p - 1).copied().is_some_and(is_ident_part_byte) {
            p -= 1;
        }
        if p > 0 && bytes.get(p - 1) == Some(&b'~') {
            p -= 1;
        }
        let mut seg_start = p;
        let &first_lead = bytes.get(seg_start)?;
        if !(is_ident_lead_byte(first_lead) || first_lead == b'~') {
            return None;
        }
        if first_lead == b'~'
            && (seg_start + 1 >= head_end
                || !bytes
                    .get(seg_start + 1)
                    .copied()
                    .is_some_and(is_ident_lead_byte))
        {
            return None;
        }

        let mut qual_segments: Vec<&str> = vec![code.get(seg_start..head_end)?];
        while seg_start >= 2
            && bytes.get(seg_start - 1) == Some(&b':')
            && bytes.get(seg_start - 2) == Some(&b':')
        {
            let q_end = skip_trailing_balanced_angle_backward(code, seg_start - 2, 512);
            let mut q = q_end;
            if q == 0 || !bytes.get(q - 1).copied().is_some_and(is_ident_part_byte) {
                break;
            }
            while q > 0 && bytes.get(q - 1).copied().is_some_and(is_ident_part_byte) {
                q -= 1;
            }
            let q_start = q;
            if !bytes.get(q_start).copied().is_some_and(is_ident_lead_byte) {
                break;
            }
            if let Some(seg) = code.get(q_start..q_end) {
                qual_segments.push(seg);
            }
            seg_start = q_start;
        }
        qual_segments.reverse();
        (qual_segments.join("::"), seg_start)
    };

    let parts: Vec<&str> = raw_name.split("::").collect();
    let short_name = parts.last().copied().unwrap_or("").trim_start_matches('~');
    if is_clike_excluded_name(&raw_name) || is_clike_excluded_name(short_name) {
        return None;
    }

    let mut rem = js_trim(code.get(..name_start).unwrap_or(""));
    while !rem.is_empty() {
        let (rest_attr, offset) = strip_leading_c_like_attributes(rem);
        if offset > 0 {
            rem = rest_attr.trim_start_matches(is_js_whitespace);
            continue;
        }
        if let Some(caps) = MOD_RE.as_ref().and_then(|re| re.captures(rem))
            && let Some(full) = caps.get(0)
            && let Some(mod_word) = caps.get(1)
            && is_clike_modifier(mod_word.as_str())
        {
            rem = rem
                .get(full.end()..)
                .unwrap_or("")
                .trim_start_matches(is_js_whitespace);
            continue;
        }
        break;
    }

    let is_destructor = raw_name.starts_with('~') || raw_name.contains("::~");
    let is_qualified_ctor =
        !is_destructor && parts.len() >= 2 && parts.last() == parts.get(parts.len() - 2);
    let is_in_class_ctor =
        !is_destructor && in_type_scope && current_type_name == Some(raw_name.as_str());

    if rem.is_empty() {
        if !is_destructor && !is_qualified_ctor && !is_in_class_ctor {
            return None;
        }
    } else {
        if has_disallowed_prefix_token(rem) {
            return None;
        }
        if !rem
            .bytes()
            .any(|b| b.is_ascii_alphabetic() || b == b'_' || b == b')')
        {
            return None;
        }
        if is_clike_excluded_name(rem) {
            return None;
        }
    }

    Some(CallableHeader {
        name: raw_name,
        open_paren_col: cand_paren_col,
        is_constructor: rem.is_empty() && (is_qualified_ctor || is_in_class_ctor),
    })
}

/// Match Kotlin `fun` and Swift `func` headers.
fn match_c_like_kw_func_header(code: &str) -> Option<(String, usize)> {
    let m = KW_FUNC_PREFIX_RE.as_ref().and_then(|re| re.find(code))?;
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut pos = m.end();

    // Skip optional Kotlin leading generic type parameters: `fun <T : Any> identity(...)`
    if bytes.get(pos) == Some(&b'<') {
        let mut angle = 0usize;
        let max_end = len.min(pos.saturating_add(512));
        let mut next_pos = None;
        for k in pos..max_end {
            match bytes.get(k).copied() {
                Some(b'<') => angle += 1,
                Some(b'>') => {
                    angle = angle.saturating_sub(1);
                    if angle == 0 {
                        next_pos = Some(k + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        pos = next_pos?;
        while bytes.get(pos).copied().is_some_and(is_space_byte) {
            pos += 1;
        }
    }

    if !bytes.get(pos).copied().is_some_and(is_ident_lead_byte) {
        return None;
    }
    let first_start = pos;
    while bytes.get(pos).copied().is_some_and(is_ident_part_byte) {
        pos += 1;
    }
    let mut name = code.get(first_start..pos)?.to_owned();

    // Handle Kotlin extension receiver `fun Receiver<T>.methodName(...)`
    let mut probe = pos;
    if bytes.get(probe) == Some(&b'<') {
        let mut angle = 0usize;
        let max_end = len.min(probe.saturating_add(256));
        for k in probe..max_end {
            match bytes.get(k).copied() {
                Some(b'<') => angle += 1,
                Some(b'>') => {
                    angle = angle.saturating_sub(1);
                    if angle == 0 {
                        probe = k + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    if bytes.get(probe) == Some(&b'?') && bytes.get(probe + 1) == Some(&b'.') {
        probe += 1;
    }
    if bytes.get(probe) == Some(&b'.') {
        let ext_start = probe + 1;
        if bytes
            .get(ext_start)
            .copied()
            .is_some_and(is_ident_lead_byte)
        {
            let mut ext_end = ext_start;
            while bytes.get(ext_end).copied().is_some_and(is_ident_part_byte) {
                ext_end += 1;
            }
            if let Some(ext) = code.get(ext_start..ext_end) {
                name = format!("{name}.{ext}");
                pos = ext_end;
            }
        }
    }

    Some((name, pos))
}

fn find_c_like_kw_func_end(
    lines: &[String],
    start_idx: usize,
    after_name_col_in_scan_code: usize,
    first_line_scan: &CLikeLineScan,
    enclosing_end_line: Option<usize>,
) -> (usize, bool) {
    let mut state = CLikeScanState::default();
    let mut seen_paren = false;
    let mut paren_depth = 0usize;
    let mut angle_depth = 0usize;
    let mut last_sig_line = start_idx + 1;
    let mut prev_line_continues_sig = false;
    let limit = lines
        .len()
        .min(enclosing_end_line.unwrap_or(lines.len()))
        .min(start_idx.saturating_add(20));

    for i in start_idx..limit {
        let owned_scan;
        let scan = if i == start_idx {
            first_line_scan
        } else {
            let Some(line_str) = lines.get(i) else {
                break;
            };
            owned_scan = scan_c_like_line(line_str, &mut state);
            if owned_scan.is_preprocessor {
                continue;
            }
            &owned_scan
        };

        let code = scan.code.as_str();
        let bytes = code.as_bytes();
        let code_cols = &scan.code_cols;
        let start_col = if i == start_idx {
            after_name_col_in_scan_code
        } else {
            0
        };

        if i > start_idx {
            let trimmed = js_trim(code);
            if trimmed.is_empty() {
                continue;
            }
            if seen_paren && paren_depth == 0 {
                if trimmed.starts_with('}') {
                    return (last_sig_line, false);
                }
                let is_sig_continuation = prev_line_continues_sig
                    || trimmed.starts_with('{')
                    || trimmed.starts_with("->")
                    || trimmed.starts_with(':')
                    || trimmed.starts_with('=')
                    || SIG_CONT_KW_RE
                        .as_ref()
                        .is_some_and(|re| re.is_match(trimmed));
                if !is_sig_continuation {
                    return (last_sig_line, false);
                }
            }
        }

        let mut last_non_ws: Option<u8> = None;
        for c in start_col..bytes.len() {
            let Some(&ch) = bytes.get(c) else {
                break;
            };
            let next = bytes.get(c + 1).copied();

            if !seen_paren {
                if ch == b'<' {
                    angle_depth += 1;
                } else if ch == b'>' && angle_depth > 0 {
                    angle_depth -= 1;
                } else if angle_depth == 0 && ch == b'(' {
                    seen_paren = true;
                    paren_depth = 1;
                    last_sig_line = i + 1;
                    last_non_ws = Some(b'(');
                } else if angle_depth == 0 && ch == b'{' {
                    let raw_col = code_cols.get(c).copied().unwrap_or(0);
                    let blk = find_c_like_block_end(lines, start_idx, i, raw_col);
                    return (blk.end_line, blk.has_brace);
                } else if angle_depth == 0 && ch == b'}' {
                    return (last_sig_line, false);
                } else if angle_depth == 0 && ch == b';' {
                    return (i + 1, false);
                }
                continue;
            }

            if paren_depth > 0 {
                if ch == b'(' {
                    paren_depth += 1;
                } else if ch == b')' {
                    paren_depth -= 1;
                }
                last_sig_line = i + 1;
                if !is_space_byte(ch) {
                    last_non_ws = Some(ch);
                }
                continue;
            }

            if ch == b'{' {
                let raw_col = code_cols.get(c).copied().unwrap_or(0);
                let blk = find_c_like_block_end(lines, start_idx, i, raw_col);
                return (blk.end_line, blk.has_brace);
            }
            if ch == b'}' {
                return (last_sig_line, false);
            }
            if ch == b';' {
                return (i + 1, false);
            }
            if ch == b'='
                && next != Some(b'=')
                && next != Some(b'>')
                && (c == start_col || !matches!(bytes.get(c - 1), Some(b'!' | b'=' | b'<' | b'>')))
            {
                return (i + 1, false);
            }
            if !is_space_byte(ch) {
                last_sig_line = i + 1;
                last_non_ws = Some(ch);
            }
        }

        let trimmed_line = code
            .get(start_col..)
            .unwrap_or("")
            .trim_end_matches(is_js_whitespace);
        prev_line_continues_sig = last_non_ws == Some(b':')
            || last_non_ws == Some(b',')
            || trimmed_line.ends_with("->")
            || TRAILING_WHERE_RE
                .as_ref()
                .is_some_and(|re| re.is_match(trimmed_line));
    }

    (last_sig_line, false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerKind {
    Namespace,
    Type,
}

struct ActiveContainer {
    kind: ContainerKind,
    name: String,
    end_line: usize,
}

/// Extract structural symbols from C/C++, C#, Java, Kotlin, or Swift source lines.
pub fn extract_c_like_symbols(lines: &[String], dialect: CLikeDialect) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut state = CLikeScanState::default();
    let mut active_containers: Vec<ActiveContainer> = Vec::new();
    let mut body_end_line: Option<usize> = None;
    let mut pending_template_start_line: Option<usize> = None;
    let mut template_angle_depth = 0usize;

    for (i, line_str) in lines.iter().enumerate() {
        let ln = i + 1;
        while active_containers
            .last()
            .is_some_and(|top| ln > top.end_line)
        {
            active_containers.pop();
        }

        let was_in_special = state.in_block_comment
            || state.raw_string_delim.is_some()
            || state.in_verbatim_string
            || state.in_preprocessor_cont;
        let scan = scan_c_like_line(line_str, &mut state);

        if was_in_special || scan.is_preprocessor {
            continue;
        }
        let raw_code = scan.code.as_str();
        let trimmed = js_trim(raw_code);
        if trimmed.is_empty() {
            continue;
        }

        // Multi-line `template <...>` parameter list continuation
        if template_angle_depth > 0 {
            let raw_bytes = raw_code.as_bytes();
            for (c, &b) in raw_bytes.iter().enumerate() {
                if b == b'<' {
                    template_angle_depth += 1;
                } else if b == b'>' {
                    template_angle_depth = template_angle_depth.saturating_sub(1);
                    if template_angle_depth == 0
                        && js_trim(raw_code.get(c + 1..).unwrap_or("")).is_empty()
                    {
                        break;
                    }
                }
            }
            if template_angle_depth > 0 || trimmed.ends_with('>') {
                continue;
            }
        }

        if body_end_line.is_some_and(|end| ln <= end) {
            continue;
        }
        if active_containers
            .last()
            .is_some_and(|top| ln == top.end_line)
            && trimmed.starts_with('}')
        {
            continue;
        }

        let mut code = raw_code;
        let mut code_offset = 0usize;
        let mut consumed_prefix_only = false;
        for _ in 0..4 {
            let (attr_rest, attr_offset) = strip_leading_c_like_attributes(code);
            if attr_offset > 0 {
                code = attr_rest;
                code_offset += attr_offset;
                if js_trim(code).is_empty() {
                    consumed_prefix_only = true;
                    break;
                }
            }
            if TEMPLATE_PREFIX_RE
                .as_ref()
                .is_some_and(|re| re.is_match(code))
            {
                let (tpl_rest, tpl_offset, _) = strip_inline_template_prefix(code);
                if pending_template_start_line.is_none() {
                    pending_template_start_line = Some(ln);
                }
                if js_trim(tpl_rest).is_empty() {
                    if tpl_rest.is_empty() && !code.contains('>') {
                        let mut d = 0usize;
                        for b in code.bytes() {
                            if b == b'<' {
                                d += 1;
                            } else if b == b'>' {
                                d = d.saturating_sub(1);
                            }
                        }
                        template_angle_depth = d;
                    }
                    consumed_prefix_only = true;
                    break;
                }
                code = tpl_rest;
                code_offset += tpl_offset;
                continue;
            }
            break;
        }
        if consumed_prefix_only || js_trim(code).is_empty() {
            continue;
        }

        let sym_start_line = pending_template_start_line.unwrap_or(ln);
        let cur_depth = active_containers.len().min(2);
        let in_type_scope = active_containers
            .iter()
            .any(|c| c.kind == ContainerKind::Type);
        let current_type_name = active_containers
            .iter()
            .rev()
            .find(|c| c.kind == ContainerKind::Type)
            .map(|c| c.name.as_str());
        let enclosing_end_line = active_containers.last().map(|c| c.end_line);

        // 1. C++ / C# namespace
        if let Some(nm) = NAMESPACE_RE.as_ref().and_then(|re| re.captures(code))
            && let Some(ns_match) = nm.get(1)
        {
            pending_template_start_line = None;
            let normalized_ns = ns_match.as_str().to_owned();
            if nm.get(2).map(|m| m.as_str()) == Some(";") {
                symbols.push(SymbolEntry {
                    kind: "namespace".to_owned(),
                    name: normalized_ns,
                    start_line: sym_start_line,
                    end_line: ln,
                    depth: cur_depth,
                    detail: None,
                });
            } else {
                let blk = find_c_like_block_end(lines, i, i, 0);
                symbols.push(SymbolEntry {
                    kind: "namespace".to_owned(),
                    name: normalized_ns.clone(),
                    start_line: sym_start_line,
                    end_line: blk.end_line,
                    depth: cur_depth,
                    detail: None,
                });
                if blk.has_brace && blk.end_line > ln {
                    active_containers.push(ActiveContainer {
                        kind: ContainerKind::Namespace,
                        name: normalized_ns,
                        end_line: blk.end_line,
                    });
                }
            }
            continue;
        }

        // 2. C `typedef struct/enum/union { ... } Alias;`
        if let Some(tdm) = TYPEDEF_BLOCK_RE.as_ref().and_then(|re| re.captures(code))
            && let Some(kind_match) = tdm.get(1)
        {
            pending_template_start_line = None;
            let blk = find_c_like_block_end(lines, i, i, 0);
            let alias_name = TYPEDEF_ALIAS_RE
                .as_ref()
                .and_then(|re| re.captures(&blk.close_line_code))
                .and_then(|caps| caps.get(1))
                .map(|m| m.as_str())
                .or_else(|| tdm.get(2).map(|m| m.as_str()));
            if let Some(td_name) = alias_name {
                symbols.push(SymbolEntry {
                    kind: kind_match.as_str().to_owned(),
                    name: td_name.to_owned(),
                    start_line: sym_start_line,
                    end_line: blk.end_line,
                    depth: cur_depth,
                    detail: None,
                });
            }
            continue;
        }

        // 3. Skip bare C/C++ forward declarations (`class Foo;`, `struct Bar;`)
        if BARE_FORWARD_DECL_RE
            .as_ref()
            .is_some_and(|re| re.is_match(code))
        {
            pending_template_start_line = None;
            continue;
        }

        // 4. `class` / `struct` / `enum` / `interface` / `record` / `protocol`
        if let Some(tm) = TYPE_RE.as_ref().and_then(|re| re.captures(code)) {
            let type_kind = tm
                .get(1)
                .or_else(|| tm.get(3))
                .or_else(|| tm.get(5))
                .map(|m| m.as_str());
            let type_name = tm
                .get(2)
                .or_else(|| tm.get(4))
                .or_else(|| tm.get(6))
                .map(|m| m.as_str());
            if let (Some(kind_str), Some(name_str)) = (type_kind, type_name) {
                pending_template_start_line = None;
                let blk = find_c_like_block_end(lines, i, i, 0);
                symbols.push(SymbolEntry {
                    kind: kind_str.to_owned(),
                    name: name_str.to_owned(),
                    start_line: sym_start_line,
                    end_line: blk.end_line,
                    depth: cur_depth,
                    detail: None,
                });
                if blk.has_brace && blk.end_line > ln && kind_str != "enum" {
                    active_containers.push(ActiveContainer {
                        kind: ContainerKind::Type,
                        name: name_str.to_owned(),
                        end_line: blk.end_line,
                    });
                }
                continue;
            }
        }

        // 5. Kotlin `fun` / Swift `func`
        if let Some((kw_name, after_name_col)) = match_c_like_kw_func_header(code) {
            pending_template_start_line = None;
            let (end_line, has_brace) = find_c_like_kw_func_end(
                lines,
                i,
                code_offset + after_name_col,
                &scan,
                enclosing_end_line,
            );
            symbols.push(SymbolEntry {
                kind: if in_type_scope { "method" } else { "function" }.to_owned(),
                name: kw_name,
                start_line: sym_start_line,
                end_line,
                depth: cur_depth,
                detail: None,
            });
            if has_brace && end_line > ln {
                body_end_line = Some(end_line);
            }
            continue;
        }

        // 6. C / C++ / C# / Java function, method, constructor, destructor definitions
        if let Some(cm) = match_c_like_callable_header(code, in_type_scope, current_type_name) {
            let allow_cxx_init_list = dialect == CLikeDialect::CCpp && cm.is_constructor;
            if let Some(end_line) = find_c_like_callable_body_end(
                lines,
                i,
                code_offset + cm.open_paren_col,
                &scan,
                allow_cxx_init_list,
            ) {
                pending_template_start_line = None;
                let is_method = in_type_scope || cm.name.contains("::");
                symbols.push(SymbolEntry {
                    kind: if is_method { "method" } else { "function" }.to_owned(),
                    name: cm.name,
                    start_line: sym_start_line,
                    end_line,
                    depth: cur_depth,
                    detail: None,
                });
                body_end_line = Some(body_end_line.map_or(end_line, |prev| prev.max(end_line)));
                continue;
            }
        }

        pending_template_start_line = None;
    }

    symbols
}

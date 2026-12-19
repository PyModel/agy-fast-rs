//! Python symbol outliner (`src/tools/outliners/python.ts`).

use std::sync::LazyLock;

use regex::Regex;

use crate::utils::utf16::{is_js_whitespace, js_trim, slice_safe_chars, utf16_len};

use super::types::SymbolEntry;

const MAX_ROUTE_PATH_LEN: usize = 100;

static PEP695_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([ \t]*)type\s+([A-Za-z_][A-Za-z0-9_]*)\s*(\[|=)").ok());
// Lookahead `(?:\s+|\s*(?=[(\[]))(.*)$` rewritten without lookahead.
static MATCH_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[ \t]*match(?:\s+(.*)|([(\[].*))$").ok());
static WS_RUN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\s+").ok());
static DEF_CLASS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^([ \t]*)(async\s+def|def|class)\s+([A-Za-z_][A-Za-z0-9_]*)").ok()
});
static DECORATOR_NAME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*$").ok());
static ROUTE_DEC_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(.+)\.(route|api_route|get|post|put|delete|patch|options|head)$").ok()
});
static PATH_KW_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:path|rule)\s*=\s*([\s\S]+)$").ok());
static METHODS_KW_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^methods\s*=\s*([\[\(\{][\s\S]*[\]\)\}])$").ok());
static KW_ARG_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*\s*=").ok());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PyQuote {
    Single,
    Double,
    TripleSingle,
    TripleDouble,
}

impl PyQuote {
    #[inline]
    pub(crate) fn is_triple(self) -> bool {
        matches!(self, Self::TripleSingle | Self::TripleDouble)
    }

    #[inline]
    fn as_str(self) -> &'static str {
        match self {
            Self::Single => "'",
            Self::Double => "\"",
            Self::TripleSingle => "'''",
            Self::TripleDouble => "\"\"\"",
        }
    }

    #[inline]
    fn single_char(self) -> char {
        match self {
            Self::Single | Self::TripleSingle => '\'',
            Self::Double | Self::TripleDouble => '"',
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct FExprFrame {
    quote: PyQuote,
    brace_depth: usize,
    base_bracket_depth: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PyLexFrame {
    String {
        quote: PyQuote,
        is_fstring: bool,
    },
    Expr {
        brace_depth: usize,
        paren_depth: usize,
    },
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PyStringStart {
    pub(crate) next_idx: usize,
    pub(crate) quote: PyQuote,
    pub(crate) is_fstring: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PyRawKind {
    Class,
    Callable,
    Type,
    Match,
}

struct PyRawEntry {
    indent: usize,
    raw_kind: PyRawKind,
    name: String,
    def_idx: usize,
    is_suite_block: bool,
}

struct ParsedDecorator {
    name: String,
    args: Option<String>,
}

struct SuiteFrame {
    kind: &'static str,
    indent: usize,
    end_line: usize,
}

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
fn advance_escape(text: &str, backslash_idx: usize) -> usize {
    let after = backslash_idx + 1;
    match next_char_at(text, after) {
        Some((_, len)) => after + len,
        None => text.len(),
    }
}

#[inline]
fn indent_of(line: &str) -> usize {
    let mut width = 0usize;
    for &b in line.as_bytes() {
        match b {
            b' ' => width += 1,
            b'\t' => width += 4,
            _ => break,
        }
    }
    width
}

#[inline]
fn is_non_route_receiver_segment(seg: &str) -> bool {
    matches!(seg, "mock" | "mocker" | "responses" | "respx" | "httpretty")
}

fn is_python_fstring_prefix(line: &str, quote_idx: usize) -> bool {
    let bytes = line.as_bytes();
    let mut k = quote_idx;
    while k > 0 && bytes.get(k - 1).is_some_and(u8::is_ascii_alphabetic) {
        k -= 1;
    }
    if k > 0
        && bytes
            .get(k - 1)
            .is_some_and(|&b| b.is_ascii_digit() || b == b'_')
    {
        return false;
    }
    let prefix = line.get(k..quote_idx).unwrap_or("");
    prefix.eq_ignore_ascii_case("f")
        || prefix.eq_ignore_ascii_case("fr")
        || prefix.eq_ignore_ascii_case("rf")
}

fn is_python_pep695_type_alias(lines: &[String], start_idx: usize) -> Option<String> {
    let first_line = lines.get(start_idx).map_or("", String::as_str);
    let m = PEP695_RE.as_ref()?.captures(first_line)?;
    let full = m.get(0)?;
    let name = m.get(2)?.as_str();
    let delim = m.get(3)?.as_str();
    if delim == "=" {
        return if first_line.as_bytes().get(full.end()) == Some(&b'=') {
            None
        } else {
            Some(name.to_owned())
        };
    }

    // Balanced `[...]` type parameters followed by `=` (not `==`).
    let mut bracket: isize = 0;
    let mut quote: Option<char> = None;
    let max_line = lines
        .len()
        .saturating_sub(1)
        .min(start_idx.saturating_add(8));
    for ln in start_idx..=max_line {
        let text = lines.get(ln).map_or("", String::as_str);
        let mut c = if ln == start_idx { full.end() - 1 } else { 0 };
        while let Some((ch, ch_len)) = next_char_at(text, c) {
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
            if ch == '#' {
                break;
            }
            if ch == '"' || ch == '\'' {
                quote = Some(ch);
                c += 1;
                continue;
            }
            if ch == '[' {
                bracket += 1;
            } else if ch == ']' {
                bracket -= 1;
                if bracket == 0 {
                    let check_end = lines.len().saturating_sub(1).min(ln.saturating_add(2));
                    for a in ln..=check_end {
                        let tail = if a == ln {
                            text.get(c + 1..).unwrap_or("")
                        } else {
                            lines.get(a).map_or("", String::as_str)
                        };
                        let without_comment = tail.split('#').next().unwrap_or("");
                        let trimmed_tail = without_comment.trim_start_matches(is_js_whitespace);
                        if trimmed_tail.is_empty() {
                            continue;
                        }
                        return if trimmed_tail.starts_with('=') && !trimmed_tail.starts_with("==") {
                            Some(name.to_owned())
                        } else {
                            None
                        };
                    }
                    return None;
                }
            }
            c += ch_len;
        }
    }
    None
}

fn parse_python_match_subject(
    lines: &[String],
    start_idx: usize,
    is_continuation: &[bool],
) -> Option<String> {
    let first_line = lines.get(start_idx).map_or("", String::as_str);
    let m = MATCH_RE.as_ref()?.captures(first_line)?;
    let first_rest = m.get(1).or_else(|| m.get(2)).map_or("", |g| g.as_str());

    let mut chunks: Vec<&str> = vec![first_rest];
    let mut k = start_idx + 1;
    while k < lines.len() && is_continuation.get(k).copied().unwrap_or(false) {
        if let Some(l) = lines.get(k) {
            chunks.push(l.as_str());
        }
        k += 1;
    }

    let mut cleaned = String::new();
    let mut bracket = 0usize;
    let mut quote: Option<char> = None;
    for raw_chunk in chunks {
        let bytes = raw_chunk.as_bytes();
        let mut c = 0usize;
        while let Some((ch, ch_len)) = next_char_at(raw_chunk, c) {
            if let Some(q) = quote {
                cleaned.push(ch);
                if ch == '\\' {
                    if let Some((next_ch, next_len)) = next_char_at(raw_chunk, c + 1) {
                        cleaned.push(next_ch);
                        c += 1 + next_len;
                    } else {
                        c += 1;
                    }
                    continue;
                }
                if ch == q {
                    quote = None;
                }
                c += ch_len;
                continue;
            }
            if ch == '#' {
                break;
            }
            if ch == '"' || ch == '\'' {
                quote = Some(ch);
                cleaned.push(ch);
                c += 1;
                continue;
            }
            if matches!(ch, '(' | '[' | '{') {
                bracket += 1;
            } else if matches!(ch, ')' | ']' | '}') {
                bracket = bracket.saturating_sub(1);
            } else if bracket == 0 && ch == '=' {
                let prev = if c > 0 {
                    bytes.get(c - 1).copied()
                } else {
                    None
                };
                let next = bytes.get(c + 1).copied();
                if !matches!(prev, Some(b'=' | b'!' | b'<' | b'>' | b':')) && next != Some(b'=') {
                    // Assignment (`match = ...`), not a `match <subject>:` statement.
                    return None;
                }
            }
            cleaned.push(ch);
            c += ch_len;
        }
        cleaned.push(' ');
    }

    let trimmed = js_trim(&cleaned);
    let before_colon = trimmed.strip_suffix(':')?;
    if bracket != 0 {
        return None;
    }
    let collapsed = WS_RUN_RE.as_ref().map_or_else(
        || before_colon.to_owned(),
        |re| re.replace_all(before_colon, " ").into_owned(),
    );
    let subject = js_trim(&collapsed);
    if subject.is_empty() || subject.starts_with(['=', ':', ',']) {
        return None;
    }
    Some(slice_safe_chars(subject, 48).to_owned())
}

fn resume_fstring_quote(
    quote: PyQuote,
    active_quote: &mut Option<PyQuote>,
    active_triple_is_fstring: &mut bool,
    active_single_quote: &mut Option<PyQuote>,
    active_single_is_fstring: &mut bool,
) {
    if quote.is_triple() {
        *active_quote = Some(quote);
        *active_triple_is_fstring = true;
    } else {
        *active_single_quote = Some(quote);
        *active_single_is_fstring = true;
    }
}

/// Decode a single-line plain/raw Python string literal, returning `None` for
/// non-literals, concatenation expressions, triple-quoted blocks, or
/// backslash-newline continuations / control characters.
fn extract_python_string_literal(expr: &str) -> Option<String> {
    let s = js_trim(expr);
    let bytes = s.as_bytes();
    let mut idx = 0usize;
    if bytes.len() >= 2
        && matches!(bytes.first().copied(), Some(b'r' | b'R' | b'u' | b'U'))
        && matches!(bytes.get(1).copied(), Some(b'\'' | b'"'))
    {
        idx = 1;
    }
    let q_byte = bytes.get(idx).copied()?;
    let q = match q_byte {
        b'\'' => '\'',
        b'"' => '"',
        _ => return None,
    };
    let triple = if q == '\'' { "'''" } else { "\"\"\"" };
    if s.get(idx..).is_some_and(|rest| rest.starts_with(triple)) {
        return None;
    }
    idx += 1;
    let mut out = String::new();
    while let Some((ch, ch_len)) = next_char_at(s, idx) {
        if ch == '\\'
            && let Some((next_ch, next_len)) = next_char_at(s, idx + 1)
        {
            if next_ch == '\n' || next_ch == '\r' {
                return None;
            }
            out.push(ch);
            out.push(next_ch);
            idx += 1 + next_len;
            continue;
        }
        if ch == q {
            return if idx + 1 == bytes.len() && !out.bytes().any(|b| b <= 0x1f) {
                Some(out)
            } else {
                None
            };
        }
        if matches!(ch, '\n' | '\r' | '\t') {
            return None;
        }
        out.push(ch);
        idx += ch_len;
    }
    None
}

pub(crate) fn match_python_string_start(text: &str, pos: usize) -> Option<PyStringStart> {
    let bytes = text.as_bytes();
    let b = bytes.get(pos).copied()?;
    let mut quote_start: Option<usize> = None;
    let mut is_fstring = false;

    if b == b'\'' || b == b'"' {
        quote_start = Some(pos);
    } else if pos == 0
        || bytes
            .get(pos - 1)
            .is_some_and(|&pb| !pb.is_ascii_alphanumeric() && pb != b'_')
    {
        if let (Some(b0), Some(b1)) = (bytes.get(pos).copied(), bytes.get(pos + 1).copied())
            && matches!(bytes.get(pos + 2).copied(), Some(b'\'' | b'"'))
        {
            let p2 = [b0.to_ascii_lowercase(), b1.to_ascii_lowercase()];
            if matches!(&p2, b"rf" | b"fr" | b"rb" | b"br") {
                quote_start = Some(pos + 2);
                is_fstring = p2[0] == b'f' || p2[1] == b'f';
            }
        }
        if quote_start.is_none() && matches!(bytes.get(pos + 1).copied(), Some(b'\'' | b'"')) {
            let p1 = b.to_ascii_lowercase();
            if matches!(p1, b'r' | b'u' | b'b' | b'f') {
                quote_start = Some(pos + 1);
                is_fstring = p1 == b'f';
            }
        }
    }

    let qs = quote_start?;
    let q_byte = bytes.get(qs).copied()?;
    let rest = text.get(qs..)?;
    if q_byte == b'\'' {
        if rest.starts_with("'''") {
            Some(PyStringStart {
                next_idx: qs + 3,
                quote: PyQuote::TripleSingle,
                is_fstring,
            })
        } else {
            Some(PyStringStart {
                next_idx: qs + 1,
                quote: PyQuote::Single,
                is_fstring,
            })
        }
    } else if rest.starts_with("\"\"\"") {
        Some(PyStringStart {
            next_idx: qs + 3,
            quote: PyQuote::TripleDouble,
            is_fstring,
        })
    } else {
        Some(PyStringStart {
            next_idx: qs + 1,
            quote: PyQuote::Double,
            is_fstring,
        })
    }
}

/// Advance one lexical token inside an active Python string or PEP 701 f-string
/// interpolation frame. Always advances strictly forward (linear time).
pub(crate) fn step_python_lex_frame(text: &str, pos: usize, stack: &mut Vec<PyLexFrame>) -> usize {
    let Some(top_copy) = stack.last().copied() else {
        return text.len();
    };
    let Some((ch, ch_len)) = next_char_at(text, pos) else {
        return text.len();
    };
    let bytes = text.as_bytes();

    match top_copy {
        PyLexFrame::String { quote, is_fstring } => {
            if ch == '\\' && pos + 1 < bytes.len() {
                return advance_escape(text, pos);
            }
            if is_fstring && ch == '{' {
                if bytes.get(pos + 1) == Some(&b'{') {
                    return pos + 2;
                }
                stack.push(PyLexFrame::Expr {
                    brace_depth: 1,
                    paren_depth: 0,
                });
                return pos + 1;
            }
            if is_fstring && ch == '}' && bytes.get(pos + 1) == Some(&b'}') {
                return pos + 2;
            }
            if quote.is_triple() {
                if text
                    .get(pos..)
                    .is_some_and(|rest| rest.starts_with(quote.as_str()))
                {
                    stack.pop();
                    return pos + 3;
                }
                return pos + ch_len;
            }
            if ch == quote.single_char() || ch == '\n' || ch == '\r' {
                stack.pop();
                return pos + 1;
            }
            pos + ch_len
        }
        PyLexFrame::Expr {
            brace_depth,
            paren_depth,
        } => {
            if ch == '#' {
                let mut next = pos + 1;
                while next < bytes.len() && bytes.get(next) != Some(&b'\n') {
                    next += 1;
                }
                return next;
            }
            if let Some(str_start) = match_python_string_start(text, pos) {
                stack.push(PyLexFrame::String {
                    quote: str_start.quote,
                    is_fstring: str_start.is_fstring,
                });
                return str_start.next_idx;
            }
            if brace_depth == 1
                && paren_depth == 0
                && ch == ':'
                && bytes.get(pos + 1) != Some(&b'=')
            {
                let mut spec_depth = 1usize;
                let mut next = pos + 1;
                // Skip optional `[fill]align` (`<`, `>`, `=`, `^`) so fill char `{` or `}`
                // (e.g. `f"{x:{<10}"`) never corrupts `spec_depth`.
                if let Some((fill_ch, fill_len)) = next_char_at(text, next)
                    && fill_ch != '}'
                    && bytes
                        .get(next + fill_len)
                        .copied()
                        .is_some_and(|b| matches!(b, b'<' | b'>' | b'=' | b'^'))
                {
                    next += fill_len + 1;
                }
                while next < bytes.len() && spec_depth > 0 {
                    let Some((sc, sc_len)) = next_char_at(text, next) else {
                        return text.len();
                    };
                    if sc == '\\' && next + 1 < bytes.len() {
                        next = advance_escape(text, next);
                        continue;
                    }
                    if sc == '{' {
                        spec_depth += 1;
                    } else if sc == '}' {
                        spec_depth -= 1;
                    }
                    next += sc_len;
                }
                if spec_depth == 0 {
                    stack.pop();
                }
                return next;
            }
            match ch {
                '(' | '[' => {
                    if let Some(PyLexFrame::Expr {
                        paren_depth: pd, ..
                    }) = stack.last_mut()
                    {
                        *pd += 1;
                    }
                    pos + 1
                }
                ')' | ']' => {
                    if let Some(PyLexFrame::Expr {
                        paren_depth: pd, ..
                    }) = stack.last_mut()
                    {
                        *pd = pd.saturating_sub(1);
                    }
                    pos + 1
                }
                '{' => {
                    if let Some(PyLexFrame::Expr {
                        brace_depth: bd, ..
                    }) = stack.last_mut()
                    {
                        *bd += 1;
                    }
                    pos + 1
                }
                '}' => {
                    if brace_depth <= 1 {
                        stack.pop();
                    } else if let Some(PyLexFrame::Expr {
                        brace_depth: bd, ..
                    }) = stack.last_mut()
                    {
                        *bd -= 1;
                    }
                    pos + 1
                }
                _ => pos + ch_len,
            }
        }
    }
}

/// Split a Python argument list on top-level commas while respecting quotes,
/// PEP 701 f-strings, backslash escapes, and nested `(...)` / `[...]` / `{...}`.
fn split_top_level_python_args(args_text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut lex_stack: Vec<PyLexFrame> = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut k = 0usize;
    let len = args_text.len();

    while k < len {
        if !lex_stack.is_empty() {
            k = step_python_lex_frame(args_text, k, &mut lex_stack);
            continue;
        }
        if let Some(str_start) = match_python_string_start(args_text, k) {
            lex_stack.push(PyLexFrame::String {
                quote: str_start.quote,
                is_fstring: str_start.is_fstring,
            });
            k = str_start.next_idx;
            continue;
        }
        let Some((ch, ch_len)) = next_char_at(args_text, k) else {
            break;
        };
        if matches!(ch, '(' | '[' | '{') {
            depth += 1;
        } else if matches!(ch, ')' | ']' | '}') {
            depth = depth.saturating_sub(1);
        } else if ch == ',' && depth == 0 {
            let seg = js_trim(args_text.get(start..k).unwrap_or(""));
            if !seg.is_empty() {
                parts.push(seg);
            }
            start = k + 1;
        }
        k += ch_len;
    }
    let tail = js_trim(args_text.get(start..).unwrap_or(""));
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn skip_to_line_end(raw_block: &str, i: &mut usize, at_line_start: &mut bool) {
    let bytes = raw_block.as_bytes();
    while *i < bytes.len() && bytes.get(*i) != Some(&b'\n') {
        *i += 1;
    }
    if bytes.get(*i) == Some(&b'\n') {
        *i += 1;
    }
    *at_line_start = true;
}

fn skip_decorator_expression(raw_block: &str, i: &mut usize, at_line_start: &mut bool) {
    let bytes = raw_block.as_bytes();
    let mut lex_stack: Vec<PyLexFrame> = Vec::new();
    let mut expr_depth = 0usize;

    while *i < bytes.len() {
        if !lex_stack.is_empty() {
            *i = step_python_lex_frame(raw_block, *i, &mut lex_stack);
            continue;
        }
        let Some((cur, cur_len)) = next_char_at(raw_block, *i) else {
            break;
        };
        if cur == '\n' {
            *i += 1;
            if expr_depth == 0 {
                *at_line_start = true;
                return;
            }
            continue;
        }
        if cur == '\r' {
            *i += 1;
            if bytes.get(*i) == Some(&b'\n') {
                *i += 1;
            }
            if expr_depth == 0 {
                *at_line_start = true;
                return;
            }
            continue;
        }
        if cur == '#' {
            while *i < bytes.len() && bytes.get(*i) != Some(&b'\n') {
                *i += 1;
            }
            continue;
        }
        if cur == '\\' {
            if bytes.get(*i + 1) == Some(&b'\n') {
                *i += 2;
                continue;
            }
            if bytes.get(*i + 1) == Some(&b'\r') && bytes.get(*i + 2) == Some(&b'\n') {
                *i += 3;
                continue;
            }
            *i += 1;
            continue;
        }
        if let Some(str_start) = match_python_string_start(raw_block, *i) {
            lex_stack.push(PyLexFrame::String {
                quote: str_start.quote,
                is_fstring: str_start.is_fstring,
            });
            *i = str_start.next_idx;
            continue;
        }
        if matches!(cur, '(' | '[' | '{') {
            expr_depth += 1;
        } else if matches!(cur, ')' | ']' | '}') {
            expr_depth = expr_depth.saturating_sub(1);
        }
        *i += cur_len;
    }
    *at_line_start = true;
}

/// Lex line-start Python decorators cleanly: preserves newlines so inline `#`
/// comments terminate at EOL, ignores `@` tokens inside strings/comments/PEP 614
/// multiline subscript expressions, and supports PEP 701 same-quote f-strings.
fn parse_python_decorators(raw_block: &str) -> Vec<ParsedDecorator> {
    let bytes = raw_block.as_bytes();
    let mut parsed = Vec::new();
    let mut i = 0usize;
    let mut at_line_start = true;

    while i < bytes.len() {
        let Some((ch, _)) = next_char_at(raw_block, i) else {
            break;
        };
        if ch == '\n' || ch == '\r' {
            i += 1;
            at_line_start = true;
            continue;
        }
        if ch == ' ' || ch == '\t' {
            i += 1;
            continue;
        }
        if ch == '#' {
            skip_to_line_end(raw_block, &mut i, &mut at_line_start);
            continue;
        }
        if !at_line_start || ch != '@' {
            at_line_start = false;
            skip_decorator_expression(raw_block, &mut i, &mut at_line_start);
            continue;
        }

        i += 1; // skip '@'
        while matches!(bytes.get(i).copied(), Some(b' ' | b'\t')) {
            i += 1;
        }
        let name_start = i;
        while let Some((nc, nc_len)) = next_char_at(raw_block, i) {
            if nc == '(' || nc == '#' || nc == '\n' || nc == '\r' {
                break;
            }
            if !(nc.is_ascii_alphanumeric() || nc == '_' || nc == '.' || is_js_whitespace(nc)) {
                break;
            }
            i += nc_len;
        }
        let compact_name: String = raw_block
            .get(name_start..i)
            .unwrap_or("")
            .chars()
            .filter(|&c| !is_js_whitespace(c))
            .collect();
        if !DECORATOR_NAME_RE
            .as_ref()
            .is_some_and(|re| re.is_match(&compact_name))
        {
            skip_decorator_expression(raw_block, &mut i, &mut at_line_start);
            continue;
        }

        while matches!(bytes.get(i).copied(), Some(b' ' | b'\t')) {
            i += 1;
        }
        let next_b = bytes.get(i).copied();
        if next_b != Some(b'(') {
            if matches!(next_b, None | Some(b'\n' | b'\r' | b'#')) {
                parsed.push(ParsedDecorator {
                    name: compact_name,
                    args: None,
                });
            }
            skip_decorator_expression(raw_block, &mut i, &mut at_line_start);
            continue;
        }

        i += 1; // skip '('
        let mut paren_depth = 1usize;
        let mut lex_stack: Vec<PyLexFrame> = Vec::new();
        let mut arg_chunks: Vec<&str> = Vec::new();
        let mut seg_start = i;
        let mut closed = false;

        while i < bytes.len() && paren_depth > 0 {
            if !lex_stack.is_empty() {
                i = step_python_lex_frame(raw_block, i, &mut lex_stack);
                continue;
            }
            let Some((cur, cur_len)) = next_char_at(raw_block, i) else {
                break;
            };
            if cur == '#' {
                if let Some(seg) = raw_block.get(seg_start..i) {
                    arg_chunks.push(seg);
                }
                while i < bytes.len() && bytes.get(i) != Some(&b'\n') {
                    i += 1;
                }
                if bytes.get(i) == Some(&b'\n') {
                    arg_chunks.push("\n");
                    i += 1;
                }
                seg_start = i;
                continue;
            }
            if let Some(str_start) = match_python_string_start(raw_block, i) {
                lex_stack.push(PyLexFrame::String {
                    quote: str_start.quote,
                    is_fstring: str_start.is_fstring,
                });
                i = str_start.next_idx;
                continue;
            }
            if cur == '(' {
                paren_depth += 1;
            } else if cur == ')' {
                paren_depth -= 1;
                if paren_depth == 0 {
                    if let Some(seg) = raw_block.get(seg_start..i) {
                        arg_chunks.push(seg);
                    }
                    i += 1;
                    closed = true;
                    break;
                }
            }
            i += cur_len;
        }

        if closed {
            parsed.push(ParsedDecorator {
                name: compact_name,
                args: Some(arg_chunks.concat()),
            });
        }
        skip_decorator_expression(raw_block, &mut i, &mut at_line_start);
    }

    parsed
}

/// Extract route metadata from Flask/FastAPI decorators or `@dataclass` /
/// `@pytest.fixture` tags on lines above a Python function or class.
fn extract_python_decorator_detail(
    lines: &[String],
    from_idx: usize,
    to_idx: usize,
) -> Option<String> {
    if from_idx >= to_idx {
        return None;
    }
    let block = lines.get(from_idx..to_idx)?.join("\n");
    let decorators = parse_python_decorators(&block);
    if decorators.is_empty() {
        return None;
    }

    let mut tags: Vec<String> = Vec::new();
    for dec in &decorators {
        let Some(dec_args) = dec.args.as_deref() else {
            continue;
        };
        let Some(route_match) = ROUTE_DEC_RE.as_ref().and_then(|re| re.captures(&dec.name)) else {
            continue;
        };
        let (Some(receiver_m), Some(verb_m)) = (route_match.get(1), route_match.get(2)) else {
            continue;
        };
        let receiver = receiver_m.as_str();
        if receiver == "cache" || receiver.split('.').any(is_non_route_receiver_segment) {
            continue;
        }

        let top_args = split_top_level_python_args(dec_args);
        let mut route_path: Option<String> = None;
        let mut kw_methods_expr: Option<&str> = None;

        for &arg in &top_args {
            if route_path.is_none()
                && let Some(path_kw) = PATH_KW_RE.as_ref().and_then(|re| re.captures(arg))
                && let Some(val_m) = path_kw.get(1)
            {
                route_path = extract_python_string_literal(val_m.as_str());
            }
            if kw_methods_expr.is_none()
                && let Some(methods_kw) = METHODS_KW_RE.as_ref().and_then(|re| re.captures(arg))
                && let Some(val_m) = methods_kw.get(1)
            {
                kw_methods_expr = Some(val_m.as_str());
            }
        }
        if route_path.is_none()
            && let Some(&first_arg) = top_args.first()
            && !KW_ARG_RE.as_ref().is_some_and(|re| re.is_match(first_arg))
        {
            route_path = extract_python_string_literal(first_arg);
        }
        let Some(rp) = route_path.filter(|p| p.starts_with('/')) else {
            continue;
        };

        let display_path = if utf16_len(&rp) > MAX_ROUTE_PATH_LEN {
            format!("{}...", slice_safe_chars(&rp, MAX_ROUTE_PATH_LEN - 3))
        } else {
            rp
        };

        let verb = verb_m.as_str();
        let mut method_label = if verb == "route" || verb == "api_route" {
            String::new()
        } else {
            verb.to_ascii_uppercase()
        };
        if method_label.is_empty()
            && let Some(expr) = kw_methods_expr
        {
            let inner = expr.get(1..expr.len().saturating_sub(1)).unwrap_or("");
            let methods: Vec<String> = split_top_level_python_args(inner)
                .into_iter()
                .filter_map(extract_python_string_literal)
                .filter(|val| !val.is_empty() && val.bytes().all(|b| b.is_ascii_alphabetic()))
                .map(|val| val.to_ascii_uppercase())
                .collect();
            if !methods.is_empty() {
                method_label = methods.join("|");
            }
        }
        if method_label.is_empty() {
            tags.push(format!("route {display_path}"));
        } else {
            tags.push(format!("route {method_label} {display_path}"));
        }
        if tags.len() >= 2 {
            break;
        }
    }

    if tags.is_empty() {
        for dec in &decorators {
            if dec.name == "dataclass" || dec.name == "dataclasses.dataclass" {
                tags.push("@dataclass".to_owned());
                break;
            }
            if dec.name == "pytest.fixture" {
                tags.push("@pytest.fixture".to_owned());
                break;
            }
        }
    }

    if tags.is_empty() {
        None
    } else {
        Some(format!("({})", tags.join("; ")))
    }
}

/// Extract Python functions, methods, classes, PEP 695 type aliases, `match`
/// blocks, and decorator metadata (routes, `@dataclass`, `@pytest.fixture`).
pub fn extract_python_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols = Vec::new();

    // Pre-compute whether each line continues the previous logical line: it starts
    // inside a triple-quoted string, inside open brackets (multi-line signatures,
    // calls, literals), inside a Python 3.12+ f-string expression, or after a
    // backslash continuation.
    let mut is_continuation = vec![false; lines.len()];
    let mut in_string_continuation = vec![false; lines.len()];
    let mut active_quote: Option<PyQuote> = None;
    let mut active_triple_is_fstring = false;
    let mut active_single_quote: Option<PyQuote> = None;
    let mut active_single_is_fstring = false;
    let mut bracket_depth = 0usize;
    let mut backslash_continued = false;
    let mut f_expr_stack: Vec<FExprFrame> = Vec::new();

    for (i, line) in lines.iter().enumerate() {
        let in_str_cont =
            active_quote.is_some() || active_single_quote.is_some() || backslash_continued;
        if let Some(slot) = in_string_continuation.get_mut(i) {
            *slot = in_str_cont;
        }
        // In Python, `def`/`async def`/`class` are statements and cannot appear
        // inside open brackets or an f-string expression. Recover from mid-edit
        // unclosed brackets so subsequent symbols in the file are preserved.
        if !in_str_cont
            && (bracket_depth > 0 || !f_expr_stack.is_empty())
            && DEF_CLASS_RE.as_ref().is_some_and(|re| re.is_match(line))
        {
            bracket_depth = 0;
            f_expr_stack.clear();
            let def_indent = indent_of(line);
            for k in (0..i).rev() {
                if in_string_continuation.get(k).copied().unwrap_or(false) {
                    break;
                }
                let prev_line = lines.get(k).map_or("", String::as_str);
                let t = js_trim(prev_line);
                if t.is_empty()
                    || t.starts_with('#')
                    || (t.starts_with('@') && indent_of(prev_line) == def_indent)
                {
                    if let Some(slot) = is_continuation.get_mut(k) {
                        *slot = false;
                    }
                    continue;
                }
                break;
            }
        }
        if let Some(slot) = is_continuation.get_mut(i) {
            *slot = in_str_cont || bracket_depth > 0 || !f_expr_stack.is_empty();
        }
        backslash_continued = false;

        let bytes = line.as_bytes();
        let mut j = 0usize;
        while j < bytes.len() {
            let Some((ch, ch_len)) = next_char_at(line, j) else {
                break;
            };
            if let Some(aq) = active_quote {
                if ch == '\\' {
                    j = advance_escape(line, j);
                    continue;
                }
                if active_triple_is_fstring {
                    if ch == '{' {
                        if bytes.get(j + 1) == Some(&b'{') {
                            j += 2;
                            continue;
                        }
                        f_expr_stack.push(FExprFrame {
                            quote: aq,
                            brace_depth: 1,
                            base_bracket_depth: bracket_depth,
                        });
                        active_quote = None;
                        active_triple_is_fstring = false;
                        j += 1;
                        continue;
                    }
                    if ch == '}' && bytes.get(j + 1) == Some(&b'}') {
                        j += 2;
                        continue;
                    }
                }
                if line
                    .get(j..)
                    .is_some_and(|rest| rest.starts_with(aq.as_str()))
                {
                    active_quote = None;
                    active_triple_is_fstring = false;
                    j += 3;
                    continue;
                }
                j += ch_len;
            } else if let Some(asq) = active_single_quote {
                if ch == '\\' {
                    if j + 1 >= bytes.len() {
                        backslash_continued = true;
                        break;
                    }
                    j = advance_escape(line, j);
                    continue;
                }
                if active_single_is_fstring {
                    if ch == '{' {
                        if bytes.get(j + 1) == Some(&b'{') {
                            j += 2;
                            continue;
                        }
                        f_expr_stack.push(FExprFrame {
                            quote: asq,
                            brace_depth: 1,
                            base_bracket_depth: bracket_depth,
                        });
                        active_single_quote = None;
                        active_single_is_fstring = false;
                        j += 1;
                        continue;
                    }
                    if ch == '}' && bytes.get(j + 1) == Some(&b'}') {
                        j += 2;
                        continue;
                    }
                }
                if ch == asq.single_char() {
                    active_single_quote = None;
                    active_single_is_fstring = false;
                    j += 1;
                    continue;
                }
                j += ch_len;
            } else {
                if ch == '#' {
                    break;
                }
                let rest = line.get(j..).unwrap_or("");
                if rest.starts_with("\"\"\"") || rest.starts_with("'''") {
                    active_quote = Some(if rest.starts_with("\"\"\"") {
                        PyQuote::TripleDouble
                    } else {
                        PyQuote::TripleSingle
                    });
                    active_triple_is_fstring = is_python_fstring_prefix(line, j);
                    j += 3;
                    continue;
                }
                if ch == '"' || ch == '\'' {
                    active_single_quote = Some(if ch == '"' {
                        PyQuote::Double
                    } else {
                        PyQuote::Single
                    });
                    active_single_is_fstring = is_python_fstring_prefix(line, j);
                    j += 1;
                    continue;
                }
                if let Some(top) = f_expr_stack.last().copied() {
                    if top.brace_depth == 1
                        && bracket_depth == top.base_bracket_depth
                        && ch == ':'
                        && bytes.get(j + 1) != Some(&b'=')
                    {
                        // Format spec (e.g. f"{x:'>10}", f"{x:{<10}", or f"{x:{w}}"): scan to matching `}`.
                        let mut spec_depth = 1usize;
                        j += 1;
                        // Skip optional `[fill]align` (`<`, `>`, `=`, `^`) so fill char `{` or `}`
                        // never locks `f_expr_stack`.
                        if let Some((fill_ch, fill_len)) = next_char_at(line, j)
                            && fill_ch != '}'
                            && bytes
                                .get(j + fill_len)
                                .copied()
                                .is_some_and(|b| matches!(b, b'<' | b'>' | b'=' | b'^'))
                        {
                            j += fill_len + 1;
                        }
                        while j < bytes.len() && spec_depth > 0 {
                            let Some((sc, sc_len)) = next_char_at(line, j) else {
                                break;
                            };
                            if sc == '\\' {
                                j = advance_escape(line, j);
                                continue;
                            }
                            if sc == '{' {
                                spec_depth += 1;
                            } else if sc == '}' {
                                spec_depth -= 1;
                            }
                            j += sc_len;
                        }
                        if spec_depth == 0 {
                            f_expr_stack.pop();
                            resume_fstring_quote(
                                top.quote,
                                &mut active_quote,
                                &mut active_triple_is_fstring,
                                &mut active_single_quote,
                                &mut active_single_is_fstring,
                            );
                        }
                        continue;
                    }
                    if ch == '{' {
                        if let Some(top_mut) = f_expr_stack.last_mut() {
                            top_mut.brace_depth += 1;
                        }
                        bracket_depth += 1;
                        j += 1;
                        continue;
                    }
                    if ch == '}' {
                        if top.brace_depth == 1 {
                            f_expr_stack.pop();
                            resume_fstring_quote(
                                top.quote,
                                &mut active_quote,
                                &mut active_triple_is_fstring,
                                &mut active_single_quote,
                                &mut active_single_is_fstring,
                            );
                            j += 1;
                            continue;
                        }
                        if let Some(top_mut) = f_expr_stack.last_mut() {
                            top_mut.brace_depth -= 1;
                        }
                        bracket_depth = bracket_depth.saturating_sub(1);
                        j += 1;
                        continue;
                    }
                }
                if matches!(ch, '(' | '[' | '{') {
                    bracket_depth += 1;
                } else if matches!(ch, ')' | ']' | '}') {
                    bracket_depth = bracket_depth.saturating_sub(1);
                } else if ch == '\\' && j + 1 == bytes.len() {
                    backslash_continued = true;
                }
                j += ch_len;
            }
        }
        // Single-line string without trailing backslash does not span lines in Python.
        if active_single_quote.is_some() && !backslash_continued {
            active_single_quote = None;
            active_single_is_fstring = false;
        }
    }

    let mut raw: Vec<PyRawEntry> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if is_continuation.get(i).copied().unwrap_or(false) {
            continue;
        }
        let indent = indent_of(line);

        if let Some(m) = DEF_CLASS_RE.as_ref().and_then(|re| re.captures(line))
            && let (Some(kw_m), Some(name_m)) = (m.get(2), m.get(3))
        {
            raw.push(PyRawEntry {
                indent,
                raw_kind: if kw_m.as_str() == "class" {
                    PyRawKind::Class
                } else {
                    PyRawKind::Callable
                },
                name: name_m.as_str().to_owned(),
                def_idx: i,
                is_suite_block: true,
            });
            continue;
        }

        if let Some(type_alias_name) = is_python_pep695_type_alias(lines, i) {
            raw.push(PyRawEntry {
                indent,
                raw_kind: PyRawKind::Type,
                name: type_alias_name,
                def_idx: i,
                is_suite_block: false,
            });
            continue;
        }

        if let Some(match_subj) = parse_python_match_subject(lines, i, &is_continuation) {
            raw.push(PyRawEntry {
                indent,
                raw_kind: PyRawKind::Match,
                name: match_subj,
                def_idx: i,
                is_suite_block: true,
            });
        }
    }

    let mut suite_stack: Vec<SuiteFrame> = Vec::new();

    for (idx, item) in raw.iter().enumerate() {
        while let Some(top) = suite_stack.last() {
            if item.def_idx + 1 > top.end_line || item.indent <= top.indent {
                suite_stack.pop();
            } else {
                break;
            }
        }

        let mut start_idx = item.def_idx;
        if matches!(item.raw_kind, PyRawKind::Class | PyRawKind::Callable) {
            // Decorators directly above the def/class belong to the symbol.
            let min_j = idx
                .checked_sub(1)
                .and_then(|p| raw.get(p))
                .map_or(0, |r| r.def_idx + 1);
            for j in (min_j..item.def_idx).rev() {
                let candidate = lines.get(j).map_or("", String::as_str);
                if is_continuation.get(j).copied().unwrap_or(false) || js_trim(candidate).is_empty()
                {
                    continue;
                }
                let trimmed = candidate.trim_start_matches(is_js_whitespace);
                if trimmed.starts_with('#') {
                    continue;
                }
                if !trimmed.starts_with('@') || indent_of(candidate) != item.indent {
                    break;
                }
                start_idx = j;
            }
        }

        let mut end_idx = item.def_idx;
        if item.is_suite_block {
            end_idx = lines.len().saturating_sub(1);
            for (offset, l) in lines
                .get(item.def_idx + 1..)
                .unwrap_or(&[])
                .iter()
                .enumerate()
            {
                let j = item.def_idx + 1 + offset;
                if is_continuation.get(j).copied().unwrap_or(false) {
                    continue;
                }
                let trimmed = js_trim(l);
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if indent_of(l) <= item.indent {
                    end_idx = j - 1;
                    break;
                }
            }
            // Trailing blank lines and comments at or left of the def indent introduce
            // what follows, not this body.
            while end_idx > item.def_idx {
                let candidate = lines.get(end_idx).map_or("", String::as_str);
                let trimmed = js_trim(candidate);
                let is_outer_comment = !is_continuation.get(end_idx).copied().unwrap_or(false)
                    && trimmed.starts_with('#')
                    && indent_of(candidate) <= item.indent;
                if !trimmed.is_empty() && !is_outer_comment {
                    break;
                }
                end_idx -= 1;
            }
        } else {
            while end_idx + 1 < lines.len()
                && is_continuation.get(end_idx + 1).copied().unwrap_or(false)
            {
                end_idx += 1;
            }
        }

        let in_class = suite_stack
            .iter()
            .rev()
            .find(|s| matches!(s.kind, "class" | "function" | "method"))
            .is_some_and(|s| s.kind == "class");
        let final_kind: &'static str = match item.raw_kind {
            PyRawKind::Class => "class",
            PyRawKind::Callable => {
                if in_class {
                    "method"
                } else {
                    "function"
                }
            }
            PyRawKind::Type => "type",
            PyRawKind::Match => "match",
        };
        let depth = if suite_stack.is_empty() {
            usize::from(item.indent > 0)
        } else {
            suite_stack.len().min(2)
        };

        let detail = if matches!(item.raw_kind, PyRawKind::Class | PyRawKind::Callable) {
            extract_python_decorator_detail(lines, start_idx, item.def_idx)
        } else {
            None
        };
        symbols.push(SymbolEntry {
            kind: final_kind.to_owned(),
            name: item.name.clone(),
            start_line: start_idx + 1,
            end_line: end_idx + 1,
            depth,
            detail,
        });

        if item.is_suite_block {
            suite_stack.push(SuiteFrame {
                kind: final_kind,
                indent: item.indent,
                end_line: end_idx + 1,
            });
        }
    }

    symbols
}

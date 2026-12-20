use crate::outliners::lex::{advance_escape, next_char_at};
use crate::utils::utf16::{is_js_whitespace, js_trim, slice_safe_chars};

use super::{MATCH_RE, PEP695_RE, WS_RUN_RE};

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
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Single => "'",
            Self::Double => "\"",
            Self::TripleSingle => "'''",
            Self::TripleDouble => "\"\"\"",
        }
    }

    #[inline]
    pub(super) fn single_char(self) -> char {
        match self {
            Self::Single | Self::TripleSingle => '\'',
            Self::Double | Self::TripleDouble => '"',
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct FExprFrame {
    pub(super) quote: PyQuote,
    pub(super) brace_depth: usize,
    pub(super) base_bracket_depth: usize,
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
    FormatSpec,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PyStringStart {
    pub(crate) next_idx: usize,
    pub(crate) quote: PyQuote,
    pub(crate) is_fstring: bool,
}

pub(super) fn is_python_pep695_type_alias(lines: &[String], start_idx: usize) -> Option<String> {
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

pub(super) fn parse_python_match_subject(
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

pub(super) fn resume_fstring_quote(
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
pub(super) fn extract_python_string_literal(expr: &str) -> Option<String> {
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
                if let Some(last) = stack.last_mut() {
                    *last = PyLexFrame::FormatSpec;
                }
                let mut next = pos + 1;
                // Skip optional `[fill]align` (`<`, `>`, `=`, `^`) so fill char `{` or `}`
                // (e.g. `f"{x:{<10}"`) never starts a nested replacement field.
                if let Some((fill_ch, fill_len)) = next_char_at(text, next)
                    && fill_ch != '}'
                    && bytes
                        .get(next + fill_len)
                        .copied()
                        .is_some_and(|b| matches!(b, b'<' | b'>' | b'=' | b'^'))
                {
                    next += fill_len + 1;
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
        PyLexFrame::FormatSpec => match ch {
            '{' => {
                if bytes.get(pos + 1) == Some(&b'{') {
                    pos + 2
                } else {
                    stack.push(PyLexFrame::Expr {
                        brace_depth: 1,
                        paren_depth: 0,
                    });
                    pos + 1
                }
            }
            '}' => {
                stack.pop();
                pos + 1
            }
            _ => pos + ch_len,
        },
    }
}

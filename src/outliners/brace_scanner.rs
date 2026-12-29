//! Brace, bracket, comment, string, and regex scanner shared across language outliners
//! (`src/tools/outliners/brace-scanner.ts`).

use crate::utils::utf16::{ceil_boundary, floor_boundary, is_js_whitespace};

use super::types::{BraceLang, ScanState};

/// Per-line memoization for [`find_closing_regex_slash_on_line`] so adversarial lines
/// with repeated unclosed character classes (e.g. `"return /[".repeat(6600)`)
/// stay strictly O(N) instead of re-scanning to EOL on every `/`.
#[derive(Debug, Clone, Default)]
pub struct LineRegexCache {
    /// Flat sorted `[start0, end0, start1, end1, ...]` byte-offset intervals of `[...]`
    /// classes visited during a prior failed scan on this line.
    failed_classes: Vec<usize>,
    cursor: usize,
    no_close_out_from: usize,
}

/// Create a new [`LineRegexCache`] bounded by `line_end` (UTF-8 byte offset).
#[must_use]
pub fn create_line_regex_cache(line_end: usize) -> LineRegexCache {
    LineRegexCache {
        failed_classes: Vec::new(),
        cursor: 0,
        no_close_out_from: line_end,
    }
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
fn is_ws_char(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n' | '\x0C' | '\x0B' | '\u{00A0}')
}

#[inline]
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

#[inline]
fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$'
}

#[inline]
fn prev_non_ws(line: &str, start: usize, end: usize) -> Option<(usize, char)> {
    let slice = line.get(start..end)?;
    for (rel, ch) in slice.char_indices().rev() {
        if !is_ws_char(ch) {
            return Some((start + rel, ch));
        }
    }
    None
}

/// Return the last non-whitespace character before `end` on the same line without
/// scanning the entire line prefix.
#[inline]
fn prev_non_ws_before_line_start(text: &str, end: usize) -> Option<char> {
    let prefix = text.get(..end.min(text.len()))?;
    for ch in prefix.chars().rev() {
        if ch == '\n' {
            return None;
        }
        if !is_ws_char(ch) {
            return Some(ch);
        }
    }
    None
}

/// Return whether a `/` at byte offset `slash_idx` starts a JS/TS regex literal
/// rather than a division operator.
#[must_use]
pub fn is_regex_start_context(line: &str, slash_idx: usize, line_start: usize) -> bool {
    let start = ceil_boundary(line, line_start.min(line.len()));
    let end = floor_boundary(line, slash_idx.min(line.len()));
    if end <= start {
        return true;
    }

    let Some((j, prev)) = prev_non_ws(line, start, end) else {
        return true;
    };

    if prev == '!' {
        // TypeScript postfix non-null assertion (`arr[0]! / 2`, `fn()! / n`, `x! / y`)
        // is a value, not unary `!`.
        if let Some((_, bc)) = prev_non_ws(line, start, j)
            && (is_ident_char(bc) || matches!(bc, ')' | ']' | '\'' | '`' | '"'))
        {
            return false;
        }
        return true;
    }

    if (prev == '+' || prev == '-') && j > start {
        let prev_byte = if prev == '+' { b'+' } else { b'-' };
        if line.as_bytes().get(j - 1) == Some(&prev_byte) {
            // Postfix `i++ / 2` or `i-- / 2` ends an expression.
            if let Some((_, bc)) = prev_non_ws(line, start, j - 1)
                && (is_ident_char(bc) || matches!(bc, ')' | ']'))
            {
                return false;
            }
        }
    }

    if matches!(
        prev,
        '=' | '('
            | ','
            | ':'
            | '!'
            | '['
            | '&'
            | '|'
            | '?'
            | '{'
            | '}'
            | ';'
            | '~'
            | '+'
            | '-'
            | '*'
            | '%'
            | '^'
            | '<'
            | '>'
    ) {
        return true;
    }

    // Check preceding keyword (return, case, throw, in, of, typeof, void, delete, new).
    if !is_ident_char(prev) {
        return false;
    }
    let bytes = line.as_bytes();
    let mut k = j;
    while k > start && bytes.get(k - 1).is_some_and(|&b| is_ident_byte(b)) {
        k -= 1;
    }
    let word = line.get(k..=j).unwrap_or("");
    let is_keyword = matches!(
        word,
        "return"
            | "case"
            | "throw"
            | "in"
            | "of"
            | "typeof"
            | "void"
            | "delete"
            | "new"
            | "await"
            | "yield"
            | "else"
            | "do"
    );
    if !is_keyword {
        return false;
    }
    // Property names such as `obj.await / 2` or `1..await / 2` are values, not keyword operators.
    // Only reject spread `...await` (three dots) or treat single/numeric-float-property `.` as member access.
    if let Some((dot_idx, '.')) = prev_non_ws(line, start, k) {
        let is_spread = prev_non_ws(line, start, dot_idx).is_some_and(|(d2, c2)| {
            c2 == '.' && prev_non_ws(line, start, d2).is_some_and(|(_, c3)| c3 == '.')
        });
        if !is_spread {
            return false;
        }
    }
    prev_non_ws(line, start, k).is_none_or(|(_, c)| c != '#')
}

/// Find the closing `/` byte offset of a JS/TS regex literal starting at `open_slash_idx`
/// before `line_end`.
///
/// When `cache` is passed across monotonic left-to-right queries on the same line,
/// total work across the entire line is guaranteed O(line length).
#[must_use]
pub fn find_closing_regex_slash_on_line(
    text: &str,
    open_slash_idx: usize,
    line_end: usize,
    mut cache: Option<&mut LineRegexCache>,
) -> Option<usize> {
    let end = line_end.min(text.len());
    let scan_start = open_slash_idx.saturating_add(1);

    if let Some(c) = cache.as_deref()
        && scan_start >= c.no_close_out_from
    {
        return None;
    }

    let mut enclosing_fail_end: Option<usize> = None;
    if let Some(c) = cache.as_deref_mut()
        && !c.failed_classes.is_empty()
    {
        while c.cursor + 1 < c.failed_classes.len()
            && c.failed_classes
                .get(c.cursor + 1)
                .is_some_and(|&e| e <= open_slash_idx)
        {
            c.cursor += 2;
        }
        if let (Some(&cs), Some(&ce)) = (
            c.failed_classes.get(c.cursor),
            c.failed_classes.get(c.cursor + 1),
        ) && open_slash_idx >= cs
            && open_slash_idx < ce
        {
            enclosing_fail_end = Some(ce);
        }
    }

    let has_cache = cache.is_some();
    let mut escaped = false;
    let mut in_class = false;
    let mut class_start = 0usize;
    let mut local_classes: Vec<usize> = Vec::new();
    let bytes = text.as_bytes();

    for (offset, &b) in bytes.get(scan_start..end).unwrap_or(&[]).iter().enumerate() {
        let i = scan_start + offset;
        if let Some(ef) = enclosing_fail_end
            && !in_class
            && i >= ef
        {
            return None;
        }
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            continue;
        }
        if in_class {
            if b == b']' {
                in_class = false;
                if has_cache && enclosing_fail_end.is_none() {
                    local_classes.push(class_start);
                    local_classes.push(i);
                }
            }
            continue;
        }
        if b == b'[' {
            if enclosing_fail_end.is_some() {
                return None;
            }
            in_class = true;
            class_start = i;
            continue;
        }
        if b == b'/' {
            // AR-22: Reject a JSX closing-tag slash inside a regex candidate opened after `>`
            // so JSX text like `<span>/</span>` or `<span>/ {x} </span>` does not pair `/`
            // with `</span>`. Slashes inside regex character classes (e.g. `/[</{]/`) and
            // other regex content do not precede a JSX tag name and stay valid.
            if i > 0
                && bytes.get(i - 1) == Some(&b'<')
                && bytes
                    .get(i + 1)
                    .is_some_and(|&next| next == b'>' || is_ident_byte(next))
                && prev_non_ws_before_line_start(text, open_slash_idx).is_some_and(|ch| ch == '>')
            {
                return None;
            }
            return Some(i);
        }
    }

    if let Some(c) = cache
        && enclosing_fail_end.is_none()
    {
        if in_class {
            local_classes.push(class_start);
            local_classes.push(end);
        }
        if !local_classes.is_empty() {
            c.failed_classes.extend(local_classes);
        } else if scan_start < c.no_close_out_from {
            c.no_close_out_from = scan_start;
        }
    }

    None
}

/// Return whether a regex literal opened at `open_slash_idx` closes on `line`.
#[must_use]
pub fn has_closing_regex_slash_on_line(
    line: &str,
    open_slash_idx: usize,
    cache: Option<&mut LineRegexCache>,
) -> bool {
    find_closing_regex_slash_on_line(line, open_slash_idx, line.len(), cache).is_some()
}

/// Return whether `/` at `slash_idx` is the slash in a JSX self-closing `/>` tag.
#[must_use]
pub fn is_jsx_self_closing_slash(line: &str, slash_idx: usize, line_start: usize) -> bool {
    let bytes = line.as_bytes();
    if bytes.get(slash_idx.saturating_add(1)) != Some(&b'>') {
        return false;
    }
    let start = ceil_boundary(line, line_start.min(line.len()));
    let end = floor_boundary(line, slash_idx.min(line.len()));
    // JSX self-closing `/>` only reaches regex-start context after `}` (e.g. `<Icon s={1} />`)
    // or on a continuation line (`  />`); regex literals like `/>/g` or `/>}/` follow `(`, `=`, `return`, etc.
    if let Some(slice) = line.get(start..end)
        && let Some(prev_ch) = slice.chars().rev().find(|&c| !is_js_whitespace(c))
        && prev_ch != '}'
    {
        return false;
    }
    let after_gt = slash_idx.saturating_add(2);
    match bytes.get(after_gt).copied() {
        None
        | Some(
            b' ' | b'\t' | b'\r' | b'\n' | b'<' | b')' | b']' | b',' | b';' | b':' | b'&' | b'|',
        ) => true,
        Some(b'}') => bytes.get(after_gt + 1) != Some(&b'/'),
        Some(_) => false,
    }
}

/// Summary of brace/paren/bracket counts and trailing code token found on a single line.
#[derive(Debug, Clone, Default)]
pub struct BraceScanResult {
    pub open: usize,
    pub close: usize,
    pub open_paren: usize,
    pub close_paren: usize,
    pub open_bracket: usize,
    pub close_bracket: usize,
    pub ends_with_semi: bool,
    pub last_code_char: Option<char>,
    pub last_top_open_idx: Option<usize>,
}

/// Scan a single line for braces, parens, and brackets while updating multiline `state`.
///
/// For `BraceLang::Rust`, `state.rust_raw_hashes` stores `0` when outside a raw string
/// literal and `n + 1` when inside a raw string delimited by `n` `#` characters
/// (so `r"..."` is encoded as `1` and `r#"..."#` as `2`).
#[optimize(speed)]
pub(crate) fn scan_braces_on_line(
    line: &str,
    state: &mut ScanState,
    lang: BraceLang,
    ignore_braces_in_parens_before_open: bool,
    already_seen_open: bool,
) -> BraceScanResult {
    let mut open = 0usize;
    let mut close = 0usize;
    let mut open_paren = 0usize;
    let mut close_paren = 0usize;
    let mut open_bracket = 0usize;
    let mut close_bracket = 0usize;
    let mut paren_depth = state.paren_depth;
    let mut bracket_depth = state.bracket_depth;
    let mut angle_depth = if ignore_braces_in_parens_before_open && lang == BraceLang::Js {
        state.angle_depth
    } else {
        0
    };
    let mut seen_open = already_seen_open;
    let mut in_single = false;
    let mut in_double = lang == BraceLang::Rust && state.in_double_string;
    let mut escape = false;
    let mut last_code_char: Option<char> = None;
    let mut last_top_open_idx: Option<usize> = None;
    let mut regex_cache: Option<LineRegexCache> = None;

    // Keep `block_comment_depth` and `in_block_comment` synchronized even if a caller
    // mutated `in_block_comment` directly.
    if state.in_block_comment && state.block_comment_depth == 0 {
        state.block_comment_depth = 1;
    } else if !state.in_block_comment && state.block_comment_depth > 0 {
        state.block_comment_depth = 0;
    }

    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let Some((ch, ch_len)) = next_char_at(line, i) else {
            break;
        };
        let next_byte = bytes.get(i + ch_len).copied();

        if state.block_comment_depth > 0 {
            if lang == BraceLang::Rust && ch == '/' && next_byte == Some(b'*') {
                state.block_comment_depth += 1;
                i += 2;
                continue;
            }
            if ch == '*' && next_byte == Some(b'/') {
                state.block_comment_depth -= 1;
                state.in_block_comment = state.block_comment_depth > 0;
                i += 2;
                continue;
            }
            i += ch_len;
            continue;
        }

        if lang == BraceLang::Rust && state.rust_raw_hashes > 0 {
            if ch == '"' {
                let needed = state.rust_raw_hashes - 1;
                let mut matched_hashes = true;
                for h in 0..needed {
                    if bytes.get(i + 1 + h) != Some(&b'#') {
                        matched_hashes = false;
                        break;
                    }
                }
                if matched_hashes {
                    state.rust_raw_hashes = 0;
                    i += needed + 1;
                    last_code_char = Some('"');
                    continue;
                }
            }
            i += ch_len;
            continue;
        }

        if escape {
            escape = false;
            i += ch_len;
            continue;
        }

        if state.in_backtick {
            if ch == '\\' && lang != BraceLang::Go {
                escape = true;
            } else if ch == '`' {
                state.in_backtick = false;
                last_code_char = Some('`');
            } else if lang == BraceLang::Js && ch == '$' && next_byte == Some(b'{') {
                state.in_backtick = false;
                state.template_expr_stack.push(0);
                i += 2;
                continue;
            }
            i += ch_len;
            continue;
        }

        if in_single {
            if ch == '\\' {
                escape = true;
            } else if ch == '\'' {
                in_single = false;
                last_code_char = Some('\'');
            }
            i += ch_len;
            continue;
        }

        if in_double {
            if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_double = false;
                last_code_char = Some('"');
            }
            i += ch_len;
            continue;
        }

        // Comments
        if lang == BraceLang::Shell && ch == '#' {
            let prev_ch = line.get(..i).and_then(|s| s.chars().next_back());
            if prev_ch
                .is_none_or(|p| is_js_whitespace(p) || matches!(p, ';' | '&' | '|' | '(' | ')'))
            {
                break;
            }
        }
        if matches!(
            lang,
            BraceLang::Js | BraceLang::C | BraceLang::Go | BraceLang::Rust
        ) && ch == '/'
            && next_byte == Some(b'/')
        {
            break;
        }
        // SCSS/Less `//` line comments only start at line start, after whitespace, or after `;`/`{`/`}`
        // so CSS `url(//cdn.example.com/a.png)` and `url(https://...)` are never truncated.
        if lang == BraceLang::Css && ch == '/' && next_byte == Some(b'/') {
            let prev_ch = line.get(..i).and_then(|s| s.chars().next_back());
            if prev_ch.is_none_or(|p| is_js_whitespace(p) || matches!(p, ';' | '{' | '}')) {
                break;
            }
        }
        if matches!(
            lang,
            BraceLang::Js | BraceLang::C | BraceLang::Go | BraceLang::Rust | BraceLang::Css
        ) && ch == '/'
            && next_byte == Some(b'*')
        {
            state.block_comment_depth = state.block_comment_depth.saturating_add(1);
            state.in_block_comment = true;
            i += 2;
            continue;
        }

        // Regex literal (JS/TS only); never treat JSX closing `</Tag>`, self-closing `/>`,
        // or single-slash division as regex.
        if lang == BraceLang::Js
            && ch == '/'
            && next_byte != Some(b'/')
            && next_byte != Some(b'*')
            && (i == 0 || bytes.get(i - 1) != Some(&b'<'))
            && !is_jsx_self_closing_slash(line, i, 0)
            && is_regex_start_context(line, i, 0)
        {
            let cache = regex_cache.get_or_insert_with(|| create_line_regex_cache(bytes.len()));
            if let Some(close_slash) =
                find_closing_regex_slash_on_line(line, i, bytes.len(), Some(cache))
            {
                i = close_slash + 1;
                last_code_char = Some('/');
                continue;
            }
        }

        // Rust raw strings: r"...", r#"..."#, br#"..."#, cr#"..."#
        if lang == BraceLang::Rust
            && (ch == 'r' || (matches!(ch, 'b' | 'c') && next_byte == Some(b'r')))
        {
            let prev_is_word_or_quote = i > 0
                && bytes
                    .get(i - 1)
                    .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'\'');
            if !prev_is_word_or_quote {
                let r_idx = if ch == 'r' { i } else { i + 1 };
                let mut hash_end = r_idx + 1;
                while bytes.get(hash_end) == Some(&b'#') {
                    hash_end += 1;
                }
                if bytes.get(hash_end) == Some(&b'"') {
                    state.rust_raw_hashes = (hash_end - (r_idx + 1)) + 1;
                    i = hash_end + 1;
                    continue;
                }
            }
        }

        if ch == '\'' && lang != BraceLang::Json {
            // In Rust, `'a` / `'static` are lifetimes, not character literals;
            // only treat `'c'` or `'\...'` as char literals.
            if lang == BraceLang::Rust {
                let is_char_lit = next_byte == Some(b'\\')
                    || next_char_at(line, i + 1)
                        .is_some_and(|(_, nlen)| bytes.get(i + 1 + nlen) == Some(&b'\''));
                if is_char_lit {
                    in_single = true;
                }
                i += 1;
                continue;
            }
            in_single = true;
            i += 1;
            continue;
        }
        if ch == '"' {
            in_double = true;
            i += 1;
            continue;
        }
        if ch == '`' && matches!(lang, BraceLang::Js | BraceLang::C | BraceLang::Go) {
            state.in_backtick = true;
            i += 1;
            continue;
        }

        let prev_byte = if i > 0 {
            bytes.get(i - 1).copied()
        } else {
            None
        };
        let in_header_group = ignore_braces_in_parens_before_open
            && !seen_open
            && (paren_depth > 0
                || (matches!(lang, BraceLang::Go | BraceLang::Rust) && bracket_depth > 0)
                || (lang == BraceLang::Js && angle_depth > 0));

        match ch {
            '{' => {
                if let Some(top) = state.template_expr_stack.last_mut() {
                    *top += 1;
                } else if !in_header_group {
                    if open == close && paren_depth == 0 && bracket_depth == 0 && angle_depth == 0 {
                        last_top_open_idx = Some(i);
                    }
                    open += 1;
                    seen_open = true;
                }
                last_code_char = Some('{');
            }
            '}' => {
                if let Some(&top) = state.template_expr_stack.last() {
                    if top == 0 {
                        state.template_expr_stack.pop();
                        state.in_backtick = true;
                    } else if let Some(top_mut) = state.template_expr_stack.last_mut() {
                        *top_mut = top - 1;
                    }
                } else if !in_header_group {
                    close += 1;
                }
                last_code_char = Some('}');
            }
            '(' => {
                open_paren += 1;
                paren_depth += 1;
                last_code_char = Some('(');
            }
            ')' => {
                close_paren += 1;
                paren_depth = paren_depth.saturating_sub(1);
                last_code_char = Some(')');
            }
            '[' => {
                open_bracket += 1;
                bracket_depth += 1;
                last_code_char = Some('[');
            }
            ']' => {
                close_bracket += 1;
                bracket_depth = bracket_depth.saturating_sub(1);
                last_code_char = Some(']');
            }
            '<' if ignore_braces_in_parens_before_open
                && lang == BraceLang::Js
                && !seen_open
                && paren_depth == 0
                && bracket_depth == 0
                && prev_byte != Some(b'<')
                && !matches!(next_byte, Some(b'<' | b'=')) =>
            {
                angle_depth += 1;
                last_code_char = Some('<');
            }
            '>' if ignore_braces_in_parens_before_open
                && lang == BraceLang::Js
                && !seen_open
                && paren_depth == 0
                && bracket_depth == 0
                && angle_depth > 0
                && prev_byte != Some(b'=') =>
            {
                angle_depth -= 1;
                last_code_char = Some('>');
            }
            _ if !is_js_whitespace(ch) => {
                last_code_char = Some(ch);
            }
            _ => {}
        }

        i += ch_len;
    }

    state.paren_depth = paren_depth;
    state.bracket_depth = bracket_depth;
    if ignore_braces_in_parens_before_open && lang == BraceLang::Js {
        state.angle_depth = angle_depth;
    }
    if lang == BraceLang::Rust {
        state.in_double_string = in_double;
    }

    BraceScanResult {
        open,
        close,
        open_paren,
        close_paren,
        open_bracket,
        close_bracket,
        ends_with_semi: last_code_char == Some(';'),
        last_code_char,
        last_top_open_idx,
    }
}

/// Find the 1-based ending line of a brace-delimited block starting at 0-based `start_idx`
/// and byte column `start_col` on that first line.
#[must_use]
#[optimize(speed)]
pub(crate) fn find_brace_block_end_from(
    lines: &[String],
    start_idx: usize,
    start_col: usize,
    lang: BraceLang,
) -> usize {
    let mut depth: isize = 0;
    let mut seen_open = false;
    let mut state = ScanState::default();
    let max_scan = lines.len().min(start_idx.saturating_add(2000));

    for (offset, line) in lines
        .get(start_idx..max_scan)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let i = start_idx + offset;
        let slice = if offset == 0 && start_col > 0 {
            let col = ceil_boundary(line, start_col.min(line.len()));
            line.get(col..).unwrap_or("")
        } else {
            line.as_str()
        };
        let scan = scan_braces_on_line(
            slice,
            &mut state,
            lang,
            matches!(lang, BraceLang::Js | BraceLang::Go | BraceLang::Rust),
            seen_open,
        );
        if scan.open > 0 {
            seen_open = true;
        }
        depth = depth
            .saturating_add(isize::try_from(scan.open).unwrap_or(isize::MAX))
            .saturating_sub(isize::try_from(scan.close).unwrap_or(isize::MAX));
        if seen_open && depth <= 0 {
            // Inline generic return type like `): Promise<{ ok: boolean }>\n{` closes with `>` before body `{`.
            if lang == BraceLang::Js
                && scan.last_code_char == Some('>')
                && i <= start_idx.saturating_add(12)
            {
                seen_open = false;
                depth = 0;
                continue;
            }
            return i + 1;
        }
        if !seen_open
            && state.paren_depth == 0
            && state.bracket_depth == 0
            && state.angle_depth == 0
            && scan.ends_with_semi
        {
            return i + 1;
        }
        // Multiline signature without opening brace after 40 lines.
        if !seen_open && i > start_idx.saturating_add(40) {
            return start_idx + 1;
        }
    }
    if seen_open {
        lines.len().min(max_scan)
    } else {
        start_idx + 1
    }
}

/// Find the 1-based ending line of a brace-delimited block starting at 0-based `start_idx`.
#[must_use]
pub fn find_brace_block_end(lines: &[String], start_idx: usize, lang: BraceLang) -> usize {
    find_brace_block_end_from(lines, start_idx, 0, lang)
}

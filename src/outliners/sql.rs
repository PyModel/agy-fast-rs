//! SQL DDL symbol outliner (port of `src/tools/outliners/sql.ts`).

use std::sync::LazyLock;

use regex::Regex;

use super::types::SymbolEntry;
use crate::utils::utf16::{floor_boundary, is_js_whitespace, js_trim};

const MAX_SQL_HEADER_LINE_CHARS: usize = 512;

static WS_RUN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[\s\u{feff}]+").ok());
static CREATE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?i-u:CREATE)\s+(?:(?:(?i-u:OR)\s+(?i-u:REPLACE)|(?i-u:GLOBAL|LOCAL|TEMP(?:ORARY)?|UNLOGGED|EXTERNAL|VIRTUAL|MATERIALIZED|UNIQUE|FULLTEXT|SPATIAL|CLUSTERED|NONCLUSTERED|TRANSIENT|SECURE))\s+)*((?i-u:TABLE|VIEW|INDEX|FUNCTION|PROCEDURE|TRIGGER|TYPE|SCHEMA|SEQUENCE))(?-u:\b)\s*(.*)$",
    )
    .ok()
});
static CONCURRENTLY_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?i-u:CONCURRENTLY)(?-u:\b)\s*").ok());
static IF_NOT_EXISTS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?i-u:IF)\s+(?i-u:NOT)\s+(?i-u:EXISTS)(?-u:\b)\s*").ok());
static AUTHORIZATION_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?i-u:AUTHORIZATION)(?-u:\b)\s*").ok());
static INDEX_ON_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?i-u:ON)(?-u:\b)\s+").ok());
static ALTER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?i-u:ALTER)\s+(?:(?i-u:FOREIGN)\s+)?(?i-u:TABLE)(?-u:\b)\s*(.*)$").ok()
});
static IF_EXISTS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?i-u:IF)\s+(?i-u:EXISTS)(?-u:\b)\s*").ok());
static ONLY_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?i-u:ONLY)(?-u:\b)\s*").ok());
static GO_TAIL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[\s\u{feff}]*(?:--.*)?$").ok());
static DOLLAR_TAG_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\$(?:[A-Za-z_](?-u:\w)*)?\$").ok());
static BEGIN_TX_SEMI_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^[\s\u{feff}]*(?:TRANSACTION(?-u:\b)|WORK(?-u:\b))?[\s\u{feff}]*;").ok()
});
static END_CASE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[\s\u{feff}]+(?i-u:CASE)(?-u:\b)").ok());
static END_BLOCK_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[\s\u{feff}]+(?i-u:IF|LOOP|WHILE|REPEAT)(?-u:\b)").ok());

#[inline]
fn is_sql_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

#[inline]
fn is_sql_ident_start_byte(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn matches_sql_keyword_at(line: &str, col: usize, kw_upper: &[u8]) -> bool {
    let bytes = line.as_bytes();
    let Some(end) = col.checked_add(kw_upper.len()) else {
        return false;
    };
    let Some(slice) = bytes.get(col..end) else {
        return false;
    };
    if !slice.eq_ignore_ascii_case(kw_upper) {
        return false;
    }
    !bytes.get(end).copied().is_some_and(is_sql_ident_byte)
}

fn strip_sql_comments_for_header(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    let mut quote: Option<char> = None;

    while let Some(ch) = chars.next() {
        let next = chars.peek().copied();
        if let Some(q) = quote {
            out.push(ch);
            if ch == q && next == Some(q) {
                out.push(q);
                let _ = chars.next();
                continue;
            }
            if ch == q {
                quote = None;
            }
            continue;
        }
        if ch == '-' && next == Some('-') {
            while chars.peek().is_some_and(|&c| c != '\n') {
                let _ = chars.next();
            }
            out.push(' ');
            continue;
        }
        if ch == '/' && next == Some('*') {
            let _ = chars.next();
            while let Some(cur) = chars.next() {
                if cur == '*' && chars.peek() == Some(&'/') {
                    let _ = chars.next();
                    break;
                }
            }
            out.push(' ');
            continue;
        }
        if ch == '\'' || ch == '"' || ch == '`' {
            quote = Some(ch);
        }
        out.push(ch);
    }

    out
}

fn extract_sql_qualified_name(rest: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0usize;
    let len = rest.len();

    while i < len && parts.len() < 3 {
        while let Some(ch) = rest.get(i..).and_then(|s| s.chars().next()) {
            if is_js_whitespace(ch) {
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        let Some(ch) = rest.get(i..).and_then(|s| s.chars().next()) else {
            break;
        };

        if ch == '"' || ch == '`' {
            let q = ch;
            i += ch.len_utf8();
            let mut buf = String::new();
            while let Some(cur) = rest.get(i..).and_then(|s| s.chars().next()) {
                let step = cur.len_utf8();
                let next = rest.get(i + step..).and_then(|s| s.chars().next());
                if cur == q && next == Some(q) {
                    buf.push(q);
                    i += step * 2;
                    continue;
                }
                if cur == q {
                    i += step;
                    break;
                }
                buf.push(cur);
                i += step;
            }
            if buf.is_empty() {
                break;
            }
            parts.push(buf);
        } else if ch == '[' {
            i += 1;
            let start = i;
            while let Some(cur) = rest.get(i..).and_then(|s| s.chars().next()) {
                if cur == ']' {
                    break;
                }
                i += cur.len_utf8();
            }
            let buf = js_trim(rest.get(start..i).unwrap_or(""));
            if rest.as_bytes().get(i) == Some(&b']') {
                i += 1;
            }
            if buf.is_empty() {
                break;
            }
            parts.push(buf.to_owned());
        } else if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            i += 1;
            while rest
                .as_bytes()
                .get(i)
                .copied()
                .is_some_and(is_sql_ident_byte)
            {
                i += 1;
            }
            if let Some(seg) = rest.get(start..i) {
                parts.push(seg.to_owned());
            }
        } else {
            break;
        }

        let mut k = i;
        while let Some(ws) = rest.get(k..).and_then(|s| s.chars().next()) {
            if is_js_whitespace(ws) {
                k += ws.len_utf8();
            } else {
                break;
            }
        }
        if rest.as_bytes().get(k) == Some(&b'.') {
            i = k + 1;
        } else {
            break;
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("."))
    }
}

fn strip_prefix_re<'a>(re: Option<&Regex>, text: &'a str) -> &'a str {
    re.and_then(|r| r.find(text))
        .and_then(|m| text.get(m.end()..))
        .unwrap_or(text)
}

fn parse_sql_ddl_header(raw_header: &str) -> Option<(String, String)> {
    let stripped = strip_sql_comments_for_header(raw_header);
    let collapsed = WS_RUN_RE.as_ref().map_or_else(
        || stripped.clone(),
        |re| re.replace_all(&stripped, " ").into_owned(),
    );
    let cleaned = collapsed.trim_start_matches(is_js_whitespace);

    if let Some(caps) = CREATE_RE.as_ref().and_then(|re| re.captures(cleaned))
        && let Some(kind_match) = caps.get(1)
    {
        let kind = kind_match.as_str().to_ascii_lowercase();
        let mut rest = caps
            .get(2)
            .map_or("", |m| m.as_str())
            .trim_start_matches(is_js_whitespace);
        for _ in 0..3 {
            let after_conc = strip_prefix_re(CONCURRENTLY_RE.as_ref(), rest);
            let after_ine = strip_prefix_re(IF_NOT_EXISTS_RE.as_ref(), after_conc);
            let next_rest = if kind == "schema" {
                strip_prefix_re(AUTHORIZATION_RE.as_ref(), after_ine)
            } else {
                after_ine
            };
            if next_rest.len() == rest.len() {
                break;
            }
            rest = next_rest;
        }
        if kind == "index"
            && let Some(on_match) = INDEX_ON_RE.as_ref().and_then(|re| re.find(rest))
        {
            let after_on = rest.get(on_match.end()..).unwrap_or("");
            let tbl = extract_sql_qualified_name(after_on)?;
            return Some((kind, format!("on {tbl}")));
        }
        let name = extract_sql_qualified_name(rest)?;
        return Some((kind, name));
    }

    if let Some(caps) = ALTER_RE.as_ref().and_then(|re| re.captures(cleaned)) {
        let mut rest = caps
            .get(1)
            .map_or("", |m| m.as_str())
            .trim_start_matches(is_js_whitespace);
        for _ in 0..2 {
            let after_ie = strip_prefix_re(IF_EXISTS_RE.as_ref(), rest);
            let next_rest = strip_prefix_re(ONLY_RE.as_ref(), after_ie);
            if next_rest.len() == rest.len() {
                break;
            }
            rest = next_rest;
        }
        let name = extract_sql_qualified_name(rest)?;
        return Some(("alter".to_owned(), name));
    }

    None
}

/// Extract SQL DDL symbols (`CREATE ...`, `ALTER TABLE ...`) from source lines.
pub fn extract_sql_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut in_block_comment = false;
    let mut dollar_tag: Option<String> = None;
    let mut in_single_quote = false;
    let mut single_quote_backslash = false;
    let mut in_double_quote = false;
    let mut in_backtick = false;
    let mut paren_depth = 0usize;
    let mut begin_depth = 0usize;
    let mut case_depth = 0usize;
    let mut at_statement_start = true;
    let mut active_idx: Option<usize> = None;
    let mut last_code_line = 1usize;

    for (i, line_str) in lines.iter().enumerate() {
        let line = line_str.as_str();
        let bytes = line.as_bytes();
        let mut col = 0usize;
        let mut seen_code_on_line = false;

        while let Some(ch) = line.get(col..).and_then(|s| s.chars().next()) {
            let ch_len = ch.len_utf8();
            let next = line.get(col + ch_len..).and_then(|s| s.chars().next());

            if in_block_comment {
                if ch == '*' && next == Some('/') {
                    in_block_comment = false;
                    col += 2;
                } else {
                    col += ch_len;
                }
                continue;
            }

            if let Some(ref tag) = dollar_tag {
                if ch == '$'
                    && line
                        .get(col..)
                        .is_some_and(|rest| rest.starts_with(tag.as_str()))
                {
                    col += tag.len();
                    dollar_tag = None;
                    last_code_line = i + 1;
                    seen_code_on_line = true;
                } else {
                    col += ch_len;
                }
                continue;
            }

            if in_single_quote {
                if single_quote_backslash && ch == '\\' {
                    col += 1;
                    if let Some(esc) = line.get(col..).and_then(|s| s.chars().next()) {
                        col += esc.len_utf8();
                    }
                    continue;
                }
                if ch == '\'' && next == Some('\'') {
                    col += 2;
                    continue;
                }
                if ch == '\'' {
                    in_single_quote = false;
                    single_quote_backslash = false;
                    last_code_line = i + 1;
                }
                col += ch_len;
                continue;
            }

            if in_double_quote {
                if ch == '"' && next == Some('"') {
                    col += 2;
                    continue;
                }
                if ch == '"' {
                    in_double_quote = false;
                    last_code_line = i + 1;
                }
                col += ch_len;
                continue;
            }

            if in_backtick {
                if ch == '`' && next == Some('`') {
                    col += 2;
                    continue;
                }
                if ch == '`' {
                    in_backtick = false;
                    last_code_line = i + 1;
                }
                col += ch_len;
                continue;
            }

            if is_js_whitespace(ch) {
                col += ch_len;
                continue;
            }

            if ch == '-' && next == Some('-') {
                break;
            }

            if ch == '/' && next == Some('*') {
                in_block_comment = true;
                col += 2;
                continue;
            }

            // psql meta-commands (e.g. \connect, \set) at line/statement start do not require ';'
            if !seen_code_on_line && at_statement_start && ch == '\\' {
                break;
            }

            // T-SQL GO batch separator on its own line
            if !seen_code_on_line
                && paren_depth == 0
                && begin_depth == 0
                && matches_sql_keyword_at(line, col, b"GO")
            {
                let tail_end = floor_boundary(line, col.saturating_add(256));
                let tail = line.get(col + 2..tail_end).unwrap_or("");
                if GO_TAIL_RE.as_ref().is_some_and(|re| re.is_match(tail)) {
                    if let Some(idx) = active_idx.take()
                        && let Some(sym) = symbols.get_mut(idx)
                    {
                        sym.end_line = sym.start_line.max(last_code_line);
                    }
                    at_statement_start = true;
                    break;
                }
            }

            // Fast keyword gate: only build a bounded header window when the statement
            // actually starts with CREATE or ALTER.
            if at_statement_start || (!seen_code_on_line && paren_depth == 0 && begin_depth == 0) {
                let is_ddl_start = matches_sql_keyword_at(line, col, b"CREATE")
                    || matches_sql_keyword_at(line, col, b"ALTER");
                if is_ddl_start {
                    let l0_end =
                        floor_boundary(line, col.saturating_add(MAX_SQL_HEADER_LINE_CHARS));
                    let l0 = line.get(col..l0_end).unwrap_or("");
                    let l1 = lines.get(i + 1).map_or("", |s| {
                        s.get(..floor_boundary(s, MAX_SQL_HEADER_LINE_CHARS))
                            .unwrap_or("")
                    });
                    let l2 = lines.get(i + 2).map_or("", |s| {
                        s.get(..floor_boundary(s, MAX_SQL_HEADER_LINE_CHARS))
                            .unwrap_or("")
                    });
                    let l3 = lines.get(i + 3).map_or("", |s| {
                        s.get(..floor_boundary(s, MAX_SQL_HEADER_LINE_CHARS))
                            .unwrap_or("")
                    });
                    let header_window = format!("{l0}\n{l1}\n{l2}\n{l3}");
                    if let Some((kind, name)) = parse_sql_ddl_header(&header_window) {
                        if let Some(idx) = active_idx
                            && let Some(sym) = symbols.get_mut(idx)
                        {
                            sym.end_line = sym.start_line.max(last_code_line);
                        }
                        symbols.push(SymbolEntry {
                            kind,
                            name,
                            start_line: i + 1,
                            end_line: i + 1,
                            depth: 0,
                            detail: None,
                        });
                        active_idx = Some(symbols.len() - 1);
                        paren_depth = 0;
                        begin_depth = 0;
                        case_depth = 0;
                        at_statement_start = false;
                    } else if at_statement_start {
                        at_statement_start = false;
                    }
                } else if at_statement_start {
                    at_statement_start = false;
                }
            }

            seen_code_on_line = true;
            last_code_line = i + 1;

            let prev_is_ident =
                col > 0 && bytes.get(col - 1).copied().is_some_and(is_sql_ident_byte);

            // PostgreSQL dollar-quoted string (`$$...$$` or `$tag$...$tag$`) at token boundary
            if ch == '$' && !prev_is_ident {
                let tag_end = floor_boundary(line, col.saturating_add(64));
                let slice = line.get(col..tag_end).unwrap_or("");
                if let Some(m) = DOLLAR_TAG_RE.as_ref().and_then(|re| re.find(slice)) {
                    let matched = m.as_str();
                    col += matched.len();
                    dollar_tag = Some(matched.to_owned());
                    continue;
                }
            }

            if (ch == 'E' || ch == 'e') && next == Some('\'') && !prev_is_ident {
                in_single_quote = true;
                single_quote_backslash = true;
                col += 2;
                continue;
            }

            if ch == '\'' {
                in_single_quote = true;
                single_quote_backslash = false;
                col += 1;
                continue;
            }

            if ch == '"' {
                in_double_quote = true;
                col += 1;
                continue;
            }

            if ch == '`' {
                in_backtick = true;
                col += 1;
                continue;
            }

            if ch == '(' {
                paren_depth += 1;
                col += 1;
                continue;
            }
            if ch == ')' {
                paren_depth = paren_depth.saturating_sub(1);
                col += 1;
                continue;
            }

            let in_routine = active_idx
                .and_then(|idx| symbols.get(idx))
                .is_some_and(|sym| {
                    matches!(sym.kind.as_str(), "function" | "procedure" | "trigger")
                });

            if in_routine
                && paren_depth == 0
                && !prev_is_ident
                && bytes.get(col).copied().is_some_and(is_sql_ident_start_byte)
            {
                let mut word_end = col + 1;
                while bytes.get(word_end).copied().is_some_and(is_sql_ident_byte) {
                    word_end += 1;
                }
                let word = line.get(col..word_end).unwrap_or("");
                if word.eq_ignore_ascii_case("BEGIN") {
                    let after_end = floor_boundary(line, word_end.saturating_add(32));
                    let after_word = line.get(word_end..after_end).unwrap_or("");
                    if !BEGIN_TX_SEMI_RE
                        .as_ref()
                        .is_some_and(|re| re.is_match(after_word))
                    {
                        begin_depth += 1;
                    }
                    col = word_end;
                    continue;
                }
                if word.eq_ignore_ascii_case("CASE") {
                    case_depth += 1;
                    col = word_end;
                    continue;
                }
                if word.eq_ignore_ascii_case("END") {
                    let after_end = floor_boundary(line, word_end.saturating_add(32));
                    let after_word = line.get(word_end..after_end).unwrap_or("");
                    if let Some(m) = END_CASE_RE.as_ref().and_then(|re| re.find(after_word)) {
                        case_depth = case_depth.saturating_sub(1);
                        col = word_end + m.end();
                        continue;
                    }
                    if !END_BLOCK_RE
                        .as_ref()
                        .is_some_and(|re| re.is_match(after_word))
                    {
                        if case_depth > 0 {
                            case_depth -= 1;
                        } else {
                            begin_depth = begin_depth.saturating_sub(1);
                        }
                    }
                    col = word_end;
                    continue;
                }
                col = word_end;
                continue;
            }

            if ch == ';' && paren_depth == 0 && begin_depth == 0 {
                if let Some(idx) = active_idx.take()
                    && let Some(sym) = symbols.get_mut(idx)
                {
                    sym.end_line = i + 1;
                }
                case_depth = 0;
                at_statement_start = true;
                col += 1;
                continue;
            }

            col += ch_len;
        }
    }

    if let Some(idx) = active_idx
        && let Some(sym) = symbols.get_mut(idx)
    {
        sym.end_line = sym.start_line.max(last_code_line);
    }

    symbols
}

use std::sync::LazyLock;

use regex::Regex;

use crate::outliners::lex::{next_char_len, re_captures, re_is_match};
use crate::outliners::types::SymbolEntry;
use crate::utils::utf16::{is_js_whitespace, js_trim};

static GQL_TOP_DEF_START_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:extend\s+)?(?:type|input|interface|enum|union|scalar|directive|schema|fragment|query|mutation|subscription)(?-u:\b)",
    )
    .ok()
});
static GQL_ON_REPEATABLE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:on|repeatable)(?-u:\b)").ok());
static GQL_NAMED_TYPE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:extend\s+)?(type|input|interface|enum|union|scalar)\s+([A-Za-z_][A-Za-z0-9_]*)(?-u:\b)",
    )
    .ok()
});
static GQL_DIRECTIVE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^directive\s+(@[A-Za-z_][A-Za-z0-9_]*)(?-u:\b)").ok());
static GQL_SCHEMA_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:extend\s+)?schema(?-u:\b)(?:\s*@|\s*\{|\s*$)").ok());
static GQL_FRAGMENT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^fragment\s+([A-Za-z_][A-Za-z0-9_]*)\s+on\s+[A-Za-z_][A-Za-z0-9_]*").ok()
});
static GQL_OP_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(query|mutation|subscription)(?-u:\b)(?:\s+([A-Za-z_][A-Za-z0-9_]*))?\s*(?:[({@]|$)",
    )
    .ok()
});

#[derive(Default)]
struct GraphqlScanState {
    in_block_string: bool,
}

struct GraphqlLineScan {
    code: String,
    open_brace: usize,
    close_brace: usize,
    open_paren: usize,
    close_paren: usize,
    last_token_char: Option<char>,
}

fn scan_graphql_line(line: &str, state: &mut GraphqlScanState) -> GraphqlLineScan {
    let mut code = String::new();
    let mut open_brace = 0usize;
    let mut close_brace = 0usize;
    let mut open_paren = 0usize;
    let mut close_paren = 0usize;
    let mut last_token_char: Option<char> = None;
    let mut in_single_line_str = false;
    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let ch = bytes[i];
        if state.in_block_string {
            if ch == b'\\' && bytes.get(i + 1..i + 4) == Some(b"\"\"\"") {
                i += 4;
                continue;
            }
            if bytes.get(i..i + 3) == Some(b"\"\"\"") {
                state.in_block_string = false;
                i += 3;
                continue;
            }
            i += if ch < 0x80 { 1 } else { next_char_len(line, i) };
            continue;
        }

        if in_single_line_str {
            if ch == b'\\' {
                i += 1;
                if i < bytes.len() {
                    i += next_char_len(line, i);
                }
                continue;
            }
            if ch == b'"' {
                in_single_line_str = false;
                last_token_char = Some('"');
            }
            i += if ch < 0x80 { 1 } else { next_char_len(line, i) };
            continue;
        }

        if ch == b'#' {
            break;
        }

        if bytes.get(i..i + 3) == Some(b"\"\"\"") {
            state.in_block_string = true;
            code.push(' ');
            i += 3;
            continue;
        }

        if ch == b'"' {
            in_single_line_str = true;
            code.push_str("\"\"");
            i += 1;
            continue;
        }

        if ch < 0x80 {
            let c = ch as char;
            code.push(c);
            match ch {
                b'{' => open_brace += 1,
                b'}' => close_brace += 1,
                b'(' => open_paren += 1,
                b')' => close_paren += 1,
                _ => {}
            }
            if !is_js_whitespace(c) {
                last_token_char = Some(c);
            }
            i += 1;
        } else if let Some(c) = line.get(i..).and_then(|s| s.chars().next()) {
            code.push(c);
            if !is_js_whitespace(c) {
                last_token_char = Some(c);
            }
            i += c.len_utf8();
        } else {
            i += 1;
        }
    }

    GraphqlLineScan {
        code,
        open_brace,
        close_brace,
        open_paren,
        close_paren,
        last_token_char,
    }
}

fn find_graphql_definition_end(
    lines: &[String],
    start_idx: usize,
    expects_brace_block: bool,
) -> usize {
    let mut state = GraphqlScanState::default();
    let mut brace_depth: isize = 0;
    let mut paren_depth = 0usize;
    let mut seen_brace = false;
    let mut end_line_idx = start_idx;
    let mut prev_last_char: Option<char> = None;
    let max_scan = lines.len().min(start_idx.saturating_add(2_000));

    for (offset, line) in lines
        .get(start_idx..max_scan)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let i = start_idx + offset;
        let was_in_block_str = state.in_block_string;
        let scan = scan_graphql_line(line, &mut state);
        let trimmed_code = js_trim(&scan.code);

        if i > start_idx
            && !seen_brace
            && paren_depth == 0
            && !was_in_block_str
            && !state.in_block_string
        {
            if trimmed_code.is_empty() {
                if !expects_brace_block
                    && prev_last_char != Some('=')
                    && prev_last_char != Some('|')
                {
                    return end_line_idx + 1;
                }
                continue;
            }
            if re_is_match(&GQL_TOP_DEF_START_RE, trimmed_code) {
                return end_line_idx + 1;
            }
            if !expects_brace_block
                && prev_last_char != Some('=')
                && prev_last_char != Some('|')
                && !trimmed_code.starts_with('|')
                && !trimmed_code.starts_with('@')
                && !trimmed_code.starts_with('=')
                && !re_is_match(&GQL_ON_REPEATABLE_RE, trimmed_code)
            {
                return end_line_idx + 1;
            }
        }

        if scan.open_brace > 0 {
            seen_brace = true;
        }
        brace_depth += isize::try_from(scan.open_brace).unwrap_or(isize::MAX)
            - isize::try_from(scan.close_brace).unwrap_or(isize::MAX);
        paren_depth = paren_depth
            .saturating_add(scan.open_paren)
            .saturating_sub(scan.close_paren);

        if !trimmed_code.is_empty() || was_in_block_str || state.in_block_string {
            end_line_idx = i;
        }
        if scan.last_token_char.is_some() {
            prev_last_char = scan.last_token_char;
        }

        if seen_brace && brace_depth <= 0 && paren_depth == 0 {
            return i + 1;
        }
    }

    end_line_idx + 1
}

#[must_use]
pub fn extract_graphql_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut state = GraphqlScanState::default();
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;

    for (i, line) in lines.iter().enumerate() {
        let was_in_block_string = state.in_block_string;
        let brace_before = brace_depth;
        let paren_before = paren_depth;
        let scan = scan_graphql_line(line, &mut state);

        brace_depth = brace_depth
            .saturating_add(scan.open_brace)
            .saturating_sub(scan.close_brace);
        paren_depth = paren_depth
            .saturating_add(scan.open_paren)
            .saturating_sub(scan.close_paren);

        if was_in_block_string || brace_before > 0 || paren_before > 0 {
            continue;
        }
        let code = js_trim(&scan.code);
        if code.is_empty() {
            continue;
        }

        if let Some(tm) = re_captures(&GQL_NAMED_TYPE_RE, code)
            && let (Some(kind), Some(name)) = (
                tm.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty()),
                tm.get(2).map(|m| m.as_str()).filter(|s| !s.is_empty()),
            )
        {
            let expects_brace = kind != "union" && kind != "scalar";
            symbols.push(SymbolEntry {
                kind: kind.to_string(),
                name: name.to_string(),
                start_line: i + 1,
                end_line: find_graphql_definition_end(lines, i, expects_brace),
                depth: 0,
                detail: None,
            });
            continue;
        }

        if let Some(dm) = re_captures(&GQL_DIRECTIVE_RE, code)
            && let Some(name) = dm.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            symbols.push(SymbolEntry {
                kind: "directive".to_string(),
                name: name.to_string(),
                start_line: i + 1,
                end_line: find_graphql_definition_end(lines, i, false),
                depth: 0,
                detail: None,
            });
            continue;
        }

        if re_is_match(&GQL_SCHEMA_RE, code) {
            symbols.push(SymbolEntry {
                kind: "schema".to_string(),
                name: "schema".to_string(),
                start_line: i + 1,
                end_line: find_graphql_definition_end(lines, i, true),
                depth: 0,
                detail: None,
            });
            continue;
        }

        if let Some(fm) = re_captures(&GQL_FRAGMENT_RE, code)
            && let Some(name) = fm.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            symbols.push(SymbolEntry {
                kind: "fragment".to_string(),
                name: name.to_string(),
                start_line: i + 1,
                end_line: find_graphql_definition_end(lines, i, true),
                depth: 0,
                detail: None,
            });
            continue;
        }

        if let Some(om) = re_captures(&GQL_OP_RE, code)
            && let Some(kind) = om.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty())
        {
            let name = om
                .get(2)
                .map(|m| m.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(kind);
            symbols.push(SymbolEntry {
                kind: kind.to_string(),
                name: name.to_string(),
                start_line: i + 1,
                end_line: find_graphql_definition_end(lines, i, true),
                depth: 0,
                detail: None,
            });
        }
    }

    symbols
}

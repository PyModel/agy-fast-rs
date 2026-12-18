//! Go and Rust symbol outliners (`src/tools/outliners/go-rust.ts`).

use std::sync::LazyLock;

use regex::Regex;

use crate::utils::utf16::{is_js_whitespace, js_trim};

use super::brace_scanner::{find_brace_block_end, scan_braces_on_line};
use super::types::{BraceLang, ScanState, SymbolEntry};

static GO_GENERICS_TAIL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\[[\s\S]*\]\s*$").ok());
static GO_FUNC_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^func\s+(?:\(([^)]+)\)\s*)?([A-Za-z_][A-Za-z0-9_]*)").ok());
static GO_TYPE_GROUP_OPEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^type\s*\(\s*(?://.*|/\*.*\*/\s*)?$").ok());
static GO_SINGLE_TYPE_BLOCK_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^type\s+([A-Za-z_][A-Za-z0-9_]*(?:\[[^\]]*\])?)\s+(?:=\s*)?(struct|interface)(?-u:\b)",
    )
    .ok()
});
static GO_SINGLE_TYPE_OTHER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^type\s+([A-Za-z_][A-Za-z0-9_]*(?:\[[^\]]*\])?)\s+(?:=\s*)?\S").ok()
});
static GO_GROUPED_TYPE_SPEC_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^[ \t]*([A-Za-z_][A-Za-z0-9_]*(?:\[[^\]]*\])?)\s+(?:=\s*)?(?:(struct|interface)(?-u:\b)|(\S))",
    )
    .ok()
});
// Lookahead `(?:\s+|\s*(?=<))([A-Za-z_<][\w:<>,+'&\s]*?)` rewritten as two alternatives.
static RUST_ITEM_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"^([ \t]*)(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|const|extern(?:\s+"[^"]*")?)\s+)*(fn|struct|enum|trait|impl|mod)(?:\s+([A-Za-z_<][A-Za-z0-9_:<>,+'&\s]*?)|(<[A-Za-z0-9_:<>,+'&\s]*?))(?:\s*[\({;]|$)"#,
    )
    .ok()
});

fn format_go_receiver_type(raw_recv: &str) -> String {
    let stripped = GO_GENERICS_TAIL_RE.as_ref().map_or_else(
        || raw_recv.to_owned(),
        |re| re.replace(raw_recv, "").into_owned(),
    );
    let without_generics = js_trim(&stripped);
    let last = without_generics
        .split(is_js_whitespace)
        .rfind(|part| !part.is_empty())
        .unwrap_or(without_generics);
    last.trim_start_matches('*').to_owned()
}

fn find_go_spec_end(lines: &[String], start_idx: usize) -> usize {
    let mut state = ScanState::default();
    let mut brace_depth: isize = 0;
    let mut paren_depth: isize = 0;
    let max_scan = lines.len().min(start_idx.saturating_add(2000));

    for (offset, line) in lines
        .get(start_idx..max_scan)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let i = start_idx + offset;
        let scan = scan_braces_on_line(line, &mut state, BraceLang::Go, false, false);
        brace_depth = brace_depth
            .saturating_add(isize::try_from(scan.open).unwrap_or(isize::MAX))
            .saturating_sub(isize::try_from(scan.close).unwrap_or(isize::MAX));
        paren_depth = paren_depth
            .saturating_add(isize::try_from(scan.open_paren).unwrap_or(isize::MAX))
            .saturating_sub(isize::try_from(scan.close_paren).unwrap_or(isize::MAX));
        if brace_depth <= 0 && paren_depth <= 0 && !state.in_block_comment && !state.in_backtick {
            return i + 1;
        }
    }
    start_idx + 1
}

/// Extract top-level Go functions, methods, structs, interfaces, and type declarations.
pub fn extract_go_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols = Vec::new();
    let mut comment_state = ScanState::default();

    let mut in_type_group = false;
    let mut group_paren_depth = 0usize;
    let mut group_brace_depth = 0usize;

    for (i, line) in lines.iter().enumerate() {
        let was_in_comment = comment_state.in_block_comment;
        let was_in_backtick = comment_state.in_backtick;
        let paren_before = group_paren_depth;
        let brace_before = group_brace_depth;

        let scan = scan_braces_on_line(line, &mut comment_state, BraceLang::Go, false, false);
        if in_type_group {
            group_brace_depth = group_brace_depth
                .saturating_add(scan.open)
                .saturating_sub(scan.close);
            group_paren_depth = group_paren_depth
                .saturating_add(scan.open_paren)
                .saturating_sub(scan.close_paren);
        }

        if was_in_comment || was_in_backtick {
            if in_type_group && group_paren_depth == 0 {
                in_type_group = false;
            }
            continue;
        }

        let trimmed = js_trim(line);
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("/*") {
            if in_type_group && group_paren_depth == 0 {
                in_type_group = false;
            }
            continue;
        }

        if in_type_group {
            if paren_before == 1
                && brace_before == 0
                && !trimmed.starts_with(')')
                && let Some(gm) = GO_GROUPED_TYPE_SPEC_RE
                    .as_ref()
                    .and_then(|re| re.captures(line))
                && let Some(name_m) = gm.get(1)
            {
                let block_kind = gm.get(2).map(|m| m.as_str());
                let kind = block_kind.unwrap_or("type");
                let end_line = if block_kind.is_some() {
                    find_brace_block_end(lines, i, BraceLang::Go)
                } else {
                    find_go_spec_end(lines, i)
                };
                symbols.push(SymbolEntry {
                    kind: kind.to_owned(),
                    name: name_m.as_str().to_owned(),
                    start_line: i + 1,
                    end_line,
                    depth: 0,
                    detail: None,
                });
            }
            if group_paren_depth == 0 {
                in_type_group = false;
            }
            continue;
        }

        if GO_TYPE_GROUP_OPEN_RE
            .as_ref()
            .is_some_and(|re| re.is_match(trimmed))
        {
            in_type_group = true;
            group_paren_depth = scan.open_paren.saturating_sub(scan.close_paren).max(1);
            group_brace_depth = scan.open.saturating_sub(scan.close);
            continue;
        }

        if let Some(fm) = GO_FUNC_RE.as_ref().and_then(|re| re.captures(line))
            && let Some(fn_m) = fm.get(2)
        {
            let recv = fm.get(1).map_or("", |m| js_trim(m.as_str()));
            let recv_type = if recv.is_empty() {
                String::new()
            } else {
                format_go_receiver_type(recv)
            };
            let fn_name = fn_m.as_str();
            let name = if recv_type.is_empty() {
                fn_name.to_owned()
            } else {
                format!("{recv_type}.{fn_name}")
            };
            let kind = if recv.is_empty() {
                "function"
            } else {
                "method"
            };
            symbols.push(SymbolEntry {
                kind: kind.to_owned(),
                name,
                start_line: i + 1,
                end_line: find_brace_block_end(lines, i, BraceLang::Go),
                depth: 0,
                detail: None,
            });
            continue;
        }

        if let Some(tm) = GO_SINGLE_TYPE_BLOCK_RE
            .as_ref()
            .and_then(|re| re.captures(line))
            && let (Some(name_m), Some(kind_m)) = (tm.get(1), tm.get(2))
        {
            symbols.push(SymbolEntry {
                kind: kind_m.as_str().to_owned(),
                name: name_m.as_str().to_owned(),
                start_line: i + 1,
                end_line: find_brace_block_end(lines, i, BraceLang::Go),
                depth: 0,
                detail: None,
            });
            continue;
        }

        if let Some(to) = GO_SINGLE_TYPE_OTHER_RE
            .as_ref()
            .and_then(|re| re.captures(line))
            && let Some(name_m) = to.get(1)
        {
            symbols.push(SymbolEntry {
                kind: "type".to_owned(),
                name: name_m.as_str().to_owned(),
                start_line: i + 1,
                end_line: find_go_spec_end(lines, i),
                depth: 0,
                detail: None,
            });
        }
    }

    symbols
}

/// Extract top-level and first-level-indented Rust items (`fn`, `struct`, `enum`, `trait`, `impl`, `mod`).
pub fn extract_rust_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols = Vec::new();
    let mut comment_state = ScanState::default();

    for (i, line) in lines.iter().enumerate() {
        let was_in_comment = comment_state.in_block_comment;
        // `rust_raw_hashes` encodes `0` = outside raw string, `n + 1` = inside raw string with `n` `#`s.
        let was_in_raw = comment_state.rust_raw_hashes > 0;
        scan_braces_on_line(line, &mut comment_state, BraceLang::Rust, false, false);
        if was_in_comment || was_in_raw {
            continue;
        }

        let trimmed = js_trim(line);
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("/*") {
            continue;
        }

        let Some(m) = RUST_ITEM_RE.as_ref().and_then(|re| re.captures(line)) else {
            continue;
        };
        let (Some(indent_m), Some(kind_m), Some(name_m)) =
            (m.get(1), m.get(2), m.get(3).or_else(|| m.get(4)))
        else {
            continue;
        };
        let indent = indent_m.as_str().len();
        if indent > 4 {
            continue;
        }
        symbols.push(SymbolEntry {
            kind: kind_m.as_str().to_owned(),
            name: js_trim(name_m.as_str()).to_owned(),
            start_line: i + 1,
            end_line: find_brace_block_end(lines, i, BraceLang::Rust),
            depth: usize::from(indent > 0),
            detail: None,
        });
    }

    symbols
}

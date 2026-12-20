use crate::outliners::brace_scanner::{find_brace_block_end, scan_braces_on_line};
use crate::outliners::types::{BraceLang, ScanState, SymbolEntry};
use crate::utils::utf16::{js_trim, slice_safe_chars};

use super::{
    WS_RUN_RE, is_ident_continue, read_ident, read_rust_ident, skip_balanced_delim, skip_ws,
};

fn find_rust_semi_end(lines: &[String], start_idx: usize) -> usize {
    let mut state = ScanState::default();
    let mut brace_depth: isize = 0;
    let mut paren_depth: isize = 0;
    let mut bracket_depth: isize = 0;
    let max_scan = lines.len().min(start_idx.saturating_add(500));

    for (offset, line) in lines
        .get(start_idx..max_scan)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let i = start_idx + offset;
        let scan = scan_braces_on_line(line, &mut state, BraceLang::Rust, false, false);
        brace_depth = brace_depth
            .saturating_add(isize::try_from(scan.open).unwrap_or(isize::MAX))
            .saturating_sub(isize::try_from(scan.close).unwrap_or(isize::MAX));
        paren_depth = paren_depth
            .saturating_add(isize::try_from(scan.open_paren).unwrap_or(isize::MAX))
            .saturating_sub(isize::try_from(scan.close_paren).unwrap_or(isize::MAX));
        bracket_depth = bracket_depth
            .saturating_add(isize::try_from(scan.open_bracket).unwrap_or(isize::MAX))
            .saturating_sub(isize::try_from(scan.close_bracket).unwrap_or(isize::MAX));
        if brace_depth <= 0
            && paren_depth <= 0
            && bracket_depth <= 0
            && !state.in_block_comment
            && !state.in_double_string
            && state.rust_raw_hashes == 0
            && scan.ends_with_semi
        {
            return i + 1;
        }
    }
    start_idx + 1
}

/// Strip comments from a single Rust header line (preserving strings), carrying
/// nested block-comment depth across lines through `block_depth`.
fn strip_rust_line_comments_with_depth(line: &str, block_depth: &mut usize) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    let mut in_double = false;
    let mut escape = false;
    let mut depth = *block_depth;

    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        if depth > 0 {
            if b == b'/' && next == Some(b'*') {
                depth += 1;
                i += 2;
            } else if b == b'*' && next == Some(b'/') {
                depth -= 1;
                out.push(' ');
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if escape {
            escape = false;
            if let Some(ch) = line.get(i..).and_then(|s| s.chars().next()) {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                i += 1;
            }
            continue;
        }
        if in_double {
            if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_double = false;
            }
            if let Some(ch) = line.get(i..).and_then(|s| s.chars().next()) {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                i += 1;
            }
            continue;
        }
        if b == b'/' && next == Some(b'/') {
            break;
        }
        if b == b'/' && next == Some(b'*') {
            depth = 1;
            i += 2;
            continue;
        }
        if b == b'"' {
            in_double = true;
            out.push('"');
            i += 1;
            continue;
        }
        if b < 0x80 {
            out.push(char::from(b));
            i += 1;
        } else if let Some(ch) = line.get(i..).and_then(|s| s.chars().next()) {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            i += 1;
        }
    }
    *block_depth = depth;
    out
}

/// Extract a clean Rust `impl` header name (e.g. `Engine`, `Trait for Foo`, `!Send for *const T`).
fn format_rust_impl_name(
    lines: &[String],
    start_idx: usize,
    first_line_after_impl: &str,
    mut comment_depth: usize,
) -> Option<String> {
    let mut header = String::new();
    let max_line = lines.len().min(start_idx.saturating_add(10));
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut hit_body_open = false;

    for offset in 0..max_line.saturating_sub(start_idx) {
        let cleaned_owned;
        let cleaned = if offset == 0 {
            first_line_after_impl
        } else {
            cleaned_owned = strip_rust_line_comments_with_depth(
                lines.get(start_idx + offset).map_or("", String::as_str),
                &mut comment_depth,
            );
            cleaned_owned.as_str()
        };
        let bytes = cleaned.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            let prev = if i > 0 {
                bytes.get(i - 1).copied()
            } else {
                None
            };
            if b == b'(' {
                paren += 1;
            } else if b == b')' {
                paren = paren.saturating_sub(1);
            } else if b == b'[' {
                bracket += 1;
            } else if b == b']' {
                bracket = bracket.saturating_sub(1);
            } else if b == b'<' && paren == 0 && bracket == 0 {
                angle += 1;
            } else if b == b'>'
                && paren == 0
                && bracket == 0
                && prev != Some(b'-')
                && prev != Some(b'=')
                && angle > 0
            {
                angle -= 1;
            } else if angle == 0
                && paren == 0
                && bracket == 0
                && (b == b'{'
                    || (b == b'w'
                        && prev.is_none_or(|p| !is_ident_continue(p))
                        && bytes.get(i..i + 5) == Some(b"where")
                        && bytes
                            .get(i + 5)
                            .copied()
                            .is_none_or(|n| !is_ident_continue(n))))
            {
                hit_body_open = true;
                break;
            }
            if b < 0x80 {
                header.push(char::from(b));
                i += 1;
            } else if let Some(ch) = cleaned.get(i..).and_then(|s| s.chars().next()) {
                header.push(ch);
                i += ch.len_utf8();
            } else {
                i += 1;
            }
        }
        if hit_body_open {
            break;
        }
        header.push(' ');
    }

    let trimmed = js_trim(&header);
    // Strip leading generic parameter list `<...>` if present (e.g. `impl<T: ?Sized> Foo<T>` -> `Foo<T>`).
    let after_gen = if trimmed.starts_with('<') {
        let bytes = trimmed.as_bytes();
        let mut a = 0usize;
        let mut p = 0usize;
        let mut br = 0usize;
        let mut end_idx = None;
        for (idx, &b) in bytes.iter().enumerate() {
            let prev = if idx > 0 {
                bytes.get(idx - 1).copied()
            } else {
                None
            };
            match b {
                b'(' => p += 1,
                b')' => p = p.saturating_sub(1),
                b'[' => br += 1,
                b']' => br = br.saturating_sub(1),
                b'<' if p == 0 && br == 0 => a += 1,
                b'>' if p == 0 && br == 0 && prev != Some(b'-') && prev != Some(b'=') => {
                    a = a.saturating_sub(1);
                    if a == 0 {
                        end_idx = Some(idx + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        end_idx
            .and_then(|e| trimmed.get(e..))
            .map_or(trimmed, js_trim)
    } else {
        trimmed
    };

    let collapsed = WS_RUN_RE.as_ref().map_or_else(
        || after_gen.to_owned(),
        |re| re.replace_all(after_gen, " ").into_owned(),
    );
    let final_name = js_trim(&collapsed);
    if final_name.is_empty() {
        None
    } else {
        Some(slice_safe_chars(final_name, 80).to_owned())
    }
}

struct ParsedRustItem {
    kind: String,
    name: String,
    is_container: bool,
    ends_with_semi_item: bool,
}

fn parse_rust_item(lines: &[String], line_idx: usize) -> Option<ParsedRustItem> {
    let raw_line = lines.get(line_idx)?;
    let mut comment_depth = 0usize;
    let line = strip_rust_line_comments_with_depth(raw_line, &mut comment_depth);
    let bytes = line.as_bytes();
    let mut pos = skip_ws(&line, 0);
    if pos >= bytes.len() {
        return None;
    }

    // Optional `pub` or `pub(...)`
    if let Some((word, next)) = read_ident(&line, pos)
        && word == "pub"
    {
        pos = skip_ws(&line, next);
        if bytes.get(pos) == Some(&b'(') {
            pos = skip_balanced_delim(&line, pos, b'(', b')')?;
            pos = skip_ws(&line, pos);
        }
    }

    // Qualifiers: `default`, `async`, `unsafe`, `const`, `auto`, `extern ["ABI"]`
    while let Some((word, next)) = read_ident(&line, pos) {
        match word {
            "default" | "async" | "unsafe" | "auto" => {
                pos = skip_ws(&line, next);
            }
            "extern" => {
                let mut after = skip_ws(&line, next);
                if bytes.get(after) == Some(&b'"') {
                    after += 1;
                    while after < bytes.len() && bytes[after] != b'"' {
                        if bytes[after] == b'\\' {
                            after += 2;
                        } else {
                            after += 1;
                        }
                    }
                    if bytes.get(after) == Some(&b'"') {
                        after += 1;
                    }
                    after = skip_ws(&line, after);
                }
                // `extern crate ...;` is not an outlined item; `extern "C" {` is an extern block.
                if let Some((nw, _)) = read_ident(&line, after)
                    && nw == "crate"
                {
                    return None;
                }
                if bytes.get(after) == Some(&b'{') {
                    return None;
                }
                pos = after;
            }
            "const" => {
                // Distinguish `const fn` / `const unsafe fn` / `const extern fn` from `const NAME: T`.
                let after = skip_ws(&line, next);
                let is_const_qualifier = read_ident(&line, after)
                    .is_some_and(|(nw, _)| matches!(nw, "fn" | "unsafe" | "extern"));
                if is_const_qualifier {
                    pos = after;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }

    let (kw, kw_end) = read_ident(&line, pos)?;
    match kw {
        "macro_rules" => {
            let bang_pos = skip_ws(&line, kw_end);
            if bytes.get(bang_pos) != Some(&b'!') {
                return None;
            }
            let name_pos = skip_ws(&line, bang_pos + 1);
            let (name, _) = read_rust_ident(&line, name_pos)?;
            Some(ParsedRustItem {
                kind: "macro".to_owned(),
                name: name.to_owned(),
                is_container: false,
                ends_with_semi_item: false,
            })
        }
        "fn" | "struct" | "enum" | "union" | "trait" | "mod" => {
            let name_pos = skip_ws(&line, kw_end);
            let (name, after_name) = read_rust_ident(&line, name_pos)?;
            // Reject `fn(...)` function pointer types or expressions.
            let tail = skip_ws(&line, after_name);
            let next_b = bytes.get(tail).copied();
            if kw == "fn" && !matches!(next_b, None | Some(b'(' | b'<')) {
                return None;
            }
            if matches!(kw, "struct" | "enum" | "union" | "trait" | "mod")
                && !matches!(
                    next_b,
                    None | Some(b'{' | b'<' | b'(' | b';' | b':' | b'=' | b'w')
                )
            {
                return None;
            }
            Some(ParsedRustItem {
                kind: kw.to_owned(),
                name: name.to_owned(),
                is_container: matches!(kw, "mod" | "trait"),
                ends_with_semi_item: false,
            })
        }
        "impl" => {
            // `impl` may be immediately followed by `<` (`impl<T>`) or whitespace.
            let next_b = bytes.get(kw_end).copied();
            if !matches!(next_b, None | Some(b'<' | b' ' | b'\t')) {
                return None;
            }
            let after_impl = line.get(kw_end..).unwrap_or("");
            let name = format_rust_impl_name(lines, line_idx, after_impl, comment_depth)?;
            Some(ParsedRustItem {
                kind: "impl".to_owned(),
                name,
                is_container: true,
                ends_with_semi_item: false,
            })
        }
        "type" => {
            let name_pos = skip_ws(&line, kw_end);
            let (name, after_name) = read_rust_ident(&line, name_pos)?;
            let tail = skip_ws(&line, after_name);
            let next_b = bytes.get(tail).copied();
            if !matches!(next_b, None | Some(b'<' | b'=' | b':' | b';' | b'w')) {
                return None;
            }
            Some(ParsedRustItem {
                kind: "type".to_owned(),
                name: name.to_owned(),
                is_container: false,
                ends_with_semi_item: true,
            })
        }
        "const" => {
            let name_pos = skip_ws(&line, kw_end);
            let (name, after_name) = read_rust_ident(&line, name_pos)?;
            if name == "_" {
                return None;
            }
            let tail = skip_ws(&line, after_name);
            if bytes.get(tail) != Some(&b':') {
                return None;
            }
            Some(ParsedRustItem {
                kind: "const".to_owned(),
                name: name.to_owned(),
                is_container: false,
                ends_with_semi_item: true,
            })
        }
        "static" => {
            let mut name_pos = skip_ws(&line, kw_end);
            if let Some((maybe_mut, after_mut)) = read_ident(&line, name_pos)
                && maybe_mut == "mut"
            {
                name_pos = skip_ws(&line, after_mut);
            }
            let (name, after_name) = read_rust_ident(&line, name_pos)?;
            let tail = skip_ws(&line, after_name);
            if bytes.get(tail) != Some(&b':') {
                return None;
            }
            Some(ParsedRustItem {
                kind: "static".to_owned(),
                name: name.to_owned(),
                is_container: false,
                ends_with_semi_item: true,
            })
        }
        _ => None,
    }
}

fn is_rust_extern_block_start(lines: &[String], start_idx: usize) -> bool {
    let Some(line) = lines.get(start_idx) else {
        return false;
    };
    let mut comment_depth = 0usize;
    let stripped = strip_rust_line_comments_with_depth(line, &mut comment_depth);
    let trimmed = js_trim(&stripped);
    let Some(rest) = trimmed
        .strip_prefix("unsafe")
        .map_or(Some(trimmed), |after| {
            after
                .as_bytes()
                .first()
                .copied()
                .is_some_and(|b| b.is_ascii_whitespace())
                .then(|| js_trim(after))
        })
    else {
        return false;
    };
    let Some(after_extern) = rest.strip_prefix("extern") else {
        return false;
    };
    if !after_extern
        .as_bytes()
        .first()
        .copied()
        .is_none_or(|b| b.is_ascii_whitespace() || b == b'{')
    {
        return false;
    }
    let mut s = js_trim(after_extern);
    if let Some(after_q) = s.strip_prefix('"')
        && let Some(end_q) = after_q.find('"')
    {
        s = js_trim(after_q.get(end_q + 1..).unwrap_or(""));
    }
    if !s.is_empty() {
        return s.starts_with('{');
    }
    let max_line = lines.len().min(start_idx.saturating_add(16));
    for line in lines.get(start_idx + 1..max_line).unwrap_or(&[]) {
        let cleaned = strip_rust_line_comments_with_depth(line, &mut comment_depth);
        let t = js_trim(&cleaned);
        if t.is_empty() {
            continue;
        }
        return t.starts_with('{');
    }
    false
}

struct RustContainer {
    end_line: usize,
}

/// Extract Rust items (`fn`, `struct`, `enum`, `union`, `trait`, `impl`, `mod`,
/// `type`, `const`, `static`, `macro_rules!`) at top level and inside nested
/// `mod`/`impl`/`trait`/`extern` containers.
pub fn extract_rust_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols = Vec::new();
    let mut comment_state = ScanState::default();
    let mut brace_depth = 0usize;
    let mut containers: Vec<RustContainer> = Vec::new();

    for (i, line) in lines.iter().enumerate() {
        let ln = i + 1;
        while containers.last().is_some_and(|top| ln > top.end_line) {
            containers.pop();
        }

        let was_in_comment = comment_state.in_block_comment;
        // `rust_raw_hashes` encodes `0` = outside raw string, `n + 1` = inside raw string with `n` `#`s.
        let was_in_raw = comment_state.rust_raw_hashes > 0;
        let was_in_double = comment_state.in_double_string;
        let depth_before = brace_depth;

        let scan = scan_braces_on_line(line, &mut comment_state, BraceLang::Rust, false, false);
        brace_depth = brace_depth
            .saturating_add(scan.open)
            .saturating_sub(scan.close);

        if was_in_comment || was_in_raw || was_in_double {
            continue;
        }

        let trimmed = js_trim(line);
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("/*") {
            continue;
        }

        // Only emit items at module top level or directly inside active `mod`/`impl`/`trait`/`extern` blocks.
        if depth_before != containers.len() {
            continue;
        }

        if is_rust_extern_block_start(lines, i) {
            let end_line = find_brace_block_end(lines, i, BraceLang::Rust);
            if end_line > ln {
                containers.push(RustContainer { end_line });
            }
            continue;
        }

        let Some(item) = parse_rust_item(lines, i) else {
            continue;
        };

        let end_line = if item.ends_with_semi_item {
            find_rust_semi_end(lines, i)
        } else {
            find_brace_block_end(lines, i, BraceLang::Rust)
        };

        let depth = containers.len().min(2);
        symbols.push(SymbolEntry {
            kind: item.kind,
            name: item.name,
            start_line: ln,
            end_line,
            depth,
            detail: None,
        });

        if item.is_container && end_line > ln {
            // Only push as brace container if it actually opens a `{` block (not `mod foo;`).
            let is_semi_only = scan.open == 0 && scan.ends_with_semi;
            if !is_semi_only {
                containers.push(RustContainer { end_line });
            }
        }
    }

    symbols
}

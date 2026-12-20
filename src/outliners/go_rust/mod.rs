//! Go and Rust symbol outliners (`src/tools/outliners/go-rust.ts`).

mod go;
mod rust;

use std::sync::LazyLock;

use regex::Regex;

pub use go::extract_go_symbols;
pub use rust::extract_rust_symbols;

pub(super) static GO_GROUP_OPEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(type|const|var)\s*\(\s*(?://.*|/\*.*\*/\s*)?$").ok());
pub(super) static WS_RUN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\s+").ok());

#[inline]
pub(super) fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
pub(super) fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
pub(super) fn skip_ws(s: &str, mut idx: usize) -> usize {
    let bytes = s.as_bytes();
    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    idx
}

pub(super) fn read_ident(s: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    let &first = bytes.get(start)?;
    if !is_ident_start(first) {
        return None;
    }
    let mut end = start + 1;
    while end < bytes.len() && is_ident_continue(bytes[end]) {
        end += 1;
    }
    Some((s.get(start..end)?, end))
}

pub(super) fn read_rust_ident(s: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start..start + 2) == Some(b"r#")
        && bytes.get(start + 2).copied().is_some_and(is_ident_start)
    {
        let mut end = start + 3;
        while end < bytes.len() && is_ident_continue(bytes[end]) {
            end += 1;
        }
        return Some((s.get(start..end)?, end));
    }
    read_ident(s, start)
}

pub(super) fn skip_balanced_delim(s: &str, start: usize, open: u8, close: u8) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&open) {
        return Some(start);
    }
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut escape = false;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if escape {
            escape = false;
            i += 1;
            continue;
        }
        if in_backtick {
            if b == b'`' {
                in_backtick = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\\' {
                escape = true;
            } else if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if b == b'`' {
            in_backtick = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = true;
            i += 1;
            continue;
        }
        if b == b'\'' && open != b'<' {
            in_single = true;
            i += 1;
            continue;
        }
        if b == open {
            depth += 1;
        } else if b == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

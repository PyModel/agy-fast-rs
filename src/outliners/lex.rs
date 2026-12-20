//! Shared lightweight lexical and regex helpers used across language outliners.

use std::sync::LazyLock;

use regex::{Captures, Regex};

#[inline]
pub(crate) fn re_is_match(re: &LazyLock<Option<Regex>>, text: &str) -> bool {
    re.as_ref().is_some_and(|r| r.is_match(text))
}

#[inline]
pub(crate) fn re_captures<'t>(re: &LazyLock<Option<Regex>>, text: &'t str) -> Option<Captures<'t>> {
    re.as_ref().and_then(|r| r.captures(text))
}

#[inline]
pub(crate) fn next_char_at(text: &str, idx: usize) -> Option<(char, usize)> {
    let ch = text.get(idx..)?.chars().next()?;
    Some((ch, ch.len_utf8()))
}

#[inline]
pub(crate) fn next_char_len(text: &str, idx: usize) -> usize {
    text.get(idx..)
        .and_then(|s| s.chars().next())
        .map_or(1, char::len_utf8)
}

#[inline]
pub(crate) fn advance_escape(text: &str, backslash_idx: usize) -> usize {
    let after = backslash_idx.saturating_add(1);
    if after >= text.len() {
        return text.len();
    }
    let ch_len = next_char_at(text, after).map_or(1, |(_, len)| len);
    (after + ch_len).min(text.len())
}

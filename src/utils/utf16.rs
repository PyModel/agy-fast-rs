//! Shared UTF-16 code-unit helpers matching JavaScript string semantics (`ADR-011`).

use std::cmp::Ordering;

/// JavaScript whitespace check (Unicode whitespace plus BOM `\u{FEFF}`).
#[inline]
#[must_use]
pub fn is_js_whitespace(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// Trim leading/trailing JavaScript whitespace.
#[inline]
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// Count UTF-16 code units (matches JS `String.prototype.length`).
#[inline]
#[must_use]
pub fn utf16_len(s: &str) -> usize {
    let mut len = 0usize;
    for &b in s.as_bytes() {
        // Every non-continuation UTF-8 byte starts a scalar (+1); 4-byte leads (>= 0xF0)
        // encode as a UTF-16 surrogate pair (+1 additional code unit).
        len += usize::from((b & 0xC0) != 0x80) + usize::from(b >= 0xF0);
    }
    len
}

/// Compare two strings in JavaScript UTF-16 code-unit order (`<` / `>`).
#[inline]
#[must_use]
pub fn cmp_utf16(a: &str, b: &str) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        a.as_bytes().cmp(b.as_bytes())
    } else {
        a.encode_utf16().cmp(b.encode_utf16())
    }
}

/// Prefix slice fitting within `max_units` UTF-16 code units without splitting a scalar value.
#[must_use]
pub fn slice_safe_chars(text: &str, max_units: usize) -> &str {
    if max_units == 0 || text.is_empty() {
        return "";
    }
    if text.is_ascii() {
        return text.get(..max_units.min(text.len())).unwrap_or(text);
    }
    let mut units = 0usize;
    let mut end_byte = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        let u = ch.len_utf16();
        if units + u > max_units {
            break;
        }
        units += u;
        end_byte = byte_idx + ch.len_utf8();
    }
    text.get(..end_byte).unwrap_or(text)
}

/// Suffix slice fitting within `max_units` UTF-16 code units without splitting a scalar value.
#[must_use]
pub fn slice_safe_chars_tail(text: &str, max_units: usize) -> &str {
    if max_units == 0 || text.is_empty() {
        return "";
    }
    if text.is_ascii() {
        let start = text.len().saturating_sub(max_units);
        return text.get(start..).unwrap_or(text);
    }
    let mut units = 0usize;
    let mut start_byte = text.len();
    for (byte_idx, ch) in text.char_indices().rev() {
        let u = ch.len_utf16();
        if units + u > max_units {
            break;
        }
        units += u;
        start_byte = byte_idx;
    }
    text.get(start_byte..).unwrap_or(text)
}

/// Prefix slice fitting within `max_bytes` UTF-8 bytes without splitting a scalar value.
#[must_use]
pub fn slice_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if max_bytes == 0 || text.is_empty() {
        return "";
    }
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.get(..end).unwrap_or("")
}

/// Suffix slice fitting within `max_bytes` UTF-8 bytes without splitting a scalar value.
#[must_use]
pub fn slice_utf8_bytes_tail(text: &str, max_bytes: usize) -> &str {
    if max_bytes == 0 || text.is_empty() {
        return "";
    }
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text.get(start..).unwrap_or("")
}

/// Snap a byte index down to the nearest UTF-8 char boundary.
#[inline]
#[must_use]
pub fn floor_boundary(text: &str, idx: usize) -> usize {
    let mut i = idx.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Snap a byte index up to the nearest UTF-8 char boundary.
#[inline]
#[must_use]
pub fn ceil_boundary(text: &str, idx: usize) -> usize {
    let mut i = idx.min(text.len());
    while i < text.len() && !text.is_char_boundary(i) {
        i += 1;
    }
    i
}

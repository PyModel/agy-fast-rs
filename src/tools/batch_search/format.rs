//! Match-centered snippet windowing (`src/tools/batch-search.ts`).

use crate::utils::utf16::{slice_safe_chars, utf16_len};

use super::content::SearchLine;

pub const MAX_SEARCH_LINE_CHARS: usize = 240;

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "bounded non-negative ratio calculation matching TS Math.floor"
)]
fn floor_ratio(value: usize, factor: f64) -> usize {
    if factor <= 0.0 {
        0
    } else {
        (value as f64 * factor).floor() as usize
    }
}

/// Converts UTF-16 window bounds into UTF-8 byte bounds with exact TS surrogate-pair safety.
fn utf16_window_to_bytes(
    text: &str,
    win_start_u16: usize,
    win_end_u16: usize,
    m_start_u16: usize,
) -> (usize, usize, usize, usize) {
    let mut adj_start_u16 = win_start_u16;
    let mut adj_end_u16 = win_end_u16;
    let mut byte_start = text.len();
    let mut byte_end = text.len();
    let mut found_start = false;
    let mut found_end = false;
    let mut u16_pos = 0usize;

    for (b_idx, ch) in text.char_indices() {
        let cu = ch.len_utf16();
        let next_u16 = u16_pos + cu;

        if !found_start {
            if u16_pos == adj_start_u16 {
                byte_start = b_idx;
                found_start = true;
            } else if adj_start_u16 > u16_pos && adj_start_u16 < next_u16 {
                // Lands on low surrogate of a surrogate pair.
                if adj_start_u16 == m_start_u16 {
                    adj_start_u16 = u16_pos;
                    byte_start = b_idx;
                } else {
                    adj_start_u16 = next_u16;
                    byte_start = b_idx + ch.len_utf8();
                }
                found_start = true;
            }
        }

        if !found_end {
            if u16_pos == adj_end_u16 {
                byte_end = b_idx;
                found_end = true;
            } else if adj_end_u16 > u16_pos && adj_end_u16 < next_u16 {
                // Previous code unit is a high surrogate; back off.
                adj_end_u16 = u16_pos;
                byte_end = b_idx;
                found_end = true;
            }
        }

        u16_pos = next_u16;
        if found_start && found_end {
            break;
        }
    }

    if adj_end_u16 < adj_start_u16 {
        adj_end_u16 = adj_start_u16;
        byte_end = byte_start;
    }
    if byte_end < byte_start {
        byte_end = byte_start;
    }
    (byte_start, byte_end, adj_start_u16, adj_end_u16)
}

/// Formats a single matched or context line snippet centered around `[match_start, match_end]`.
#[must_use]
pub fn format_line_snippet(line: &SearchLine, max_chars: usize) -> String {
    let text = line.text.as_str();
    let len = utf16_len(text);
    if len <= max_chars {
        return text.to_string();
    }
    let Some(raw_m_start) = (line.is_match).then_some(line.match_start).flatten() else {
        return format!("{}...", slice_safe_chars(text, max_chars));
    };

    let m_start = raw_m_start.min(len);
    let m_end = line.match_end.unwrap_or(m_start).clamp(m_start, len);

    let prefix = slice_safe_chars(text, max_chars);
    let prefix_len = utf16_len(prefix);
    if m_start < prefix_len && m_end <= prefix_len {
        return format!("{prefix}...");
    }

    let match_len = m_end.saturating_sub(m_start);
    let lead = if match_len >= max_chars {
        floor_ratio(max_chars, 0.1).min(m_start)
    } else {
        floor_ratio(max_chars, 0.35)
            .min(80)
            .min((max_chars - match_len) / 2)
    };

    let mut win_start = m_start.saturating_sub(lead);
    let win_end = (win_start + max_chars).min(len);
    if win_end == len {
        win_start = win_end.saturating_sub(max_chars);
    }

    let (byte_start, byte_end, adj_start, adj_end) =
        utf16_window_to_bytes(text, win_start, win_end, m_start);
    let lead_ellipsis = if adj_start > 0 { "..." } else { "" };
    let trail_ellipsis = if adj_end < len { "..." } else { "" };
    format!(
        "{lead_ellipsis}{}{trail_ellipsis}",
        text.get(byte_start..byte_end).unwrap_or("")
    )
}

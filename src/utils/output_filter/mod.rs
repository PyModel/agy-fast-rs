//! Port of `src/utils/output-filter.ts`.
//!
//! Single-pass regex-free ANSI/terminal normalization, UTF-8 byte & UTF-16 code-unit
//! truncation with water-filling section budgets, fence-safe wire clamping, and
//! compact command output summarization with repetitive log template folding.

mod compact;
mod truncate;

use crate::utils::utf16::is_js_whitespace;

pub use crate::utils::utf16::{
    slice_safe_chars, slice_safe_chars_tail, slice_utf8_bytes, slice_utf8_bytes_tail,
};
pub use compact::{
    CompactCommandOutputMeta, FormatCompactCommandOutputParams, PreparedCompactCommandOutput,
    PreparedOutputKind, fold_repetitive_log_templates, format_compact_command_output,
    format_compact_command_output_with_meta, format_exit_failure_label,
    prepare_compact_command_output, render_prepared_compact_command_output,
};
pub use truncate::{
    DEFAULT_INLINE_MAX_BYTES, FenceTracker, TruncateMode, clamp_text_to_wire_bytes,
    compute_water_fill_budgets, fit_sections_to_budget, fit_sections_to_byte_budget,
    fit_sections_to_byte_budget_with_parts, json_string_encoded_len,
    truncate_head_tail_with_byte_notice, truncate_head_tail_with_notice, truncate_with_byte_notice,
    truncate_with_notice,
};

fn clears_frame(mut text: &str) -> bool {
    while let Some(body) = text.strip_prefix("\x1b[") {
        let params = body.trim_start_matches('?');
        let suffix = params.trim_start_matches(|c: char| c.is_ascii_digit() || c == ';');
        match suffix.as_bytes().first() {
            Some(b'K') => return body.starts_with('K') || body.starts_with("0K"),
            Some(b'm') if body == params => {}
            Some(b'h' | b'l') if body.starts_with('?') => {}
            Some(b'G') if body.starts_with(['G', '0', '1']) && body.len() - suffix.len() <= 1 => {}
            _ => return false,
        }
        text = suffix.get(1..).unwrap_or_default();
    }
    false
}

/// Matches standard ANSI CSI, OSC, DCS/APC/PM/SOS (including truncated/unterminated
/// sequences at end-of-line/EOF), and 2-byte ESC sequences starting at `bytes[0] == 0x1B`.
/// Always returns a byte length ending on an ASCII UTF-8 boundary.
fn match_ansi_escape_len(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 2 || bytes.first().copied() != Some(0x1B) {
        return None;
    }
    match bytes.get(1).copied()? {
        // CSI: ESC '[' [0-?]* [ -/]* ([@-~] | EOL/EOF)
        b'[' => {
            let mut i = 2usize;
            while bytes.get(i).is_some_and(|b| (0x30..=0x3F).contains(b)) {
                i += 1;
            }
            while bytes.get(i).is_some_and(|b| (0x20..=0x2F).contains(b)) {
                i += 1;
            }
            if bytes.get(i).is_some_and(|b| (0x40..=0x7E).contains(b)) {
                Some(i + 1)
            } else if i == bytes.len() || bytes.get(i) == Some(&b'\n') {
                Some(i)
            } else {
                None
            }
        }
        // OSC (`]`) or DCS/APC/PM/SOS (`P`, `_`, `^`, `X`):
        // terminated by BEL (`\x07`) or ST (`ESC \`), or truncated at `\n` / trailing `ESC` / EOF.
        b']' | b'P' | b'_' | b'^' | b'X' => {
            let mut i = 2usize;
            let mut newline = None;
            while let Some(&b) = bytes.get(i) {
                if b == 0x07 {
                    return Some(i + 1);
                }
                if b == 0x1B {
                    if bytes.get(i + 1) == Some(&b'\\') {
                        return Some(i + 2);
                    }
                    if i + 1 == bytes.len() || bytes.get(i + 1) == Some(&b'\n') {
                        return Some(newline.unwrap_or(i + 1));
                    }
                    return Some(newline.unwrap_or(i));
                }
                if b == b'\n' {
                    newline.get_or_insert(i);
                }
                i += 1;
            }
            Some(newline.unwrap_or(i))
        }
        // 2-byte ESC sequences: ESC [@-Z\\-_]
        0x40..=0x5A | 0x5C..=0x5F => Some(2),
        _ => None,
    }
}

/// Chunk-copies ANSI-stripped `text` into reusable `out` without regex backtracking.
pub fn strip_ansi_into(text: &str, out: &mut String) {
    out.clear();
    let bytes = text.as_bytes();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = memchr::memchr(0x1B, bytes.get(i..).unwrap_or(&[])) else {
            break;
        };
        let esc_pos = i + rel;
        if let Some(esc_len) = match_ansi_escape_len(bytes.get(esc_pos..).unwrap_or(&[])) {
            if esc_pos > seg_start {
                out.push_str(text.get(seg_start..esc_pos).unwrap_or(""));
            }
            i = esc_pos + esc_len;
            seg_start = i;
        } else {
            i = esc_pos + 1;
        }
    }
    if seg_start < bytes.len() {
        out.push_str(text.get(seg_start..).unwrap_or(""));
    }
}

/// Strip standard ANSI CSI, OSC, DCS/APC/PM/SOS, and single-character escape sequences from `text`.
pub fn strip_ansi(text: &str) -> String {
    if memchr::memchr(b'\x1B', text.as_bytes()).is_none() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    strip_ansi_into(text, &mut out);
    out
}

fn has_line_erase_seq(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i + 2 < bytes.len() {
        let Some(rel) = memchr::memchr(0x1B, bytes.get(i..).unwrap_or(&[])) else {
            return false;
        };
        let pos = i + rel;
        if bytes.get(pos + 1) == Some(&b'[') {
            match bytes.get(pos + 2) {
                Some(b'K') => return true,
                Some(b'0' | b'2') if bytes.get(pos + 3) == Some(&b'K') => return true,
                _ => {}
            }
        }
        i = pos + 1;
    }
    false
}

fn collapse_backspaces(text: &str) -> String {
    if memchr::memchr(b'\x08', text.as_bytes()).is_none() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '\x08' {
            out.pop();
        } else {
            out.push(ch);
        }
    }
    out
}

/// Clean terminal carriage-return progress overwrites, backspace spinner overwrites (`\x08`),
/// and ANSI line-erase sequences (`\x1b[2K`, `\x1b[K`, `\x1b[0K`) so cleared spinner frames
/// never leak into output.
pub fn normalize_terminal_output(raw: &str) -> String {
    if memchr::memchr3(b'\x1B', b'\r', b'\x08', raw.as_bytes()).is_none() {
        return raw.trim_end_matches(is_js_whitespace).to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut scratch = String::new();
    let mut first_line = true;

    for raw_piece in raw.split('\n') {
        let raw_line = raw_piece.strip_suffix('\r').unwrap_or(raw_piece);
        if raw_line.is_empty() {
            if !first_line {
                out.push('\n');
            }
            first_line = false;
            continue;
        }

        // Fast zero-allocation path for clean lines inside a dirty log.
        if memchr::memchr3(b'\x1B', b'\r', b'\x08', raw_line.as_bytes()).is_none() {
            if !first_line {
                out.push('\n');
            }
            out.push_str(raw_line);
            first_line = false;
            continue;
        }

        let had_line_erase = has_line_erase_seq(raw_line);
        let working = match raw_line.rfind("\x1B[2K") {
            Some(pos) => raw_line.get(pos + 4..).unwrap_or(""),
            None => raw_line,
        };

        if memchr::memchr(b'\r', working.as_bytes()).is_none() && !had_line_erase {
            strip_ansi_into(working, &mut scratch);
            if !first_line {
                out.push('\n');
            }
            if memchr::memchr(b'\x08', scratch.as_bytes()).is_none() {
                out.push_str(&scratch);
            } else {
                out.push_str(&collapse_backspaces(&scratch));
            }
            first_line = false;
            continue;
        }

        let mut current_frame = String::new();
        for (idx, seg) in working.split('\r').enumerate() {
            strip_ansi_into(seg, &mut scratch);
            let clean_seg = collapse_backspaces(&scratch);
            if !clean_seg.is_empty() || (idx > 0 && clears_frame(seg)) {
                current_frame = clean_seg;
            }
        }

        if had_line_erase && current_frame.is_empty() {
            // Transient progress/spinner line explicitly cleared before newline/EOF.
            continue;
        }
        if !first_line {
            out.push('\n');
        }
        out.push_str(&current_frame);
        first_line = false;
    }

    let trimmed_len = out.trim_end_matches(is_js_whitespace).len();
    out.truncate(trimmed_len);
    out
}

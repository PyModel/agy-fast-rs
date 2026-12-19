//! Port of `src/utils/output-filter.ts`.
//!
//! ANSI/terminal normalization, UTF-8 byte & UTF-16 code-unit truncation with
//! water-filling section budgets, and compact command output summarization.

mod compact;
mod truncate;

use std::sync::LazyLock;

use regex::Regex;

use crate::utils::utf16::is_js_whitespace;

pub use crate::utils::utf16::{
    slice_safe_chars, slice_safe_chars_tail, slice_utf8_bytes, slice_utf8_bytes_tail,
};
pub use compact::{
    CompactCommandOutputMeta, FormatCompactCommandOutputParams, PreparedCompactCommandOutput,
    PreparedOutputKind, format_compact_command_output, format_compact_command_output_with_meta,
    format_exit_failure_label, prepare_compact_command_output,
    render_prepared_compact_command_output,
};
pub use truncate::{
    DEFAULT_INLINE_MAX_BYTES, TruncateMode, compute_water_fill_budgets, fit_sections_to_budget,
    fit_sections_to_byte_budget, truncate_head_tail_with_byte_notice,
    truncate_head_tail_with_notice, truncate_with_byte_notice, truncate_with_notice,
};

/// Matches standard ANSI CSI, OSC, DCS/APC/PM/SOS (including unterminated/truncated
/// sequences at end-of-line/EOF), and single-character escape sequences.
static ANSI_REGEX: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\x1B(?:",
        r"\[[0-?]*[ -/]*(?:[@-~]|(?m:$))",
        r"|\][^\x07\x1B]*(?:\x07|\x1B\\)",
        r"|[P_^X][^\x07\x1B]*(?:\x07|\x1B\\)",
        r"|\][^\x07\x1B\n]*(?:\x1B?(?m:$))",
        r"|[P_^X][^\x07\x1B\n]*(?:\x1B?(?m:$))",
        r"|[@-Z\\-_]",
        r")",
    ))
    .ok()
});

static LINE_ERASE_CSI_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\x1B\[(?:2K|0?K)").ok());

static LEADING_CLEAR_TO_EOL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:\x1B\[(?:[0-9;]*m|[01]?G|\?[0-9;]*[hl]))*(?:\x1B\[0?K)+").ok()
});

/// Strip standard ANSI CSI, OSC, DCS/APC/PM/SOS, and single-character escape sequences from `text`.
pub fn strip_ansi(text: &str) -> String {
    if memchr::memchr(b'\x1B', text.as_bytes()).is_none() {
        return text.to_owned();
    }
    ANSI_REGEX.as_ref().map_or_else(
        || text.to_owned(),
        |re| re.replace_all(text, "").into_owned(),
    )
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
    let lf_normalized = raw.replace("\r\n", "\n");
    let mut normalized_lines: Vec<String> = Vec::new();

    for raw_line in lf_normalized.split('\n') {
        if raw_line.is_empty() {
            normalized_lines.push(String::new());
            continue;
        }

        let had_line_erase = LINE_ERASE_CSI_RE
            .as_ref()
            .is_some_and(|re| re.is_match(raw_line));
        let working = match raw_line.rfind("\x1B[2K") {
            Some(pos) => raw_line.get(pos + 4..).unwrap_or(""),
            None => raw_line,
        };

        if !working.contains('\r') && !had_line_erase {
            let stripped = strip_ansi(working);
            normalized_lines.push(collapse_backspaces(&stripped));
            continue;
        }

        let mut current_frame = String::new();
        for (idx, seg) in working.split('\r').enumerate() {
            if idx > 0
                && let Some(re) = LEADING_CLEAR_TO_EOL_RE.as_ref()
                && let Some(m) = re.find(seg)
            {
                let rest = seg.get(m.end()..).unwrap_or("");
                current_frame = collapse_backspaces(&strip_ansi(rest));
                continue;
            }
            let clean_seg = collapse_backspaces(&strip_ansi(seg));
            if !clean_seg.is_empty() {
                current_frame = clean_seg;
            }
        }

        if had_line_erase && current_frame.is_empty() {
            // Transient progress/spinner line explicitly cleared before newline/EOF.
            continue;
        }
        normalized_lines.push(current_frame);
    }

    normalized_lines
        .join("\n")
        .trim_end_matches(is_js_whitespace)
        .to_owned()
}

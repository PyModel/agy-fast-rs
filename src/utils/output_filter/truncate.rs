//! Dual-budget truncation (`UTF-8` bytes and `UTF-16` code units) and
//! water-filling section budget allocators.

use crate::utils::utf16::{
    slice_safe_chars, slice_safe_chars_tail, slice_utf8_bytes, slice_utf8_bytes_tail, utf16_len,
};

/// The most bytes that a tool returns.
///
/// Antigravity shows a result of up to 10,240 bytes, counted after it adds its time stamps and,
/// for a shell command, a carriage return to every line. It saves a longer result to a file and
/// shows the model only the path (or a cut preview for a shell command). The difference covers
/// those additions.
pub const DEFAULT_INLINE_MAX_BYTES: usize = 9_600;

/// Truncation strategy used when fitting text or sections into a budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TruncateMode {
    /// Keep the leading prefix and append a truncation notice.
    #[default]
    Head,
    /// Keep both a leading head (~38%) and trailing tail (~62%) around a folded marker.
    HeadTail,
}

/// Truncate `text` to at most `max_bytes` UTF-8 bytes, keeping head (~38%) and
/// tail (~62%) with a folded-middle byte notice.
#[must_use]
pub fn truncate_head_tail_with_byte_notice(text: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let total_bytes = text.len();
    if total_bytes <= max_bytes {
        return text.to_owned();
    }

    if max_bytes < 120 {
        return truncate_with_byte_notice(text, max_bytes);
    }

    let max_marker_bytes = format!(
        "\n... [truncated: folded {total_bytes} middle bytes; total {total_bytes} bytes] ...\n"
    )
    .len();
    let content_bytes = max_bytes.saturating_sub(max_marker_bytes);
    if content_bytes < 40 {
        return truncate_with_byte_notice(text, max_bytes);
    }

    let head_budget = 16.max(content_bytes.saturating_mul(38) / 100);
    let tail_budget = 24.max(content_bytes.saturating_sub(head_budget));

    let mut head = slice_utf8_bytes(text, head_budget);
    if let Some(last_nl) = head.rfind('\n')
        && last_nl > 0
        && last_nl.saturating_mul(2) > head_budget
    {
        head = head.get(..last_nl).unwrap_or(head);
    }

    let mut tail = slice_utf8_bytes_tail(text, tail_budget);
    if let Some(first_nl) = tail.find('\n') {
        let after = tail.get(first_nl + 1..).unwrap_or("");
        if after.len().saturating_mul(2) > tail_budget {
            tail = after;
        }
    }

    let omitted_bytes = 1.max(
        total_bytes
            .saturating_sub(head.len())
            .saturating_sub(tail.len()),
    );
    let result = format!(
        "{head}\n... [truncated: folded {omitted_bytes} middle bytes; total {total_bytes} bytes] ...\n{tail}"
    );
    if result.len() <= max_bytes {
        result
    } else {
        truncate_with_byte_notice(&result, max_bytes)
    }
}

/// Truncate `text` to at most `max_bytes` UTF-8 bytes, keeping the leading prefix
/// and appending a byte truncation notice when space permits.
#[must_use]
pub fn truncate_with_byte_notice(text: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let total_bytes = text.len();
    if total_bytes <= max_bytes {
        return text.to_owned();
    }

    if max_bytes < 56 {
        if max_bytes <= 3 {
            return slice_utf8_bytes(text, max_bytes).to_owned();
        }
        return format!("{}...", slice_utf8_bytes(text, max_bytes - 3));
    }

    let max_notice_bytes =
        format!("\n... [truncated: showed {total_bytes} of {total_bytes} bytes]").len();
    let cutoff_bytes = max_bytes.saturating_sub(max_notice_bytes);
    if cutoff_bytes < 8 {
        return format!("{}...", slice_utf8_bytes(text, max_bytes - 3));
    }

    let mut slice = slice_utf8_bytes(text, cutoff_bytes);
    if let Some(last_nl) = slice.rfind('\n')
        && last_nl > 0
        && last_nl.saturating_mul(5) > cutoff_bytes.saturating_mul(3)
    {
        slice = slice.get(..last_nl).unwrap_or(slice);
    }

    let shown_bytes = slice.len();
    let result = format!("{slice}\n... [truncated: showed {shown_bytes} of {total_bytes} bytes]");
    if result.len() <= max_bytes {
        result
    } else {
        slice_utf8_bytes(&result, max_bytes).to_owned()
    }
}

/// Truncate `text` to at most `max_chars` UTF-16 code units, keeping head (~38%)
/// and tail (~62%) with a folded-middle char notice.
#[must_use]
pub fn truncate_head_tail_with_notice(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let total_len = utf16_len(text);
    if total_len <= max_chars {
        return text.to_owned();
    }

    if max_chars < 120 {
        return truncate_with_notice(text, max_chars);
    }

    let max_marker_len = format!(
        "\n... [truncated: folded {total_len} middle chars; total {total_len} chars] ...\n"
    )
    .len();
    let content_budget = max_chars.saturating_sub(max_marker_len);
    if content_budget < 40 {
        return truncate_with_notice(text, max_chars);
    }

    let head_budget = 16.max(content_budget.saturating_mul(38) / 100);
    let tail_budget = 24.max(content_budget.saturating_sub(head_budget));

    let mut head = slice_safe_chars(text, head_budget);
    if let Some(last_nl) = head.rfind('\n') {
        let prefix = head.get(..last_nl).unwrap_or(head);
        if utf16_len(prefix).saturating_mul(2) > head_budget {
            head = prefix;
        }
    }

    let mut tail = slice_safe_chars_tail(text, tail_budget);
    if let Some(first_nl) = tail.find('\n') {
        let after = tail.get(first_nl + 1..).unwrap_or("");
        if utf16_len(after).saturating_mul(2) > tail_budget {
            tail = after;
        }
    }

    let omitted_chars = 1.max(
        total_len
            .saturating_sub(utf16_len(head))
            .saturating_sub(utf16_len(tail)),
    );
    let result = format!(
        "{head}\n... [truncated: folded {omitted_chars} middle chars; total {total_len} chars] ...\n{tail}"
    );
    if utf16_len(&result) <= max_chars {
        result
    } else {
        truncate_with_notice(&result, max_chars)
    }
}

/// Truncate `text` to at most `max_chars` UTF-16 code units, keeping the leading
/// prefix and appending a char truncation notice when space permits.
#[must_use]
pub fn truncate_with_notice(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let total_len = utf16_len(text);
    if total_len <= max_chars {
        return text.to_owned();
    }

    if max_chars < 48 {
        if max_chars <= 3 {
            return slice_safe_chars(text, max_chars).to_owned();
        }
        return format!("{}...", slice_safe_chars(text, max_chars - 3));
    }

    let max_notice_len =
        format!("\n... [truncated: showed {total_len} of {total_len} chars]").len();
    let cutoff = max_chars.saturating_sub(max_notice_len);
    if cutoff < 8 {
        return format!("{}...", slice_safe_chars(text, max_chars - 3));
    }

    let mut slice = slice_safe_chars(text, cutoff);
    if let Some(last_nl) = slice.rfind('\n') {
        let prefix = slice.get(..last_nl).unwrap_or(slice);
        if utf16_len(prefix).saturating_mul(5) > cutoff.saturating_mul(3) {
            slice = prefix;
        }
    }

    let shown_chars = utf16_len(slice);
    let result = format!("{slice}\n... [truncated: showed {shown_chars} of {total_len} chars]");
    if utf16_len(&result) <= max_chars {
        result
    } else {
        slice_safe_chars(&result, max_chars).to_owned()
    }
}

/// Pure water-filling budget allocator: items smaller than the current fair
/// share keep their exact size and donate 100% of their unused share to larger
/// items. Sum of returned budgets equals `min(sum(sizes), total_budget)`.
#[must_use]
pub fn compute_water_fill_budgets(sizes: &[usize], total_budget: usize) -> Vec<usize> {
    if sizes.is_empty() {
        return Vec::new();
    }
    let mut budgets = vec![0usize; sizes.len()];
    if total_budget == 0 {
        return budgets;
    }

    let mut remaining_budget = total_budget;
    let mut order: Vec<(usize, usize)> = sizes.iter().copied().enumerate().collect();
    order.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

    let len = order.len();
    for i in 0..len {
        let remaining_count = len - i;
        let share = remaining_budget / remaining_count;
        let Some(&(idx, size)) = order.get(i) else {
            break;
        };
        if size <= share {
            if let Some(slot) = budgets.get_mut(idx) {
                *slot = size;
            }
            remaining_budget -= size;
        } else {
            for j in i..len {
                let rem = len - j;
                let alloc = remaining_budget / rem;
                if let Some(&(j_idx, _)) = order.get(j)
                    && let Some(slot) = budgets.get_mut(j_idx)
                {
                    *slot = alloc;
                }
                remaining_budget -= alloc;
            }
            break;
        }
    }

    budgets
}

/// Water-filling character budget allocator (`UTF-16` code units): short sections
/// keep their full text, and remaining budget is split evenly among longer sections
/// so total joined length stays strictly within `max_chars`.
pub fn fit_sections_to_budget<S: AsRef<str>>(
    sections: &[S],
    max_chars: usize,
    separator: &str,
    truncate_mode: TruncateMode,
) -> String {
    fit_sections_to_budget_with_parts(sections, max_chars, separator, truncate_mode).0
}

fn clip_parts_to_final_body(parts: &[String], separator: &str, final_body: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(parts.len());
    let mut offset = 0usize;
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            if final_body
                .get(offset..)
                .is_some_and(|rest| rest.starts_with(separator))
            {
                offset += separator.len();
            } else {
                out.push(String::new());
                continue;
            }
        }
        let Some(rest) = final_body.get(offset..) else {
            out.push(String::new());
            continue;
        };
        if rest.starts_with(part.as_str()) {
            out.push(part.clone());
            offset += part.len();
        } else {
            out.push(rest.to_owned());
            offset = final_body.len();
        }
    }
    out
}

fn fit_sections_to_budget_with_parts<S: AsRef<str>>(
    sections: &[S],
    max_chars: usize,
    separator: &str,
    truncate_mode: TruncateMode,
) -> (String, Vec<String>) {
    if sections.is_empty() || max_chars == 0 {
        return (String::new(), vec![String::new(); sections.len()]);
    }
    let truncate_char: fn(&str, usize) -> String = match truncate_mode {
        TruncateMode::HeadTail => truncate_head_tail_with_notice,
        TruncateMode::Head => truncate_with_notice,
    };

    let raw_parts: Vec<String> = sections.iter().map(|s| s.as_ref().to_owned()).collect();
    let sep_total = utf16_len(separator).saturating_mul(sections.len().saturating_sub(1));
    let sizes: Vec<usize> = raw_parts.iter().map(|s| utf16_len(s)).collect();
    let total_utf16 = sizes.iter().copied().fold(sep_total, usize::saturating_add);
    if total_utf16 <= max_chars {
        let joined = raw_parts.join(separator);
        return (joined, raw_parts);
    }

    if sep_total >= max_chars {
        let joined = raw_parts.join(separator);
        let clipped = truncate_char(&joined, max_chars);
        let parts = clip_parts_to_final_body(&raw_parts, separator, &clipped);
        return (clipped, parts);
    }

    let budgets = compute_water_fill_budgets(&sizes, max_chars - sep_total);

    let fitted_sections: Vec<String> = raw_parts
        .iter()
        .enumerate()
        .map(|(idx, sec)| truncate_char(sec, budgets.get(idx).copied().unwrap_or(0)))
        .collect();
    let fitted = fitted_sections.join(separator);
    if utf16_len(&fitted) <= max_chars {
        (fitted, fitted_sections)
    } else {
        let clipped = truncate_char(&fitted, max_chars);
        let parts = clip_parts_to_final_body(&fitted_sections, separator, &clipped);
        (clipped, parts)
    }
}

/// Fits sections within both a `UTF-16` character budget and an optional `UTF-8`
/// byte budget, returning both the joined output and each section's exact emitted slice.
pub fn fit_sections_to_byte_budget_with_parts<S: AsRef<str>>(
    sections: &[S],
    max_chars: usize,
    max_bytes: Option<usize>,
    separator: &str,
    truncate_mode: TruncateMode,
) -> (String, Vec<String>) {
    let truncate_bytes: fn(&str, usize) -> String = match truncate_mode {
        TruncateMode::HeadTail => truncate_head_tail_with_byte_notice,
        TruncateMode::Head => truncate_with_byte_notice,
    };
    let (char_fitted, char_parts) =
        fit_sections_to_budget_with_parts(sections, max_chars, separator, truncate_mode);
    let Some(max_b) = max_bytes else {
        return (char_fitted, char_parts);
    };
    if max_b == 0 {
        return (String::new(), vec![String::new(); sections.len()]);
    }
    if char_fitted.len() <= max_b {
        return (char_fitted, char_parts);
    }

    let sep_bytes = separator
        .len()
        .saturating_mul(sections.len().saturating_sub(1));
    if sep_bytes >= max_b {
        let clipped = truncate_bytes(&char_fitted, max_b);
        let parts = clip_parts_to_final_body(&char_parts, separator, &clipped);
        return (clipped, parts);
    }

    let byte_sizes: Vec<usize> = sections.iter().map(|s| s.as_ref().len()).collect();
    let byte_budgets = compute_water_fill_budgets(&byte_sizes, max_b - sep_bytes);

    let byte_fitted_sections: Vec<String> = sections
        .iter()
        .enumerate()
        .map(|(idx, sec)| truncate_bytes(sec.as_ref(), byte_budgets.get(idx).copied().unwrap_or(0)))
        .collect();
    let (mut fitted, mut parts) = (byte_fitted_sections.join(separator), byte_fitted_sections);
    if utf16_len(&fitted) > max_chars {
        (fitted, parts) =
            fit_sections_to_budget_with_parts(&parts, max_chars, separator, truncate_mode);
    }
    if fitted.len() <= max_b {
        (fitted, parts)
    } else {
        let clipped = truncate_bytes(&fitted, max_b);
        let final_parts = clip_parts_to_final_body(&parts, separator, &clipped);
        (clipped, final_parts)
    }
}

/// Fits sections within both a `UTF-16` character budget and an optional `UTF-8`
/// byte budget (water-filling by `UTF-8` byte size when multi-byte characters
/// push the joined string over `max_bytes`).
pub fn fit_sections_to_byte_budget<S: AsRef<str>>(
    sections: &[S],
    max_chars: usize,
    max_bytes: Option<usize>,
    separator: &str,
    truncate_mode: TruncateMode,
) -> String {
    fit_sections_to_byte_budget_with_parts(sections, max_chars, max_bytes, separator, truncate_mode)
        .0
}

/// `CommonMark` fenced code block state tracker (```` ``` ```` and `~~~`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FenceTracker {
    open: Option<(u8, usize)>,
}

impl FenceTracker {
    #[must_use]
    pub const fn new() -> Self {
        Self { open: None }
    }

    pub fn feed_line(&mut self, line: &str) {
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if indent > 3 {
            return;
        }
        let rest = line.get(indent..).unwrap_or("");
        let Some(&fence_char) = rest.as_bytes().first() else {
            return;
        };
        if fence_char != b'`' && fence_char != b'~' {
            return;
        }
        let fence_len = rest.bytes().take_while(|&b| b == fence_char).count();
        if fence_len < 3 {
            return;
        }
        let after_fence = rest.get(fence_len..).unwrap_or("");
        if let Some((open_char, open_len)) = self.open {
            if fence_char == open_char
                && fence_len >= open_len
                && after_fence.bytes().all(|b| b == b' ' || b == b'\t')
            {
                self.open = None;
            }
        } else {
            if fence_char == b'`' && after_fence.contains('`') {
                return;
            }
            self.open = Some((fence_char, fence_len));
        }
    }

    #[must_use]
    pub fn scan(text: &str) -> Self {
        let mut tracker = Self::new();
        for line in text.split('\n') {
            tracker.feed_line(line);
        }
        tracker
    }

    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open.is_some()
    }

    #[must_use]
    pub fn closing_fence(&self) -> Option<String> {
        self.open.map(|(ch, len)| {
            let unit = if ch == b'`' { "`" } else { "~" };
            unit.repeat(len)
        })
    }
}

/// Exact JSON-encoded byte length of `text` (including surrounding `"` quotes).
#[must_use]
pub fn json_string_encoded_len(text: &str) -> usize {
    let mut len = 2usize; // opening and closing quotes
    for b in text.bytes() {
        len += match b {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0C => 2,
            0x00..=0x1F => 6, // \u00XX
            _ => 1,
        };
    }
    len
}

fn slice_prefix_for_json_budget(text: &str, max_json_bytes: usize) -> &str {
    if max_json_bytes <= 2 {
        return "";
    }
    let mut used = 2usize;
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let ch_encoded = if ch.is_ascii() {
            match ch as u8 {
                b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0C => 2,
                0x00..=0x1F => 6,
                _ => 1,
            }
        } else {
            ch.len_utf8()
        };
        if used + ch_encoded > max_json_bytes {
            break;
        }
        used += ch_encoded;
        end = idx + ch.len_utf8();
    }
    text.get(..end).unwrap_or("")
}

fn split_trailing_spill_footer(text: &str) -> (&str, Option<&str>) {
    if let Some(idx) = text.rfind('\n') {
        let tail = &text[idx..];
        if (tail.starts_with("\n... [Full output saved: ")
            || tail.starts_with("\n... [Output saved (capped at "))
            && tail.ends_with(']')
        {
            return (&text[..idx], Some(tail));
        }
    }
    (text, None)
}

/// Clamps `text` so its JSON-encoded representation (plus `envelope_overhead_bytes`) stays within
/// `max_wire_bytes` UTF-8 bytes even with dense quotes/backslashes/newlines, while closing any
/// Markdown code fence left open by truncation and preserving any trailing spill footer.
#[must_use]
pub fn clamp_text_to_wire_bytes(
    text: &str,
    max_wire_bytes: usize,
    envelope_overhead_bytes: usize,
) -> String {
    const WIRE_NOTICE: &str = "\n... [truncated for wire budget]";
    let text_json_budget = max_wire_bytes.saturating_sub(envelope_overhead_bytes);
    if text_json_budget <= 2 {
        return String::new();
    }
    if json_string_encoded_len(text) <= text_json_budget {
        return text.to_owned();
    }

    let (body, spill_footer) = split_trailing_spill_footer(text);
    let (prefix_source, trailer) = if let Some(footer) = spill_footer {
        let combined = format!("{WIRE_NOTICE}{footer}");
        let combined_extra = json_string_encoded_len(&combined).saturating_sub(2);
        if text_json_budget > combined_extra + 2 {
            (body, combined)
        } else {
            let footer_extra = json_string_encoded_len(footer).saturating_sub(2);
            if text_json_budget > footer_extra + 2 {
                (body, footer.to_owned())
            } else {
                (text, WIRE_NOTICE.to_owned())
            }
        }
    } else {
        (text, WIRE_NOTICE.to_owned())
    };

    let trailer_extra = json_string_encoded_len(&trailer).saturating_sub(2);
    if text_json_budget > trailer_extra + 2 {
        let prefix_budget = text_json_budget - trailer_extra;
        let mut prefix = slice_prefix_for_json_budget(prefix_source, prefix_budget);
        if let Some(last_nl) = prefix.rfind('\n')
            && last_nl.saturating_mul(10) > prefix.len().saturating_mul(6)
        {
            prefix = prefix.get(..last_nl).unwrap_or(prefix);
        }
        let mut close = FenceTracker::scan(prefix).closing_fence();
        if let Some(fence) = &close
            && json_string_encoded_len(prefix) + 2 + fence.len() > prefix_budget
        {
            let shorter =
                slice_prefix_for_json_budget(prefix, prefix_budget.saturating_sub(2 + fence.len()));
            if FenceTracker::scan(shorter).closing_fence() == close {
                prefix = shorter;
            } else {
                // The opener itself no longer fits. Retain everything before it.
                let mut tracker = FenceTracker::new();
                let mut safe_end = 0;
                let mut end = 0;
                for line in prefix.split_inclusive('\n') {
                    tracker.feed_line(line);
                    end += line.len();
                    if !tracker.is_open() {
                        safe_end = end;
                    }
                }
                prefix = &prefix[..safe_end];
                close = None;
            }
        }
        let mut out = String::with_capacity(prefix.len() + trailer.len() + 16);
        out.push_str(prefix);
        if let Some(close) = close {
            out.push('\n');
            out.push_str(&close);
        }
        out.push_str(&trailer);
        if json_string_encoded_len(&out) <= text_json_budget {
            return out;
        }
    }

    // A long opening fence may itself exceed half the remaining budget.
    slice_prefix_for_json_budget(WIRE_NOTICE, text_json_budget).to_owned()
}

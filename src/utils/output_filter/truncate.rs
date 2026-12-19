//! Dual-budget truncation (`UTF-8` bytes and `UTF-16` code units) and
//! water-filling section budget allocators.

use crate::utils::utf16::{
    slice_safe_chars, slice_safe_chars_tail, slice_utf8_bytes, slice_utf8_bytes_tail, utf16_len,
};

/// Antigravity spills `call_mcp_tool` responses over ~10 KB UTF-8 to disk
/// (`The output was large and was saved to: ...`), forcing an extra LLM turn
/// to `read_file(output.txt)`. Keeping default tool responses <= 8,800 UTF-8
/// bytes guarantees inline delivery with headroom for timestamp/JSON wrappers.
pub const DEFAULT_INLINE_MAX_BYTES: usize = 8_800;

/// Truncation strategy used when fitting text or sections into a budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TruncateMode {
    /// Keep the leading prefix and append a truncation notice.
    #[default]
    Head,
    /// Keep both a leading head (~38%) and trailing tail (~62%) around a folded marker.
    HeadTail,
}

fn join_sections<S: AsRef<str>>(sections: &[S], separator: &str) -> String {
    if sections.is_empty() {
        return String::new();
    }
    let sep_total = separator
        .len()
        .saturating_mul(sections.len().saturating_sub(1));
    let total_len: usize = sections
        .iter()
        .map(|s| s.as_ref().len())
        .fold(sep_total, usize::saturating_add);
    let mut out = String::with_capacity(total_len);
    for (idx, sec) in sections.iter().enumerate() {
        if idx > 0 {
            out.push_str(separator);
        }
        out.push_str(sec.as_ref());
    }
    out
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
    if sections.is_empty() || max_chars == 0 {
        return String::new();
    }
    let truncate_char: fn(&str, usize) -> String = match truncate_mode {
        TruncateMode::HeadTail => truncate_head_tail_with_notice,
        TruncateMode::Head => truncate_with_notice,
    };

    let sep_total = utf16_len(separator).saturating_mul(sections.len().saturating_sub(1));
    let sizes: Vec<usize> = sections.iter().map(|s| utf16_len(s.as_ref())).collect();
    let total_utf16 = sizes.iter().copied().fold(sep_total, usize::saturating_add);
    if total_utf16 <= max_chars {
        return join_sections(sections, separator);
    }

    if sep_total >= max_chars {
        let joined = join_sections(sections, separator);
        return truncate_char(&joined, max_chars);
    }

    let budgets = compute_water_fill_budgets(&sizes, max_chars - sep_total);

    let fitted_sections: Vec<String> = sections
        .iter()
        .enumerate()
        .map(|(idx, sec)| truncate_char(sec.as_ref(), budgets.get(idx).copied().unwrap_or(0)))
        .collect();
    let fitted = fitted_sections.join(separator);
    if utf16_len(&fitted) <= max_chars {
        fitted
    } else {
        truncate_char(&fitted, max_chars)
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
    let truncate_bytes: fn(&str, usize) -> String = match truncate_mode {
        TruncateMode::HeadTail => truncate_head_tail_with_byte_notice,
        TruncateMode::Head => truncate_with_byte_notice,
    };
    let char_fitted = fit_sections_to_budget(sections, max_chars, separator, truncate_mode);
    let Some(max_b) = max_bytes else {
        return char_fitted;
    };
    if max_b == 0 {
        return String::new();
    }
    if char_fitted.len() <= max_b {
        return char_fitted;
    }

    let sep_bytes = separator
        .len()
        .saturating_mul(sections.len().saturating_sub(1));
    if sep_bytes >= max_b {
        return truncate_bytes(&char_fitted, max_b);
    }

    let byte_sizes: Vec<usize> = sections.iter().map(|s| s.as_ref().len()).collect();
    let byte_budgets = compute_water_fill_budgets(&byte_sizes, max_b - sep_bytes);

    let byte_fitted_sections: Vec<String> = sections
        .iter()
        .enumerate()
        .map(|(idx, sec)| truncate_bytes(sec.as_ref(), byte_budgets.get(idx).copied().unwrap_or(0)))
        .collect();
    let mut fitted = byte_fitted_sections.join(separator);
    if utf16_len(&fitted) > max_chars {
        fitted = fit_sections_to_budget(&byte_fitted_sections, max_chars, separator, truncate_mode);
    }
    if fitted.len() <= max_b {
        fitted
    } else {
        truncate_bytes(&fitted, max_b)
    }
}

//! Compact unified diff generation and byte-budget packing for `apply_edits`.
//! Port of the diff logic from `src/tools/apply-edits.ts`.

use crate::utils::fs_utils::{
    DecodeTextBufferOptions, TextFileEncoding, decode_text_buffer, has_utf8_bom,
};

use super::hunks::{MatchSpan, compute_line_starts, offset_to_line};

const DIFF_CONTEXT_LINES: usize = 2;
const CREATED_DIFF_MAX_LINES: usize = 40;
const DIFF_LCS_CELL_LIMIT: usize = 40_000;

#[derive(Debug, Clone)]
struct DiffOp {
    kind: char,
    line: String,
    old_idx: isize,
    new_idx: isize,
}

fn split_diff_lines(text: &str) -> (Vec<&str>, bool) {
    if text.is_empty() {
        return (Vec::new(), false);
    }
    if let Some(stripped) = text.strip_suffix('\n') {
        return (stripped.split('\n').collect(), true);
    }
    (text.split('\n').collect(), false)
}

fn compute_line_diff_ops(
    old_lines: &[&str],
    new_lines: &[&str],
    old_base: isize,
    new_base: isize,
) -> Vec<DiffOp> {
    let mut ops: Vec<DiffOp> = Vec::new();
    let min_len = old_lines.len().min(new_lines.len());
    let mut prefix = 0usize;
    while prefix < min_len && old_lines.get(prefix) == new_lines.get(prefix) {
        let p_i = isize::try_from(prefix).unwrap_or(0);
        ops.push(DiffOp {
            kind: ' ',
            line: old_lines.get(prefix).copied().unwrap_or("").to_string(),
            old_idx: old_base + p_i,
            new_idx: new_base + p_i,
        });
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < min_len - prefix
        && old_lines.get(old_lines.len() - 1 - suffix)
            == new_lines.get(new_lines.len() - 1 - suffix)
    {
        suffix += 1;
    }

    let a_end = old_lines.len() - suffix;
    let b_end = new_lines.len() - suffix;
    let a_len = a_end - prefix;
    let b_len = b_end - prefix;
    let prefix_i = isize::try_from(prefix).unwrap_or(0);

    if a_len > 0 || b_len > 0 {
        if a_len == 0 {
            for j in prefix..b_end {
                let j_i = isize::try_from(j).unwrap_or(0);
                ops.push(DiffOp {
                    kind: '+',
                    line: new_lines.get(j).copied().unwrap_or("").to_string(),
                    old_idx: old_base + prefix_i,
                    new_idx: new_base + j_i,
                });
            }
        } else if b_len == 0 {
            for i in prefix..a_end {
                let i_i = isize::try_from(i).unwrap_or(0);
                ops.push(DiffOp {
                    kind: '-',
                    line: old_lines.get(i).copied().unwrap_or("").to_string(),
                    old_idx: old_base + i_i,
                    new_idx: new_base + prefix_i,
                });
            }
        } else if a_len.saturating_mul(b_len) <= DIFF_LCS_CELL_LIMIT {
            let cols = b_len + 1;
            let mut dp = vec![0i32; (a_len + 1) * cols];
            for i in (0..a_len).rev() {
                let row = i * cols;
                let next_row = (i + 1) * cols;
                for j in (0..b_len).rev() {
                    let val = if old_lines.get(prefix + i) == new_lines.get(prefix + j) {
                        dp.get(next_row + j + 1).copied().unwrap_or(0) + 1
                    } else {
                        let down = dp.get(next_row + j).copied().unwrap_or(0);
                        let right = dp.get(row + j + 1).copied().unwrap_or(0);
                        down.max(right)
                    };
                    if let Some(cell) = dp.get_mut(row + j) {
                        *cell = val;
                    }
                }
            }
            let mut i = 0usize;
            let mut j = 0usize;
            while i < a_len && j < b_len {
                let i_i = isize::try_from(prefix + i).unwrap_or(0);
                let j_i = isize::try_from(prefix + j).unwrap_or(0);
                if old_lines.get(prefix + i) == new_lines.get(prefix + j) {
                    ops.push(DiffOp {
                        kind: ' ',
                        line: old_lines.get(prefix + i).copied().unwrap_or("").to_string(),
                        old_idx: old_base + i_i,
                        new_idx: new_base + j_i,
                    });
                    i += 1;
                    j += 1;
                } else if dp.get((i + 1) * cols + j).copied().unwrap_or(0)
                    >= dp.get(i * cols + j + 1).copied().unwrap_or(0)
                {
                    ops.push(DiffOp {
                        kind: '-',
                        line: old_lines.get(prefix + i).copied().unwrap_or("").to_string(),
                        old_idx: old_base + i_i,
                        new_idx: new_base + j_i,
                    });
                    i += 1;
                } else {
                    ops.push(DiffOp {
                        kind: '+',
                        line: new_lines.get(prefix + j).copied().unwrap_or("").to_string(),
                        old_idx: old_base + i_i,
                        new_idx: new_base + j_i,
                    });
                    j += 1;
                }
            }
            while i < a_len {
                let i_i = isize::try_from(prefix + i).unwrap_or(0);
                let j_i = isize::try_from(prefix + j).unwrap_or(0);
                ops.push(DiffOp {
                    kind: '-',
                    line: old_lines.get(prefix + i).copied().unwrap_or("").to_string(),
                    old_idx: old_base + i_i,
                    new_idx: new_base + j_i,
                });
                i += 1;
            }
            while j < b_len {
                let i_i = isize::try_from(prefix + i).unwrap_or(0);
                let j_i = isize::try_from(prefix + j).unwrap_or(0);
                ops.push(DiffOp {
                    kind: '+',
                    line: new_lines.get(prefix + j).copied().unwrap_or("").to_string(),
                    old_idx: old_base + i_i,
                    new_idx: new_base + j_i,
                });
                j += 1;
            }
        } else {
            for i in prefix..a_end {
                let i_i = isize::try_from(i).unwrap_or(0);
                ops.push(DiffOp {
                    kind: '-',
                    line: old_lines.get(i).copied().unwrap_or("").to_string(),
                    old_idx: old_base + i_i,
                    new_idx: new_base + prefix_i,
                });
            }
            let a_end_i = isize::try_from(a_end).unwrap_or(0);
            for j in prefix..b_end {
                let j_i = isize::try_from(j).unwrap_or(0);
                ops.push(DiffOp {
                    kind: '+',
                    line: new_lines.get(j).copied().unwrap_or("").to_string(),
                    old_idx: old_base + a_end_i,
                    new_idx: new_base + j_i,
                });
            }
        }
    }

    for s in 0..suffix {
        let old_i = a_end + s;
        let new_i = b_end + s;
        ops.push(DiffOp {
            kind: ' ',
            line: old_lines.get(old_i).copied().unwrap_or("").to_string(),
            old_idx: old_base + isize::try_from(old_i).unwrap_or(0),
            new_idx: new_base + isize::try_from(new_i).unwrap_or(0),
        });
    }
    ops
}

fn format_unified_hunks_from_ops(ops: &[DiffOp], context_lines: usize) -> Vec<String> {
    let change_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(i, op)| (op.kind != ' ').then_some(i))
        .collect();
    let Some(&first_change) = change_indices.first() else {
        return Vec::new();
    };

    let mut clusters: Vec<(usize, usize)> = Vec::new();
    let mut cluster_start = first_change;
    let mut cluster_end = first_change;
    for &idx in change_indices.iter().skip(1) {
        if idx - cluster_end <= context_lines * 2 + 1 {
            cluster_end = idx;
        } else {
            clusters.push((cluster_start, cluster_end));
            cluster_start = idx;
            cluster_end = idx;
        }
    }
    clusters.push((cluster_start, cluster_end));

    let mut out = Vec::with_capacity(clusters.len());
    for (start, end) in clusters {
        let win_start = start.saturating_sub(context_lines);
        let win_end = (ops.len() - 1).min(end + context_lines);
        let hunk_ops = ops.get(win_start..=win_end).unwrap_or(&[]);
        let Some(first_op) = hunk_ops.first() else {
            continue;
        };
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        for op in hunk_ops {
            if op.kind != '+' {
                old_count += 1;
            }
            if op.kind != '-' {
                new_count += 1;
            }
        }
        let old_start = if old_count == 0 {
            first_op.old_idx
        } else {
            first_op.old_idx + 1
        };
        let new_start = if new_count == 0 {
            first_op.new_idx
        } else {
            first_op.new_idx + 1
        };
        let mut hunk = format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@");
        for op in hunk_ops {
            hunk.push('\n');
            hunk.push(op.kind);
            hunk.push_str(&op.line);
        }
        out.push(hunk);
    }
    out
}

struct SpanLineGroup<'a> {
    start_line_idx: usize,
    end_line_idx: usize,
    spans: Vec<&'a MatchSpan>,
}

fn compute_region_new_text(
    normalized_original: &str,
    line_starts: &[usize],
    old_lines_len: usize,
    group: &SpanLineGroup<'_>,
) -> String {
    let byte_start = line_starts.get(group.start_line_idx).copied().unwrap_or(0);
    let byte_end =
        if group.end_line_idx + 1 < line_starts.len() && group.end_line_idx + 1 < old_lines_len {
            line_starts
                .get(group.end_line_idx + 1)
                .copied()
                .unwrap_or(normalized_original.len())
        } else {
            normalized_original.len()
        };
    let mut out = String::new();
    let mut cursor = byte_start;
    for sp in &group.spans {
        if let Some(prefix) = normalized_original.get(cursor..sp.start) {
            out.push_str(prefix);
        }
        out.push_str(&sp.replacement);
        cursor = sp.end;
    }
    if let Some(tail) = normalized_original.get(cursor..byte_end) {
        out.push_str(tail);
    }
    out
}

pub(super) fn build_compact_diff_for_hunk_plans(
    rel_path: &str,
    normalized_original: &str,
    spans: &[MatchSpan],
) -> String {
    if spans.is_empty() {
        return String::new();
    }
    let line_starts = compute_line_starts(normalized_original);
    let (old_lines, old_trailing_nl) = split_diff_lines(normalized_original);
    let max_line_idx = old_lines.len().saturating_sub(1);
    let orig_bytes = normalized_original.as_bytes();

    let mut raw_groups: Vec<SpanLineGroup<'_>> = Vec::new();
    for span in spans {
        let raw_start_line = offset_to_line(&line_starts, span.start) - 1;
        let start_line_idx = max_line_idx.min(raw_start_line);
        let mut end_line_idx = if span.end > span.start {
            max_line_idx.min(offset_to_line(&line_starts, span.end - 1) - 1)
        } else {
            start_line_idx
        };
        if end_line_idx + 1 < old_lines.len()
            && span.end > span.start
            && orig_bytes.get(span.end - 1) == Some(&b'\n')
            && (!span.replacement.is_empty()
                || span.start > line_starts.get(start_line_idx).copied().unwrap_or(0))
            && !span.replacement.ends_with('\n')
        {
            end_line_idx += 1;
        }

        if let Some(prev) = raw_groups.last_mut()
            && start_line_idx <= prev.end_line_idx + DIFF_CONTEXT_LINES * 2 + 1
        {
            prev.end_line_idx = prev.end_line_idx.max(end_line_idx);
            prev.spans.push(span);
        } else {
            raw_groups.push(SpanLineGroup {
                start_line_idx,
                end_line_idx,
                spans: vec![span],
            });
        }
    }

    let mut groups: Vec<SpanLineGroup<'_>> = Vec::new();
    let mut gi = 0usize;
    while let Some(seed) = raw_groups.get(gi) {
        let mut current = SpanLineGroup {
            start_line_idx: seed.start_line_idx,
            end_line_idx: seed.end_line_idx,
            spans: seed.spans.clone(),
        };
        gi += 1;

        loop {
            while let Some(nxt) = raw_groups.get(gi) {
                if nxt.start_line_idx <= current.end_line_idx + DIFF_CONTEXT_LINES * 2 + 1 {
                    current.end_line_idx = current.end_line_idx.max(nxt.end_line_idx);
                    current.spans.extend(nxt.spans.iter().copied());
                    gi += 1;
                } else {
                    break;
                }
            }
            if current.end_line_idx + 1 >= old_lines.len() {
                break;
            }
            let region_new_text = compute_region_new_text(
                normalized_original,
                &line_starts,
                old_lines.len(),
                &current,
            );
            if region_new_text.is_empty() || region_new_text.ends_with('\n') {
                break;
            }
            current.end_line_idx += 1;
        }
        groups.push(current);
    }

    let mut all_hunks: Vec<String> = Vec::new();
    let mut cumulative_delta: isize = 0;

    for group in &groups {
        let region_start = group.start_line_idx;
        let region_end = group.end_line_idx;
        let region_new_text =
            compute_region_new_text(normalized_original, &line_starts, old_lines.len(), group);

        let region_old_lines = old_lines.get(region_start..=region_end).unwrap_or(&[]);
        let (region_new_lines, _) = split_diff_lines(&region_new_text);

        let ctx_before_start = region_start.saturating_sub(DIFF_CONTEXT_LINES);
        let ctx_after_end = old_lines
            .len()
            .saturating_sub(1)
            .min(region_end + DIFF_CONTEXT_LINES);
        let region_start_i = isize::try_from(region_start).unwrap_or(0);
        let new_region_start = region_start_i + cumulative_delta;

        let mut ops: Vec<DiffOp> = Vec::new();
        for i in ctx_before_start..region_start {
            let i_i = isize::try_from(i).unwrap_or(0);
            ops.push(DiffOp {
                kind: ' ',
                line: old_lines.get(i).copied().unwrap_or("").to_string(),
                old_idx: i_i,
                new_idx: i_i + cumulative_delta,
            });
        }
        ops.extend(compute_line_diff_ops(
            region_old_lines,
            &region_new_lines,
            region_start_i,
            new_region_start,
        ));
        let delta_diff = isize::try_from(region_new_lines.len()).unwrap_or(0)
            - isize::try_from(region_old_lines.len()).unwrap_or(0);
        let after_new_delta = cumulative_delta + delta_diff;
        if region_end < ctx_after_end && !old_lines.is_empty() {
            for i in (region_end + 1)..=ctx_after_end {
                let i_i = isize::try_from(i).unwrap_or(0);
                ops.push(DiffOp {
                    kind: ' ',
                    line: old_lines.get(i).copied().unwrap_or("").to_string(),
                    old_idx: i_i,
                    new_idx: i_i + after_new_delta,
                });
            }
        }

        all_hunks.extend(format_unified_hunks_from_ops(&ops, DIFF_CONTEXT_LINES));
        cumulative_delta = after_new_delta;
    }

    if all_hunks.is_empty() {
        let last_old = isize::try_from(old_lines.len()).unwrap_or(0);
        let last_new = last_old + cumulative_delta;
        let note = if old_trailing_nl {
            "trailing newline removed"
        } else {
            "trailing newline added"
        };
        all_hunks.push(format!("@@ -{last_old},0 +{last_new},0 @@\n\\ {note}"));
    }

    format!(
        "--- a/{rel_path}\n+++ b/{rel_path}\n{}",
        all_hunks.join("\n")
    )
}

pub(super) enum Preview {
    Full(String),
    Shortened(String),
}

impl Preview {
    fn text(&self) -> &str {
        match self {
            Self::Full(text) => text,
            Self::Shortened(text) => {
                crate::utils::telemetry::record_wire_clamped();
                text
            }
        }
    }
}

pub(super) fn build_compact_diff_for_create(
    rel_path: &str,
    original_buffer: Option<&[u8]>,
    create_body_normalized: &str,
) -> Option<Preview> {
    let (new_lines, new_trailing_nl) = split_diff_lines(create_body_normalized);
    let Some(orig_buf) = original_buffer else {
        if new_lines.is_empty() {
            return Some(Preview::Full(format!(
                "--- /dev/null\n+++ b/{rel_path}\n@@ -0,0 +0,0 @@\n (empty file)"
            )));
        }
        let shown = new_lines
            .get(..CREATED_DIFF_MAX_LINES.min(new_lines.len()))
            .unwrap_or(&[]);
        let omitted = new_lines.len() - shown.len();
        let body = shown
            .iter()
            .map(|l| format!("+{l}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!(
            "--- /dev/null\n+++ b/{rel_path}\n@@ -0,0 +1,{} @@\n{body}",
            new_lines.len()
        );
        return Some(if omitted > 0 {
            Preview::Shortened(format!("{text}\n... (+{omitted} more created line(s))"))
        } else {
            Preview::Full(text)
        });
    };

    let mut legacy_encoding: Option<TextFileEncoding> = None;
    let raw_old = if let Ok(decoded) = decode_text_buffer(
        orig_buf,
        &DecodeTextBufferOptions {
            decode_utf16: false,
            allow_legacy_encoding: true,
            file_path: Some(rel_path),
        },
    ) {
        if decoded.encoding != TextFileEncoding::Utf8 {
            legacy_encoding = Some(decoded.encoding);
        }
        decoded.content
    } else {
        let payload = if has_utf8_bom(orig_buf) {
            orig_buf.get(3..).unwrap_or(&[])
        } else {
            orig_buf
        };
        String::from_utf8_lossy(payload).into_owned()
    };
    let norm_old = raw_old.replace("\r\n", "\n");
    let (old_lines, old_trailing_nl) = split_diff_lines(&norm_old);
    let ops = compute_line_diff_ops(&old_lines, &new_lines, 0, 0);
    let mut hunks = format_unified_hunks_from_ops(&ops, DIFF_CONTEXT_LINES);
    if hunks.is_empty() {
        if old_trailing_nl == new_trailing_nl {
            if let Some(encoding) = legacy_encoding {
                let utf8_bytes = create_body_normalized.as_bytes();
                let byte_identical = orig_buf == utf8_bytes
                    || (has_utf8_bom(orig_buf) && orig_buf.get(3..) == Some(utf8_bytes));
                if !byte_identical {
                    return Some(Preview::Full(format!(
                        "--- a/{rel_path}\n+++ b/{rel_path}\n@@ encoding conversion @@\n- encoding: {}\n+ encoding: utf-8",
                        encoding.as_str()
                    )));
                }
            }
            return None;
        }
        let note = if old_trailing_nl {
            "trailing newline removed"
        } else {
            "trailing newline added"
        };
        hunks.push(format!(
            "@@ -{},0 +{},0 @@\n\\ {note}",
            old_lines.len(),
            new_lines.len()
        ));
    }
    Some(Preview::Full(format!(
        "--- a/{rel_path}\n+++ b/{rel_path}\n{}",
        hunks.join("\n")
    )))
}

pub(super) fn pack_compact_diffs_within_budget(
    plans: &[super::PlannedWrite],
    max_bytes: usize,
) -> String {
    let diff_blocks: Vec<&str> = plans
        .iter()
        .filter_map(|plan| plan.diff_text.as_ref().map(Preview::text))
        .collect();
    if diff_blocks.is_empty() {
        return String::new();
    }
    if max_bytes >= 140 {
        let joined = diff_blocks.join("\n");
        if joined.len() <= max_bytes {
            return joined;
        }
    }
    crate::utils::telemetry::record_wire_clamped();

    let footer = "\n... [diff truncated to fit 9600B budget; line stats above remain complete]";
    if max_bytes < footer.len() + 80 {
        return String::new();
    }
    let content_budget = max_bytes - footer.len();

    let mut kept: Vec<&str> = Vec::new();
    let mut used_bytes = 0usize;
    let mut truncated = false;

    for &block in &diff_blocks {
        let sep_before_block = usize::from(!kept.is_empty());
        let block_bytes = sep_before_block + block.len();
        if used_bytes + block_bytes <= content_budget {
            kept.extend(block.split('\n'));
            used_bytes += block_bytes;
            continue;
        }

        let block_lines: Vec<&str> = block.split('\n').collect();
        let mut candidate_lines: Vec<&str> = Vec::new();
        let mut candidate_bytes = used_bytes;
        let mut last_body_end = 0usize;

        for (line_idx, &line) in block_lines.iter().enumerate() {
            let sep = usize::from(!kept.is_empty() || !candidate_lines.is_empty());
            let line_bytes = sep + line.len();
            if candidate_bytes + line_bytes > content_budget {
                break;
            }
            candidate_lines.push(line);
            candidate_bytes += line_bytes;
            if line_idx >= 2 && !line.starts_with("@@ ") {
                last_body_end = candidate_lines.len();
            }
        }

        if last_body_end > 0 {
            let valid_slice = candidate_lines.get(..last_body_end).unwrap_or(&[]);
            kept.extend(valid_slice.iter().copied());
            truncated = true;
            break;
        }
        truncated = true;
    }

    if kept.is_empty() {
        return if truncated {
            "... [diff omitted to fit 9600B budget; line stats above remain complete]".to_string()
        } else {
            String::new()
        };
    }
    if truncated {
        format!("{}{footer}", kept.join("\n"))
    } else {
        kept.join("\n")
    }
}

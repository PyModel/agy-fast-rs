//! Port of `src/tools/read-slices.ts` (`quick_outline` and `read_slices`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use regex::Regex;
use serde_json::{Map, Value};

use crate::outliners::{
    BuiltSkeletonSection, SkeletonBlock, SymbolEntry, build_skeleton_section,
    extract_symbols_from_lines, format_standard_outline_section, format_symbol_line,
    pack_skeleton_to_budget,
};
use crate::protocol::mcp::McpToolResult;
use crate::utils::arg_validation::{
    CorruptedItem, EXAMPLE_QUICK_OUTLINE, EXAMPLE_READ_SLICES, EXAMPLE_READ_SLICES_LINE_RANGE,
    EXAMPLE_READ_SLICES_SYMBOLS, ParsedArrayResult, format_corrupted_array_error, is_plain_object,
    parse_maybe_json_array, parse_maybe_string_or_json_array, with_validation_example,
};
use crate::utils::fs_utils::{
    DecodeTextBufferOptions, FileFingerprint, TextFileEncoding, decode_text_buffer,
    fingerprint_from_meta, relative_path, resolve_path, to_posix_path,
};
use crate::utils::output_filter::{
    DEFAULT_INLINE_MAX_BYTES, TruncateMode, fit_sections_to_byte_budget,
};
use crate::utils::symbol_shorthand::{
    split_symbol_shorthand_candidates, split_symbol_shorthand_spec,
};
use crate::utils::utf16::{js_trim, utf16_len};
use crate::utils::workspace_cache::{
    format_did_you_mean_suffix_sync, get_cached_outline, set_cached_outline,
};

const MAX_OUTLINES: usize = 40;
const MAX_SLICE_FILES: usize = 30;
const DEFAULT_MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const SLICE_TRUNCATION_TIP: &str = "\n[tip: MCP responses are hard-capped <=8.8KB inline; for >150 lines across files, use parallel read_file(StartLine, EndLine) (46KB/call, 0 remote check)]";
const OUTLINE_BATCH_TIP: &str = "batch <=5-8 files or use mode=\"skeleton\"";
const SKELETON_BATCH_TIP: &str = "batch <=5-8 files or use read_file/batch_search";

static RE_SLICE_SHORTHAND: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(.+):(\d+(?:-\d+)?(?:\s*,\s*\d+(?:-\d+)?)*)$").ok());
static RE_IMPL_WHERE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?s)\s+where\b.*$").ok());
static RE_IMPL_FOR: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?s)\s+for\s+(.+)$").ok());
static RE_IMPL_REF_PREFIX: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:&(?:\s*'[A-Za-z_]\w*)?(?:\s+mut\b)?\s*)+").ok());
static RE_GO_RECEIVER_QUERY: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\(\s*(?:[A-Za-z_]\w*\s+)?\*?([A-Za-z_]\w*)(?:\[[^\]]*\])?\s*\)\.(.+)$").ok()
});

/// Outline rendering mode for `quick_outline` and internal `read_slices` calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutlineMode {
    Outline,
    Skeleton,
}

/// Detailed result returned by `run_read_slices_detailed` and `run_quick_outline_detailed`.
/// `all_sections_failed` is used by the CLI runner; MCP returns partial/error results with `is_error = false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadSlicesResult {
    pub text: String,
    pub is_error: bool,
    pub all_sections_failed: bool,
}

impl From<ReadSlicesResult> for McpToolResult {
    fn from(value: ReadSlicesResult) -> Self {
        Self {
            text: value.text,
            is_error: value.is_error,
        }
    }
}

struct OwnedCorruptedItem {
    label: String,
    value: Option<Value>,
    expected: &'static str,
}

fn format_owned_corrupted(
    header: &str,
    tool_name: &str,
    items: &[OwnedCorruptedItem],
    fallback_advice: &str,
) -> String {
    let borrowed: Vec<CorruptedItem<'_>> = items
        .iter()
        .map(|it| CorruptedItem {
            label: it.label.clone(),
            value: it.value.as_ref(),
            expected: Some(it.expected),
        })
        .collect();
    format_corrupted_array_error(header, tool_name, &borrowed, fallback_advice)
}

fn corrupted_literal_value(value: Option<bool>) -> Value {
    match value {
        Some(b) => Value::Bool(b),
        None => Value::Null,
    }
}

fn is_null_or_bool(v: &Value) -> bool {
    matches!(v, Value::Null | Value::Bool(_))
}

fn json_stringify(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
}

fn js_to_f64(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => {
            let trimmed = js_trim(s);
            if trimmed.is_empty() {
                0.0
            } else {
                trimmed.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                0.0
            } else if arr.len() == 1 {
                arr.first().map_or(0.0, js_to_f64)
            } else {
                f64::NAN
            }
        }
        Value::Object(_) => f64::NAN,
    }
}

fn js_string_of_value(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .map(js_string_of_value)
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

fn format_outline_truncation_footer(
    omitted_files: usize,
    total_files: usize,
    outline_mode: OutlineMode,
    compact: bool,
) -> String {
    if compact {
        return format!(
            "\n[truncated: {omitted_files}/{total_files} files omitted symbols; budget reached]"
        );
    }
    let tip = match outline_mode {
        OutlineMode::Skeleton => SKELETON_BATCH_TIP,
        OutlineMode::Outline => OUTLINE_BATCH_TIP,
    };
    format!(
        "\n[truncated: {omitted_files}/{total_files} files omitted symbols; budget reached — {tip}]"
    )
}

fn format_nested_omission_footer(omitted_nested: usize, compact: bool) -> String {
    if compact {
        format!("\n... (+{omitted_nested} nested)")
    } else {
        format!("\n... (+{omitted_nested} nested symbols omitted)")
    }
}

fn pick_top_level_omission_footer(
    omitted_top: usize,
    min_start: usize,
    max_end: usize,
    has_omitted_nested: bool,
    avail_chars: isize,
    avail_bytes: isize,
) -> Option<String> {
    let first = if has_omitted_nested {
        format!(
            "\n... (+{omitted_top} more top-level symbols in L{min_start}-L{max_end} omitted, plus nested; use batch_search or read_file)"
        )
    } else {
        format!(
            "\n... (+{omitted_top} more top-level symbols in L{min_start}-L{max_end} omitted; use batch_search or read_file)"
        )
    };
    let candidates = [
        first,
        format!("\n... (+{omitted_top} more in L{min_start}-L{max_end} omitted)"),
        format!("\n... (+{omitted_top} L{min_start}-L{max_end})"),
    ];
    for cand in candidates {
        let c_len = isize::try_from(utf16_len(&cand)).unwrap_or(isize::MAX);
        let b_len = isize::try_from(cand.len()).unwrap_or(isize::MAX);
        if c_len <= avail_chars && b_len <= avail_bytes {
            return Some(cand);
        }
    }
    None
}

struct OutlineLineItem {
    line: String,
    chars: usize,
    bytes: usize,
}

fn pack_outline_to_budget(
    header: &str,
    symbols: &[SymbolEntry],
    char_budget: usize,
    byte_budget: usize,
) -> (String, bool) {
    let items: Vec<OutlineLineItem> = symbols
        .iter()
        .map(|sym| {
            let line = format_symbol_line(sym);
            let chars = utf16_len(&line) + 1;
            let bytes = line.len() + 1;
            OutlineLineItem { line, chars, bytes }
        })
        .collect();

    let header_chars = utf16_len(header);
    let header_bytes = header.len();
    let mut full_chars = header_chars;
    let mut full_bytes = header_bytes;
    for item in &items {
        full_chars += item.chars;
        full_bytes += item.bytes;
    }

    if full_chars <= char_budget && full_bytes <= byte_budget {
        let body = items
            .iter()
            .map(|it| it.line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        return (format!("{header}\n{body}"), false);
    }

    let mut by_depth: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (idx, sym) in symbols.iter().enumerate() {
        by_depth.entry(sym.depth).or_default().push(idx);
    }
    let top_depth = by_depth.keys().next().copied().unwrap_or(0);
    let top_indices = by_depth.get(&top_depth).cloned().unwrap_or_default();
    let nested_total_count = symbols.len().saturating_sub(top_indices.len());

    let mut top_chars = header_chars;
    let mut top_bytes = header_bytes;
    for &idx in &top_indices {
        if let Some(item) = items.get(idx) {
            top_chars += item.chars;
            top_bytes += item.bytes;
        }
    }

    // Branch A: all top-level symbols fit alongside a nested-omission footer
    if nested_total_count > 0 {
        let full_nested_footer = format_nested_omission_footer(nested_total_count, false);
        let compact_nested_footer = format_nested_omission_footer(nested_total_count, true);
        let full_len = utf16_len(&full_nested_footer);
        let compact_len = utf16_len(&compact_nested_footer);
        let fits_full = top_chars + full_len <= char_budget && top_bytes + full_len <= byte_budget;
        let fits_compact = !fits_full
            && top_chars + compact_len <= char_budget
            && top_bytes + compact_len <= byte_budget;

        if fits_full || fits_compact {
            let use_compact = !fits_full;
            let mut selected: BTreeSet<usize> = top_indices.iter().copied().collect();
            let mut used_chars = top_chars;
            let mut used_bytes = top_bytes;
            let mut omitted_nested = nested_total_count;
            let mut stopped = false;

            for (&d, indices) in &by_depth {
                if d == top_depth {
                    continue;
                }
                if stopped {
                    break;
                }
                for &idx in indices {
                    let Some(item) = items.get(idx) else {
                        continue;
                    };
                    let next_omitted = omitted_nested - 1;
                    let next_footer_len = if next_omitted > 0 {
                        utf16_len(&format_nested_omission_footer(next_omitted, use_compact))
                    } else {
                        0
                    };
                    if used_chars + item.chars + next_footer_len <= char_budget
                        && used_bytes + item.bytes + next_footer_len <= byte_budget
                    {
                        selected.insert(idx);
                        used_chars += item.chars;
                        used_bytes += item.bytes;
                        omitted_nested = next_omitted;
                    } else {
                        stopped = true;
                        break;
                    }
                }
            }

            let footer = if omitted_nested > 0 {
                format_nested_omission_footer(omitted_nested, use_compact)
            } else {
                String::new()
            };
            if selected.is_empty() {
                return (format!("{header}{footer}"), omitted_nested > 0);
            }
            let body = selected
                .iter()
                .filter_map(|&idx| items.get(idx).map(|it| it.line.as_str()))
                .collect::<Vec<_>>()
                .join("\n");
            return (format!("{header}\n{body}{footer}"), omitted_nested > 0);
        }
    }

    // Branch B: even top-level symbols overflow budget
    let m = top_indices.len();
    let mut suffix_min_start = vec![0usize; m];
    let mut suffix_max_end = vec![0usize; m];
    for k in (0..m).rev() {
        let Some(&sym_idx) = top_indices.get(k) else {
            continue;
        };
        let Some(sym) = symbols.get(sym_idx) else {
            continue;
        };
        if k + 1 == m {
            if let Some(s) = suffix_min_start.get_mut(k) {
                *s = sym.start_line;
            }
            if let Some(e) = suffix_max_end.get_mut(k) {
                *e = sym.end_line;
            }
        } else {
            let next_min = suffix_min_start
                .get(k + 1)
                .copied()
                .unwrap_or(sym.start_line);
            let next_max = suffix_max_end.get(k + 1).copied().unwrap_or(sym.end_line);
            if let Some(s) = suffix_min_start.get_mut(k) {
                *s = sym.start_line.min(next_min);
            }
            if let Some(e) = suffix_max_end.get_mut(k) {
                *e = sym.end_line.max(next_max);
            }
        }
    }

    let char_budget_i = isize::try_from(char_budget).unwrap_or(isize::MAX);
    let byte_budget_i = isize::try_from(byte_budget).unwrap_or(isize::MAX);

    let try_pack_prefix = |full_tier: bool| -> (usize, String) {
        let mut used_chars = header_chars;
        let mut used_bytes = header_bytes;
        let mut picked_count = 0usize;
        let mut chosen_footer = String::new();

        for (k, &top_idx) in top_indices.iter().enumerate() {
            let next_omitted = m - (k + 1);
            let Some(item) = items.get(top_idx) else {
                continue;
            };
            if next_omitted == 0 {
                if used_chars + item.chars <= char_budget && used_bytes + item.bytes <= byte_budget
                {
                    picked_count = k + 1;
                    chosen_footer.clear();
                }
                break;
            }
            let rem_chars =
                char_budget_i - isize::try_from(used_chars + item.chars).unwrap_or(isize::MAX);
            let rem_bytes =
                byte_budget_i - isize::try_from(used_bytes + item.bytes).unwrap_or(isize::MAX);
            let min_s = suffix_min_start.get(k + 1).copied().unwrap_or(1);
            let max_e = suffix_max_end.get(k + 1).copied().unwrap_or(1);
            let cand_footer = if full_tier {
                let full = if nested_total_count > 0 {
                    format!(
                        "\n... (+{next_omitted} more top-level symbols in L{min_s}-L{max_e} omitted, plus nested; use batch_search or read_file)"
                    )
                } else {
                    format!(
                        "\n... (+{next_omitted} more top-level symbols in L{min_s}-L{max_e} omitted; use batch_search or read_file)"
                    )
                };
                if isize::try_from(utf16_len(&full)).unwrap_or(isize::MAX) <= rem_chars
                    && isize::try_from(full.len()).unwrap_or(isize::MAX) <= rem_bytes
                {
                    Some(full)
                } else {
                    None
                }
            } else {
                pick_top_level_omission_footer(
                    next_omitted,
                    min_s,
                    max_e,
                    nested_total_count > 0,
                    rem_chars,
                    rem_bytes,
                )
            };

            if let Some(footer) = cand_footer {
                used_chars += item.chars;
                used_bytes += item.bytes;
                picked_count = k + 1;
                chosen_footer = footer;
            } else {
                break;
            }
        }
        (picked_count, chosen_footer)
    };

    let (mut picked_count, mut chosen_footer) = try_pack_prefix(true);
    if picked_count == 0 {
        (picked_count, chosen_footer) = try_pack_prefix(false);
    }

    if picked_count > 0 {
        let picked_lines = top_indices
            .iter()
            .take(picked_count)
            .filter_map(|&idx| items.get(idx).map(|it| it.line.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        return (
            format!("{header}\n{picked_lines}{chosen_footer}"),
            picked_count < m || nested_total_count > 0,
        );
    }

    let fallback_footer = if m > 0 {
        pick_top_level_omission_footer(
            m,
            suffix_min_start.first().copied().unwrap_or(1),
            suffix_max_end.first().copied().unwrap_or(1),
            nested_total_count > 0,
            char_budget_i - isize::try_from(header_chars).unwrap_or(isize::MAX),
            byte_budget_i - isize::try_from(header_bytes).unwrap_or(isize::MAX),
        )
    } else {
        None
    };
    let text = match fallback_footer {
        Some(f) => format!("{header}{f}"),
        None => header.to_string(),
    };
    (text, true)
}

fn compute_water_fill_budgets(sizes: &[usize], total_budget: usize) -> Vec<usize> {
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

    for (i, &(idx, size)) in order.iter().enumerate() {
        let remaining_count = order.len() - i;
        let share = remaining_budget / remaining_count;
        if size <= share {
            if let Some(slot) = budgets.get_mut(idx) {
                *slot = size;
            }
            remaining_budget -= size;
        } else {
            for (j, &(j_idx, _)) in order.iter().enumerate().skip(i) {
                let rem = order.len() - j;
                let alloc = remaining_budget / rem;
                if let Some(slot) = budgets.get_mut(j_idx) {
                    *slot = alloc;
                }
                remaining_budget -= alloc;
            }
            break;
        }
    }
    budgets
}

enum RawSliceRequest {
    Parsed {
        path: String,
        ranges: Vec<(f64, f64)>,
    },
    RawObject(Map<String, Value>),
}

struct SymbolSliceRequest {
    path: String,
    names: Vec<String>,
}

fn parse_slice_shorthand(
    raw: &str,
    label: &str,
    slice_format_error: &mut Option<String>,
) -> Option<RawSliceRequest> {
    let trimmed = js_trim(raw);
    let caps = RE_SLICE_SHORTHAND
        .as_ref()
        .and_then(|re| re.captures(trimmed));
    let Some(caps) = caps else {
        if slice_format_error.is_none() {
            *slice_format_error = Some(with_validation_example(
                &format!(
                    "Error: {label} must use 'path:start-end' or 'path:start1-end1,start2-end2' format (got {}).",
                    json_stringify(&Value::String(raw.to_string()))
                ),
                EXAMPLE_READ_SLICES_LINE_RANGE,
            ));
        }
        return None;
    };
    let path_part = caps.get(1).map_or("", |m| js_trim(m.as_str()));
    let ranges_part = caps.get(2).map_or("", |m| m.as_str());
    if path_part.is_empty() {
        if slice_format_error.is_none() {
            *slice_format_error = Some(with_validation_example(
                &format!(
                    "Error: {label} must use 'path:start-end' or 'path:start1-end1,start2-end2' format (got {}).",
                    json_stringify(&Value::String(raw.to_string()))
                ),
                EXAMPLE_READ_SLICES_LINE_RANGE,
            ));
        }
        return None;
    }
    let ranges: Vec<(f64, f64)> = ranges_part
        .split(',')
        .map(|part| {
            let seg = js_trim(part);
            if let Some((a, b)) = seg.split_once('-') {
                (
                    a.parse::<f64>().unwrap_or(f64::NAN),
                    b.parse::<f64>().unwrap_or(f64::NAN),
                )
            } else {
                let n = seg.parse::<f64>().unwrap_or(f64::NAN);
                (n, n)
            }
        })
        .collect();
    Some(RawSliceRequest::Parsed {
        path: path_part.to_string(),
        ranges,
    })
}

fn parse_symbol_shorthand(
    raw: &str,
    label: &str,
    slice_format_error: &mut Option<String>,
    base_cwd: &Path,
) -> Option<SymbolSliceRequest> {
    let candidates = split_symbol_shorthand_candidates(raw);
    if candidates.is_empty() {
        if slice_format_error.is_none() {
            *slice_format_error = Some(with_validation_example(
                &format!(
                    "Error: {label} must use 'path::sym1,sym2' or 'path#sym' format (got {}).",
                    json_stringify(&Value::String(raw.to_string()))
                ),
                EXAMPLE_READ_SLICES_SYMBOLS,
            ));
        }
        return None;
    }
    let split = if candidates.len() == 1 {
        candidates.first().cloned()?
    } else {
        let existing: Vec<_> = candidates
            .iter()
            .filter(|cand| {
                let path = resolve_path(&cand.file_path, Some(base_cwd));
                std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
            })
            .cloned()
            .collect();
        match existing.len() {
            1 => existing.into_iter().next()?,
            0 => split_symbol_shorthand_spec(raw).or_else(|| candidates.first().cloned())?,
            _ => {
                if slice_format_error.is_none() {
                    *slice_format_error = Some(with_validation_example(
                        &format!(
                            "Error: {label} is ambiguous because multiple candidate files exist (got {}); use explicit 'path::sym1,sym2' or {{ path, names }}.",
                            json_stringify(&Value::String(raw.to_string()))
                        ),
                        EXAMPLE_READ_SLICES_SYMBOLS,
                    ));
                }
                return None;
            }
        }
    };
    let names: Vec<String> = split
        .names_part
        .split(',')
        .map(|s| js_trim(s).to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if split.file_path.is_empty() || names.is_empty() {
        if slice_format_error.is_none() {
            *slice_format_error = Some(with_validation_example(
                &format!(
                    "Error: {label} must provide both file path and symbol name(s) (got {}).",
                    json_stringify(&Value::String(raw.to_string()))
                ),
                EXAMPLE_READ_SLICES_SYMBOLS,
            ));
        }
        return None;
    }
    Some(SymbolSliceRequest {
        path: split.file_path,
        names,
    })
}

fn strip_leading_angle_generics(raw: &str) -> &str {
    let trimmed = js_trim(raw);
    if !trimmed.starts_with('<') {
        return trimmed;
    }
    let mut angle = 0usize;
    for (byte_idx, ch) in trimmed.char_indices() {
        if ch == '<' {
            angle += 1;
        } else if ch == '>' {
            angle = angle.saturating_sub(1);
            if angle == 0 {
                return js_trim(trimmed.get(byte_idx + ch.len_utf8()..).unwrap_or(""));
            }
        }
    }
    trimmed
}

fn strip_trailing_angle_generics(raw: &str) -> &str {
    let trimmed = js_trim(raw);
    if let Some(lt_idx) = trimmed.find('<')
        && lt_idx > 0
    {
        js_trim(trimmed.get(..lt_idx).unwrap_or(""))
    } else {
        trimmed
    }
}

fn strip_impl_ref_and_generics(raw: &str) -> String {
    let mut s = js_trim(raw).to_string();
    if let Some(re) = RE_IMPL_REF_PREFIX.as_ref() {
        s = js_trim(&re.replace(&s, "")).to_string();
    }
    strip_trailing_angle_generics(&s).to_string()
}

fn extract_container_names(kind: &str, raw_name: &str) -> Vec<String> {
    let mut name = js_trim(raw_name).to_string();
    let mut names: Vec<String> = Vec::new();
    let mut push_with_last_seg = |cand: String| {
        if cand.is_empty() {
            return;
        }
        let last_seg = cand
            .rsplit("::")
            .next()
            .filter(|seg| !seg.is_empty() && *seg != cand.as_str())
            .map(str::to_string);
        if !names.contains(&cand) {
            names.push(cand);
        }
        if let Some(seg) = last_seg
            && !names.contains(&seg)
        {
            names.push(seg);
        }
    };

    if kind == "impl" {
        name = strip_leading_angle_generics(&name).to_string();
        if let Some(re) = RE_IMPL_WHERE.as_ref() {
            name = js_trim(&re.replace(&name, "")).to_string();
        }
        if let Some(re) = RE_IMPL_FOR.as_ref()
            && let Some(m) = re.find(&name)
            && let Some(caps) = re.captures(&name)
            && let Some(ty_m) = caps.get(1)
        {
            let trait_part = js_trim(name.get(..m.start()).unwrap_or(""));
            let type_part = strip_impl_ref_and_generics(ty_m.as_str());
            push_with_last_seg(type_part);
            let trait_clean = strip_impl_ref_and_generics(trait_part);
            push_with_last_seg(trait_clean);
            return names;
        }
        push_with_last_seg(strip_impl_ref_and_generics(&name));
        return names;
    }
    push_with_last_seg(strip_trailing_angle_generics(&name).to_string());
    names
}

fn is_container_symbol_kind(kind: &str) -> bool {
    matches!(
        kind,
        "class" | "interface" | "struct" | "impl" | "trait" | "mod" | "namespace" | "module"
    )
}

fn normalize_qualified_sep(name: &str) -> String {
    name.replace("::", ".")
}

fn normalize_symbol_query(raw: &str) -> String {
    let trimmed = js_trim(raw);
    if let Some(re) = RE_GO_RECEIVER_QUERY.as_ref()
        && let Some(caps) = re.captures(trimmed)
        && let (Some(recv), Some(method)) = (caps.get(1), caps.get(2))
    {
        return format!("{}.{}", recv.as_str(), js_trim(method.as_str()));
    }
    if let Some(rest) = trimmed.strip_prefix('*')
        && rest.contains('.')
    {
        return rest.to_string();
    }
    trimmed.to_string()
}

fn is_ascii_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn contains_word_bounded(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let h_bytes = haystack.as_bytes();
    let n_bytes = needle.as_bytes();
    let lead_word = n_bytes.first().is_some_and(|&b| is_ascii_word_byte(b));
    let trail_word = n_bytes.last().is_some_and(|&b| is_ascii_word_byte(b));
    let mut start = 0usize;
    while let Some(rel) = haystack.get(start..).and_then(|s| s.find(needle)) {
        let pos = start + rel;
        let end = pos + needle.len();
        let lead_ok =
            !lead_word || pos == 0 || h_bytes.get(pos - 1).is_none_or(|&b| !is_ascii_word_byte(b));
        let trail_ok = !trail_word
            || end >= h_bytes.len()
            || h_bytes.get(end).is_none_or(|&b| !is_ascii_word_byte(b));
        if lead_ok && trail_ok {
            return true;
        }
        start = pos + 1;
        while start < haystack.len() && !haystack.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

fn is_stable_outline_read(abs_path: &Path, before: FileFingerprint, raw_bytes: usize) -> bool {
    if raw_bytes as u64 != before.size {
        return false;
    }
    let Ok(after_meta) = std::fs::metadata(abs_path) else {
        return false;
    };
    if !after_meta.is_file() {
        return false;
    }
    let after = fingerprint_from_meta(&after_meta);
    after.mtime_ms == before.mtime_ms
        && after.ctime_ms == before.ctime_ms
        && after.size == before.size
        && (before.ino == 0 || after.ino == before.ino)
        && (before.dev == 0 || after.dev == before.dev)
}

fn format_io_stat_error(err: &std::io::Error, abs_path: &Path) -> (String, bool) {
    if err.kind() == ErrorKind::NotFound {
        (
            format!(
                "ENOENT: no such file or directory, stat '{}'",
                abs_path.display()
            ),
            true,
        )
    } else {
        (format!("{err}: {}", abs_path.display()), false)
    }
}

fn open_file_for_slice_read(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags};
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = rustix::fs::open(path, flags, Mode::empty()).map_err(std::io::Error::from)?;
        Ok(std::fs::File::from(fd))
    }
    #[cfg(not(unix))]
    {
        std::fs::File::open(path)
    }
}

struct LoadedFile {
    lines: Vec<String>,
    total_lines: usize,
    raw_bytes: usize,
    encoding: TextFileEncoding,
    fingerprint: FileFingerprint,
}

fn read_text_file_bounded_single_open(
    abs_path: &Path,
    max_bytes: u64,
    stop_after_line: Option<usize>,
) -> Result<LoadedFile, (String, bool)> {
    let file = open_file_for_slice_read(abs_path).map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            format_io_stat_error(&err, abs_path)
        } else if std::fs::metadata(abs_path).is_ok_and(|m| !m.is_file()) {
            (format!("Not a regular file: {}", abs_path.display()), false)
        } else {
            format_io_stat_error(&err, abs_path)
        }
    })?;
    let meta = file
        .metadata()
        .map_err(|err| format_io_stat_error(&err, abs_path))?;
    if !meta.is_file() {
        return Err((format!("Not a regular file: {}", abs_path.display()), false));
    }
    if meta.len() > max_bytes {
        return Err((
            format!(
                "File exceeds maximum size ({} bytes > {max_bytes} bytes): {}",
                meta.len(),
                abs_path.display()
            ),
            false,
        ));
    }
    let limit = max_bytes.saturating_add(1);
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(1024 * 1024));
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| (format!("{err}: {}", abs_path.display()), false))?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err((
            format!(
                "File exceeds maximum size ({} bytes > {max_bytes} bytes): {}",
                buf.len(),
                abs_path.display()
            ),
            false,
        ));
    }
    let label = abs_path.display().to_string();
    let decoded = decode_text_buffer(
        &buf,
        &DecodeTextBufferOptions {
            decode_utf16: true,
            allow_legacy_encoding: true,
            file_path: Some(&label),
        },
    )
    .map_err(|msg| (msg, false))?;

    let content_bytes = decoded.content.as_bytes();
    let total_lines = memchr::memchr_iter(b'\n', content_bytes).count() + 1;
    let mut split = decoded.content.split('\n').peekable();
    let mut lines: Vec<String> = Vec::new();
    while stop_after_line.is_none_or(|cap| lines.len() < cap) {
        let Some(segment) = split.next() else {
            break;
        };
        let terminated_by_lf = split.peek().is_some();
        let line = if terminated_by_lf {
            segment.strip_suffix('\r').unwrap_or(segment)
        } else {
            segment
        };
        lines.push(line.to_string());
    }
    Ok(LoadedFile {
        lines,
        total_lines,
        raw_bytes: buf.len(),
        encoding: decoded.encoding,
        fingerprint: fingerprint_from_meta(&meta),
    })
}

enum PreloadedFile {
    CachedOutline {
        line_count: usize,
        encoding: TextFileEncoding,
        symbols: Vec<SymbolEntry>,
    },
    Loaded {
        file: LoadedFile,
        symbols: Option<Vec<SymbolEntry>>,
    },
}

struct FileLoadPlan {
    abs_path: PathBuf,
    needs_outline_cache_only: bool,
    needs_full_lines: bool,
    needs_symbols: bool,
    max_slice_end: Option<usize>,
}

type PreloadSlot = Option<(PathBuf, Result<PreloadedFile, (String, bool)>)>;

fn ensure_plan<'a>(
    map: &'a mut HashMap<PathBuf, FileLoadPlan>,
    order: &mut Vec<PathBuf>,
    abs_path: PathBuf,
) -> &'a mut FileLoadPlan {
    map.entry(abs_path.clone()).or_insert_with(|| {
        order.push(abs_path.clone());
        FileLoadPlan {
            abs_path,
            needs_outline_cache_only: false,
            needs_full_lines: false,
            needs_symbols: false,
            max_slice_end: None,
        }
    })
}

fn execute_file_load_plan(plan: &FileLoadPlan) -> Result<PreloadedFile, (String, bool)> {
    if plan.needs_outline_cache_only {
        match std::fs::metadata(&plan.abs_path) {
            Ok(meta) => {
                if !meta.is_file() {
                    return Err((
                        format!("Not a regular file: {}", plan.abs_path.display()),
                        false,
                    ));
                }
                let fp = fingerprint_from_meta(&meta);
                if let Some(cached) = get_cached_outline(&plan.abs_path, fp) {
                    return Ok(PreloadedFile::CachedOutline {
                        line_count: cached.line_count,
                        encoding: cached.encoding,
                        symbols: cached.symbols,
                    });
                }
            }
            Err(err) => return Err(format_io_stat_error(&err, &plan.abs_path)),
        }
    }

    let stop_after = if plan.needs_full_lines || plan.needs_symbols {
        None
    } else {
        plan.max_slice_end
    };
    let loaded =
        read_text_file_bounded_single_open(&plan.abs_path, DEFAULT_MAX_FILE_BYTES, stop_after)?;
    let symbols = if plan.needs_symbols {
        let abs_str = plan.abs_path.to_string_lossy();
        let stable = is_stable_outline_read(&plan.abs_path, loaded.fingerprint, loaded.raw_bytes);
        let cached = if !plan.needs_outline_cache_only && stable {
            get_cached_outline(&plan.abs_path, loaded.fingerprint).map(|c| c.symbols)
        } else {
            None
        };
        let extracted = if let Some(s) = cached {
            s
        } else {
            let s = extract_symbols_from_lines(&abs_str, &loaded.lines);
            if stable {
                set_cached_outline(
                    &plan.abs_path,
                    loaded.fingerprint,
                    loaded.total_lines,
                    loaded.encoding,
                    s.clone(),
                );
            }
            s
        };
        Some(extracted)
    } else {
        None
    };

    Ok(PreloadedFile::Loaded {
        file: loaded,
        symbols,
    })
}

fn preload_unique_files(
    plans: Vec<FileLoadPlan>,
) -> HashMap<PathBuf, Result<PreloadedFile, (String, bool)>> {
    if plans.len() <= 1 {
        let mut map = HashMap::with_capacity(plans.len());
        for plan in plans {
            let res = execute_file_load_plan(&plan);
            map.insert(plan.abs_path, res);
        }
        return map;
    }

    let workers = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .clamp(2, 8)
        .min(plans.len());
    let next_idx = AtomicUsize::new(0);
    let mut results: Vec<PreloadSlot> = (0..plans.len()).map(|_| None).collect();

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let plans_ref = &plans;
            let cursor = &next_idx;
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let idx = cursor.fetch_add(1, Ordering::AcqRel);
                    let Some(plan) = plans_ref.get(idx) else {
                        break;
                    };
                    let res = execute_file_load_plan(plan);
                    local.push((idx, plan.abs_path.clone(), res));
                }
                local
            }));
        }
        for h in handles {
            if let Ok(local) = h.join() {
                for (idx, path, res) in local {
                    if let Some(slot) = results.get_mut(idx) {
                        *slot = Some((path, res));
                    }
                }
            }
        }
    });

    let mut map = HashMap::with_capacity(plans.len());
    for (idx, item) in results.into_iter().enumerate() {
        if let Some((path, res)) = item {
            map.insert(path, res);
        } else if let Some(plan) = plans.get(idx) {
            let res = execute_file_load_plan(plan);
            map.insert(plan.abs_path.clone(), res);
        }
    }
    map
}

fn format_encoding_tag(encoding: TextFileEncoding) -> &'static str {
    if matches!(encoding, TextFileEncoding::Gb18030) {
        " [encoding: gb18030 (read-only)]"
    } else {
        ""
    }
}

fn rel_display_path(base_cwd: &Path, abs_path: &Path) -> String {
    let rel = to_posix_path(&relative_path(base_cwd, abs_path));
    if rel.is_empty() {
        abs_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        rel
    }
}

enum RenderedSection {
    Outline {
        header: String,
        symbols: Vec<SymbolEntry>,
        full_text: String,
    },
    Skeleton {
        header: String,
        blocks: Vec<SkeletonBlock>,
        full_text: String,
    },
    Static {
        full_text: String,
    },
    Error {
        full_text: String,
    },
}

impl RenderedSection {
    fn from_built(built: BuiltSkeletonSection) -> Self {
        match built {
            BuiltSkeletonSection::Skeleton {
                header,
                blocks,
                full_text,
            } => Self::Skeleton {
                header,
                blocks,
                full_text,
            },
            BuiltSkeletonSection::Outline {
                header,
                symbols,
                full_text,
            } => Self::Outline {
                header,
                symbols,
                full_text,
            },
            BuiltSkeletonSection::Static { full_text } => Self::Static { full_text },
        }
    }

    fn full_text(&self) -> &str {
        match self {
            Self::Outline { full_text, .. }
            | Self::Skeleton { full_text, .. }
            | Self::Static { full_text }
            | Self::Error { full_text } => full_text,
        }
    }

    fn into_full_text(self) -> String {
        match self {
            Self::Outline { full_text, .. }
            | Self::Skeleton { full_text, .. }
            | Self::Static { full_text }
            | Self::Error { full_text } => full_text,
        }
    }

    const fn is_error(&self) -> bool {
        matches!(self, Self::Error { .. })
    }
}

fn format_f64_trunc_for_display(v: f64) -> String {
    if v.is_finite() {
        #[expect(clippy::cast_possible_truncation, reason = "validated finite")]
        let i = v.trunc() as i64;
        i.to_string()
    } else {
        v.to_string()
    }
}

fn f64_to_i64_sat(v: f64) -> i64 {
    let t = v.trunc();
    #[expect(clippy::cast_precision_loss, reason = "bounds check before cast")]
    if t >= i64::MAX as f64 {
        i64::MAX
    } else if t <= i64::MIN as f64 {
        i64::MIN
    } else {
        #[expect(clippy::cast_possible_truncation, reason = "bounds-checked above")]
        let i = t as i64;
        i
    }
}

struct QualifiedSym<'a> {
    sym: &'a SymbolEntry,
    qualified_name: String,
    exact_names: Vec<String>,
    exact_names_lower: Vec<String>,
}

fn build_qualified_symbols<'a>(all_symbols: &'a [SymbolEntry]) -> Vec<QualifiedSym<'a>> {
    let mut qualified: Vec<QualifiedSym<'a>> = Vec::with_capacity(all_symbols.len());
    // Each entry: (primary_name, all_names_for_container, end_line, depth)
    let mut container_stack: Vec<(String, Vec<String>, usize, usize)> = Vec::new();

    for sym in all_symbols {
        while let Some(&(_, _, end_line, depth)) = container_stack.last() {
            if end_line < sym.start_line || depth >= sym.depth {
                container_stack.pop();
            } else {
                break;
            }
        }
        let immediate_parent = container_stack
            .last()
            .map_or("", |(name, _, _, _)| name.as_str());
        let full_chain = container_stack
            .iter()
            .map(|(name, _, _, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        let already_prefixed = !immediate_parent.is_empty()
            && (sym
                .name
                .strip_prefix(immediate_parent)
                .is_some_and(|rest| rest.starts_with('.') || rest.starts_with("::")));
        let qualified_name = if already_prefixed || full_chain.is_empty() {
            sym.name.clone()
        } else {
            format!("{full_chain}.{}", sym.name)
        };
        let immediate_name = if already_prefixed || immediate_parent.is_empty() {
            sym.name.clone()
        } else {
            format!("{immediate_parent}.{}", sym.name)
        };

        let mut exact_names: Vec<String> = Vec::with_capacity(8);
        let mut push_name = |cand: String| {
            if cand.is_empty() {
                return;
            }
            let norm = normalize_qualified_sep(&cand);
            if !exact_names.contains(&cand) {
                exact_names.push(cand);
            }
            if !exact_names.contains(&norm) {
                exact_names.push(norm);
            }
        };
        push_name(qualified_name.clone());
        push_name(immediate_name);
        push_name(sym.name.clone());

        // Support trailing segment matching (e.g. Go `Server.Handle` -> `Handle`, Rust `foo::Bar` -> `Bar`).
        if let Some((_, tail)) = sym.name.rsplit_once('.')
            && !tail.is_empty()
        {
            push_name(tail.to_string());
        }
        if let Some((_, tail)) = sym.name.rsplit_once("::")
            && !tail.is_empty()
        {
            push_name(tail.to_string());
        }

        // Support Rust `impl Trait for Type` (both `Trait::method` and `Type::method` and last path segments).
        if let Some((_, parent_aliases, _, _)) = container_stack.last() {
            for alias in parent_aliases {
                push_name(format!("{alias}.{}", sym.name));
                if let Some((_, tail)) = sym.name.rsplit_once("::")
                    && !tail.is_empty()
                {
                    push_name(format!("{alias}.{tail}"));
                }
            }
        }

        let exact_names_lower = exact_names.iter().map(|s| s.to_lowercase()).collect();
        qualified.push(QualifiedSym {
            sym,
            qualified_name,
            exact_names,
            exact_names_lower,
        });

        if is_container_symbol_kind(&sym.kind) {
            let cnames = extract_container_names(&sym.kind, &sym.name);
            if let Some(primary) = cnames.first().cloned() {
                container_stack.push((primary, cnames, sym.end_line, sym.depth));
            }
        }
    }
    qualified
}

fn run_read_slices_sync(
    args: &Map<String, Value>,
    default_cwd: &Path,
    outline_mode: OutlineMode,
) -> ReadSlicesResult {
    let raw_outlines = args.get("outlines");
    let raw_slices = args.get("slices");
    let raw_line_ranges = args.get("lineRanges");
    let raw_symbols = args.get("symbols");
    let base_cwd = match args.get("cwd").and_then(Value::as_str) {
        Some(c) if !c.is_empty() => resolve_path(c, Some(default_cwd)),
        _ => resolve_path(&default_cwd.to_string_lossy(), None),
    };

    let has_non_null_selector = raw_outlines.is_some_and(|v| !v.is_null())
        || raw_slices.is_some_and(|v| !v.is_null())
        || raw_line_ranges.is_some_and(|v| !v.is_null())
        || raw_symbols.is_some_and(|v| !v.is_null());

    let mut corrupted_items: Vec<OwnedCorruptedItem> = Vec::new();
    let mut slice_format_error: Option<String> = None;

    let mut outlines: Vec<String> = Vec::new();
    if let Some(val) = raw_outlines
        && (!has_non_null_selector || !val.is_null())
    {
        match parse_maybe_string_or_json_array(Some(val)) {
            ParsedArrayResult::CorruptedLiteral { value, .. } => {
                corrupted_items.push(OwnedCorruptedItem {
                    label: "outlines".to_string(),
                    value: Some(corrupted_literal_value(value)),
                    expected: "an array of file path strings",
                });
            }
            ParsedArrayResult::Missing { detail }
            | ParsedArrayResult::InvalidJson { detail }
            | ParsedArrayResult::WrongType { detail } => {
                if is_null_or_bool(val) {
                    corrupted_items.push(OwnedCorruptedItem {
                        label: "outlines".to_string(),
                        value: Some(val.clone()),
                        expected: "an array of file path strings",
                    });
                } else {
                    slice_format_error = Some(with_validation_example(
                        &format!(
                            "Error: 'outlines' must be an array of non-empty file path strings ({detail})."
                        ),
                        EXAMPLE_READ_SLICES,
                    ));
                }
            }
            ParsedArrayResult::Ok(items) => {
                let mut valid = Vec::with_capacity(items.len());
                for (i, item) in items.iter().enumerate() {
                    if is_null_or_bool(item) {
                        corrupted_items.push(OwnedCorruptedItem {
                            label: format!("outlines[{i}]"),
                            value: Some(item.clone()),
                            expected: "a non-empty file path string",
                        });
                    } else if let Some(s) = item.as_str()
                        && !js_trim(s).is_empty()
                    {
                        valid.push(s.to_string());
                    } else if slice_format_error.is_none() {
                        slice_format_error = Some(with_validation_example(
                            &format!("Error: outlines[{i}] must be a non-empty file path string."),
                            EXAMPLE_READ_SLICES,
                        ));
                    }
                }
                if corrupted_items.is_empty() && slice_format_error.is_none() {
                    outlines = valid;
                }
            }
        }
    }

    let mut slices: Vec<RawSliceRequest> = Vec::new();
    if let Some(val) = raw_slices
        && (!has_non_null_selector || !val.is_null())
    {
        match parse_maybe_json_array(Some(val)) {
            ParsedArrayResult::CorruptedLiteral { value, .. } => {
                corrupted_items.push(OwnedCorruptedItem {
                    label: "slices".to_string(),
                    value: Some(corrupted_literal_value(value)),
                    expected: "an array of slice objects ({ path, ranges }) or 'path:start-end' strings",
                });
            }
            ParsedArrayResult::Missing { detail }
            | ParsedArrayResult::InvalidJson { detail }
            | ParsedArrayResult::WrongType { detail } => {
                if is_null_or_bool(val) {
                    corrupted_items.push(OwnedCorruptedItem {
                        label: "slices".to_string(),
                        value: Some(val.clone()),
                        expected: "an array of slice objects ({ path, ranges }) or 'path:start-end' strings",
                    });
                } else if slice_format_error.is_none() {
                    slice_format_error = Some(with_validation_example(
                        &format!(
                            "Error: 'slices' must be an array of slice objects ({{ path, ranges }}) or 'path:start-end' strings ({detail})."
                        ),
                        EXAMPLE_READ_SLICES,
                    ));
                }
            }
            ParsedArrayResult::Ok(items) => {
                let mut normalized = Vec::new();
                for (i, item) in items.into_iter().enumerate() {
                    if let Value::String(s) = item {
                        if let Some(parsed) = parse_slice_shorthand(
                            &s,
                            &format!("slices[{i}]"),
                            &mut slice_format_error,
                        ) {
                            normalized.push(parsed);
                        }
                        continue;
                    }
                    if is_null_or_bool(&item) {
                        corrupted_items.push(OwnedCorruptedItem {
                            label: format!("slices[{i}]"),
                            value: Some(item),
                            expected: "a slice object ({ path, ranges }) or 'path:start-end' string",
                        });
                        continue;
                    }
                    let Value::Object(obj) = item else {
                        if slice_format_error.is_none() {
                            slice_format_error = Some(with_validation_example(
                                &format!(
                                    "Error: slices[{i}] must be a slice object ({{ path, ranges }}) or 'path:start-end' string."
                                ),
                                EXAMPLE_READ_SLICES,
                            ));
                        }
                        continue;
                    };
                    if let Some(ranges_val) = obj.get("ranges") {
                        if is_null_or_bool(ranges_val) {
                            corrupted_items.push(OwnedCorruptedItem {
                                label: format!("slices[{i}].ranges"),
                                value: Some(ranges_val.clone()),
                                expected: "an array of [startLine, endLine] pairs",
                            });
                        } else if let Value::Array(arr) = ranges_val {
                            for (j, r) in arr.iter().enumerate() {
                                if is_null_or_bool(r) {
                                    corrupted_items.push(OwnedCorruptedItem {
                                        label: format!("slices[{i}].ranges[{j}]"),
                                        value: Some(r.clone()),
                                        expected: "a [startLine, endLine] pair",
                                    });
                                }
                            }
                        } else if slice_format_error.is_none() {
                            slice_format_error = Some(with_validation_example(
                                &format!(
                                    "Error: slices[{i}].ranges must be an array of [startLine, endLine] pairs."
                                ),
                                EXAMPLE_READ_SLICES,
                            ));
                        }
                    }
                    normalized.push(RawSliceRequest::RawObject(obj));
                }
                if corrupted_items.is_empty() {
                    slices.extend(normalized);
                }
            }
        }
    }

    if let Some(val) = raw_line_ranges
        && (!has_non_null_selector || !val.is_null())
    {
        match parse_maybe_string_or_json_array(Some(val)) {
            ParsedArrayResult::CorruptedLiteral { value, .. } => {
                corrupted_items.push(OwnedCorruptedItem {
                    label: "lineRanges".to_string(),
                    value: Some(corrupted_literal_value(value)),
                    expected: "an array of 'path:start-end' strings",
                });
            }
            ParsedArrayResult::Missing { detail }
            | ParsedArrayResult::InvalidJson { detail }
            | ParsedArrayResult::WrongType { detail } => {
                if is_null_or_bool(val) {
                    corrupted_items.push(OwnedCorruptedItem {
                        label: "lineRanges".to_string(),
                        value: Some(val.clone()),
                        expected: "an array of 'path:start-end' strings",
                    });
                } else if slice_format_error.is_none() {
                    slice_format_error = Some(with_validation_example(
                        &format!(
                            "Error: 'lineRanges' must be an array of 'path:start-end' strings ({detail})."
                        ),
                        EXAMPLE_READ_SLICES_LINE_RANGE,
                    ));
                }
            }
            ParsedArrayResult::Ok(items) => {
                let mut normalized = Vec::new();
                for (i, item) in items.iter().enumerate() {
                    if is_null_or_bool(item) {
                        corrupted_items.push(OwnedCorruptedItem {
                            label: format!("lineRanges[{i}]"),
                            value: Some(item.clone()),
                            expected: "a 'path:start-end' string",
                        });
                    } else if let Some(s) = item.as_str()
                        && !js_trim(s).is_empty()
                    {
                        if let Some(parsed) = parse_slice_shorthand(
                            s,
                            &format!("lineRanges[{i}]"),
                            &mut slice_format_error,
                        ) {
                            normalized.push(parsed);
                        }
                    } else if slice_format_error.is_none() {
                        slice_format_error = Some(with_validation_example(
                            &format!(
                                "Error: lineRanges[{i}] must be a non-empty 'path:start-end' string."
                            ),
                            EXAMPLE_READ_SLICES_LINE_RANGE,
                        ));
                    }
                }
                if corrupted_items.is_empty() {
                    slices.extend(normalized);
                }
            }
        }
    }

    let mut symbol_requests: Vec<SymbolSliceRequest> = Vec::new();
    if let Some(val) = raw_symbols
        && (!has_non_null_selector || !val.is_null())
    {
        match parse_maybe_string_or_json_array(Some(val)) {
            ParsedArrayResult::CorruptedLiteral { value, .. } => {
                corrupted_items.push(OwnedCorruptedItem {
                    label: "symbols".to_string(),
                    value: Some(corrupted_literal_value(value)),
                    expected: "an array of 'path::sym1,sym2' strings or { path, names } objects",
                });
            }
            ParsedArrayResult::Missing { detail }
            | ParsedArrayResult::InvalidJson { detail }
            | ParsedArrayResult::WrongType { detail } => {
                if is_null_or_bool(val) {
                    corrupted_items.push(OwnedCorruptedItem {
                        label: "symbols".to_string(),
                        value: Some(val.clone()),
                        expected: "an array of 'path::sym1,sym2' strings or { path, names } objects",
                    });
                } else if slice_format_error.is_none() {
                    slice_format_error = Some(with_validation_example(
                        &format!(
                            "Error: 'symbols' must be an array of 'path::sym1,sym2' strings or {{ path, names }} objects ({detail})."
                        ),
                        EXAMPLE_READ_SLICES_SYMBOLS,
                    ));
                }
            }
            ParsedArrayResult::Ok(items) => {
                let mut normalized = Vec::new();
                for (i, item) in items.iter().enumerate() {
                    if is_null_or_bool(item) {
                        corrupted_items.push(OwnedCorruptedItem {
                            label: format!("symbols[{i}]"),
                            value: Some(item.clone()),
                            expected: "a 'path::sym1,sym2' string or { path, names } object",
                        });
                        continue;
                    }
                    if let Some(s) = item.as_str() {
                        if js_trim(s).is_empty() {
                            if slice_format_error.is_none() {
                                slice_format_error = Some(with_validation_example(
                                    &format!(
                                        "Error: symbols[{i}] must be a non-empty 'path::sym1,sym2' or 'path#sym' string."
                                    ),
                                    EXAMPLE_READ_SLICES_SYMBOLS,
                                ));
                            }
                            continue;
                        }
                        if let Some(parsed) = parse_symbol_shorthand(
                            s,
                            &format!("symbols[{i}]"),
                            &mut slice_format_error,
                            &base_cwd,
                        ) {
                            normalized.push(parsed);
                        }
                        continue;
                    }
                    if !is_plain_object(item) {
                        if slice_format_error.is_none() {
                            slice_format_error = Some(with_validation_example(
                                &format!(
                                    "Error: symbols[{i}] must be a 'path::sym1,sym2' string or {{ path, names }} object."
                                ),
                                EXAMPLE_READ_SLICES_SYMBOLS,
                            ));
                        }
                        continue;
                    }
                    let Some(obj) = item.as_object() else {
                        continue;
                    };
                    let mut item_valid = true;
                    let mut path_str: Option<&str> = None;
                    match obj.get("path") {
                        Some(p) if is_null_or_bool(p) => {
                            corrupted_items.push(OwnedCorruptedItem {
                                label: format!("symbols[{i}].path"),
                                value: Some(p.clone()),
                                expected: "a non-empty file path string",
                            });
                            item_valid = false;
                        }
                        Some(Value::String(s)) if !js_trim(s).is_empty() => {
                            path_str = Some(s.as_str());
                        }
                        _ => {
                            if slice_format_error.is_none() {
                                slice_format_error = Some(with_validation_example(
                                    &format!(
                                        "Error: symbols[{i}].path must be a non-empty file path string."
                                    ),
                                    EXAMPLE_READ_SLICES_SYMBOLS,
                                ));
                            }
                            item_valid = false;
                        }
                    }

                    let raw_names = obj.get("names");
                    let mut valid_names: Vec<String> = Vec::new();
                    match parse_maybe_string_or_json_array(raw_names) {
                        ParsedArrayResult::CorruptedLiteral { value, .. } => {
                            corrupted_items.push(OwnedCorruptedItem {
                                label: format!("symbols[{i}].names"),
                                value: Some(corrupted_literal_value(value)),
                                expected: "a non-empty array of symbol name strings",
                            });
                            item_valid = false;
                        }
                        ParsedArrayResult::Missing { detail }
                        | ParsedArrayResult::InvalidJson { detail }
                        | ParsedArrayResult::WrongType { detail } => {
                            if raw_names.is_some_and(is_null_or_bool) {
                                corrupted_items.push(OwnedCorruptedItem {
                                    label: format!("symbols[{i}].names"),
                                    value: raw_names.cloned(),
                                    expected: "a non-empty array of symbol name strings",
                                });
                            } else if slice_format_error.is_none() {
                                slice_format_error = Some(with_validation_example(
                                    &format!(
                                        "Error: symbols[{i}].names must be a non-empty array of symbol name strings ({detail})."
                                    ),
                                    EXAMPLE_READ_SLICES_SYMBOLS,
                                ));
                            }
                            item_valid = false;
                        }
                        ParsedArrayResult::Ok(name_items) => {
                            for (j, name_item) in name_items.iter().enumerate() {
                                if is_null_or_bool(name_item) {
                                    corrupted_items.push(OwnedCorruptedItem {
                                        label: format!("symbols[{i}].names[{j}]"),
                                        value: Some(name_item.clone()),
                                        expected: "a non-empty symbol name string",
                                    });
                                    item_valid = false;
                                } else if let Some(ns) = name_item.as_str()
                                    && !js_trim(ns).is_empty()
                                {
                                    valid_names.push(js_trim(ns).to_string());
                                } else {
                                    if slice_format_error.is_none() {
                                        slice_format_error = Some(with_validation_example(
                                            &format!(
                                                "Error: symbols[{i}].names[{j}] must be a non-empty symbol name string."
                                            ),
                                            EXAMPLE_READ_SLICES_SYMBOLS,
                                        ));
                                    }
                                    item_valid = false;
                                }
                            }
                            if item_valid && valid_names.is_empty() {
                                if slice_format_error.is_none() {
                                    slice_format_error = Some(with_validation_example(
                                        &format!(
                                            "Error: symbols[{i}].names must contain at least one symbol name."
                                        ),
                                        EXAMPLE_READ_SLICES_SYMBOLS,
                                    ));
                                }
                                item_valid = false;
                            }
                        }
                    }

                    if item_valid && let Some(ps) = path_str {
                        normalized.push(SymbolSliceRequest {
                            path: js_trim(ps).to_string(),
                            names: valid_names,
                        });
                    }
                }
                if corrupted_items.is_empty() {
                    symbol_requests.extend(normalized);
                }
            }
        }
    }

    if !corrupted_items.is_empty() {
        return ReadSlicesResult {
            text: format_owned_corrupted(
                "Validation failed",
                "read_slices",
                &corrupted_items,
                "immediately fall back to parallel built-in read_file(StartLine, EndLine) calls.",
            ),
            is_error: true,
            all_sections_failed: false,
        };
    }
    if let Some(err) = slice_format_error {
        return ReadSlicesResult {
            text: err,
            is_error: true,
            all_sections_failed: false,
        };
    }

    if outlines.is_empty() && slices.is_empty() && symbol_requests.is_empty() {
        return ReadSlicesResult {
            text: with_validation_example(
                "Error: provide at least one entry in 'outlines', 'slices', 'lineRanges', or 'symbols'.",
                EXAMPLE_READ_SLICES,
            ),
            is_error: true,
            all_sections_failed: false,
        };
    }
    if outlines.len() > MAX_OUTLINES || slices.len() + symbol_requests.len() > MAX_SLICE_FILES {
        return ReadSlicesResult {
            text: format!(
                "Error: limits exceeded (max {MAX_OUTLINES} outlines and {MAX_SLICE_FILES} slice/symbol files per call)."
            ),
            is_error: true,
            all_sections_failed: false,
        };
    }

    let raw_max_chars = args
        .get("maxChars")
        .filter(|v| !v.is_null())
        .map_or(8_500.0, js_to_f64);
    let max_chars = if raw_max_chars.is_finite() {
        let clamped = raw_max_chars.trunc().clamp(
            1000.0,
            #[expect(
                clippy::cast_precision_loss,
                reason = "DEFAULT_INLINE_MAX_BYTES is 8800"
            )]
            {
                DEFAULT_INLINE_MAX_BYTES as f64
            },
        );
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to [1000, DEFAULT_INLINE_MAX_BYTES]"
        )]
        {
            clamped as usize
        }
    } else {
        8_500
    };
    let max_bytes = DEFAULT_INLINE_MAX_BYTES;

    let mut remaining_suggest_hints = 5usize;
    let mut section_entries: Vec<RenderedSection> = Vec::new();

    // Build parallel preload plan for all unique files across outlines, slices, and symbol requests.
    let mut plan_order: Vec<PathBuf> = Vec::new();
    let mut plan_map: HashMap<PathBuf, FileLoadPlan> = HashMap::new();

    for raw_path in &outlines {
        let abs_path = resolve_path(raw_path, Some(&base_cwd));
        let entry = ensure_plan(&mut plan_map, &mut plan_order, abs_path);
        entry.needs_symbols = true;
        if outline_mode == OutlineMode::Skeleton {
            entry.needs_full_lines = true;
        } else {
            entry.needs_outline_cache_only = true;
        }
    }

    for req in &slices {
        let (path_str, raw_ranges): (&str, Vec<Option<(Value, Value)>>) = match req {
            RawSliceRequest::Parsed { path, ranges } => {
                let mapped = ranges
                    .iter()
                    .map(|&(a, b)| {
                        let va = serde_json::Number::from_f64(a)
                            .map_or(Value::String("NaN".to_string()), Value::Number);
                        let vb = serde_json::Number::from_f64(b)
                            .map_or(Value::String("NaN".to_string()), Value::Number);
                        Some((va, vb))
                    })
                    .collect();
                (path.as_str(), mapped)
            }
            RawSliceRequest::RawObject(obj) => {
                let Some(ps) = obj.get("path").and_then(Value::as_str) else {
                    continue;
                };
                let Some(Value::Array(arr)) = obj.get("ranges") else {
                    continue;
                };
                if js_trim(ps).is_empty() || arr.is_empty() {
                    continue;
                }
                let mapped = arr
                    .iter()
                    .map(|r| match r {
                        Value::Array(pair) if pair.len() >= 2 => {
                            let a = pair.first().cloned().unwrap_or(Value::Null);
                            let b = pair.get(1).cloned().unwrap_or(Value::Null);
                            Some((a, b))
                        }
                        _ => None,
                    })
                    .collect();
                (ps, mapped)
            }
        };
        if js_trim(path_str).is_empty() || raw_ranges.is_empty() {
            continue;
        }
        let abs_path = resolve_path(path_str, Some(&base_cwd));
        let entry = ensure_plan(&mut plan_map, &mut plan_order, abs_path);
        entry.needs_outline_cache_only = false;
        let mut req_max_end = 0usize;
        for pair in raw_ranges.into_iter().flatten() {
            let sf = js_to_f64(&pair.0).trunc();
            let ef = js_to_f64(&pair.1).trunc();
            if sf.is_finite() && ef.is_finite() {
                let rs = f64_to_i64_sat(sf);
                let re = f64_to_i64_sat(ef);
                if re >= 1 && rs <= re {
                    let end_u = usize::try_from(re).unwrap_or(usize::MAX);
                    req_max_end = req_max_end.max(end_u);
                }
            }
        }
        entry.max_slice_end = Some(
            entry
                .max_slice_end
                .map_or(req_max_end, |prev| prev.max(req_max_end)),
        );
    }

    for req in &symbol_requests {
        let abs_path = resolve_path(&req.path, Some(&base_cwd));
        let entry = ensure_plan(&mut plan_map, &mut plan_order, abs_path);
        entry.needs_outline_cache_only = false;
        entry.needs_full_lines = true;
        entry.needs_symbols = true;
    }

    let plans: Vec<FileLoadPlan> = plan_order
        .into_iter()
        .filter_map(|p| plan_map.remove(&p))
        .collect();
    let preloaded = preload_unique_files(plans);

    // Process outlines
    for raw_path in &outlines {
        let abs_path = resolve_path(raw_path, Some(&base_cwd));
        let rel_path = rel_display_path(&base_cwd, &abs_path);
        let heading = match outline_mode {
            OutlineMode::Skeleton => "Skeleton",
            OutlineMode::Outline => "Outline",
        };

        match preloaded.get(&abs_path) {
            Some(Ok(PreloadedFile::CachedOutline {
                line_count,
                encoding,
                symbols,
            })) => {
                let built = format_standard_outline_section(
                    &rel_path,
                    *line_count,
                    symbols.clone(),
                    format_encoding_tag(*encoding),
                );
                section_entries.push(RenderedSection::from_built(built));
            }
            Some(Ok(PreloadedFile::Loaded { file, symbols })) => {
                let abs_str = abs_path.to_string_lossy();
                let syms = symbols.as_deref().map_or_else(
                    || extract_symbols_from_lines(&abs_str, &file.lines),
                    ToOwned::to_owned,
                );
                let encoding_tag = format_encoding_tag(file.encoding);
                let built = match outline_mode {
                    OutlineMode::Skeleton => build_skeleton_section(
                        &rel_path,
                        &abs_str,
                        &file.lines,
                        &syms,
                        encoding_tag,
                    ),
                    OutlineMode::Outline => format_standard_outline_section(
                        &rel_path,
                        file.total_lines,
                        syms,
                        encoding_tag,
                    ),
                };
                section_entries.push(RenderedSection::from_built(built));
            }
            Some(Err((msg, is_enoent))) => {
                let hint = if *is_enoent && remaining_suggest_hints > 0 {
                    remaining_suggest_hints -= 1;
                    format_did_you_mean_suffix_sync(&abs_path, &base_cwd, false)
                } else {
                    String::new()
                };
                section_entries.push(RenderedSection::Error {
                    full_text: format!("## {heading}: {rel_path}\nERROR: {msg}{hint}"),
                });
            }
            None => {
                section_entries.push(RenderedSection::Error {
                    full_text: format!(
                        "## {heading}: {rel_path}\nERROR: Failed to load file: {}",
                        abs_path.display()
                    ),
                });
            }
        }
    }

    // Process slices
    for req in &slices {
        let (path_str, raw_ranges): (&str, Vec<Option<(Value, Value)>>) = match req {
            RawSliceRequest::Parsed { path, ranges } => {
                let mapped = ranges
                    .iter()
                    .map(|&(a, b)| {
                        let va = serde_json::Number::from_f64(a)
                            .map_or(Value::String("NaN".to_string()), Value::Number);
                        let vb = serde_json::Number::from_f64(b)
                            .map_or(Value::String("NaN".to_string()), Value::Number);
                        Some((va, vb))
                    })
                    .collect();
                (path.as_str(), mapped)
            }
            RawSliceRequest::RawObject(obj) => {
                let Some(ps) = obj.get("path").and_then(Value::as_str) else {
                    section_entries.push(RenderedSection::Error {
                        full_text: "## Slice: (invalid)\nERROR: 'path' must be a non-empty string"
                            .to_string(),
                    });
                    continue;
                };
                if js_trim(ps).is_empty() {
                    section_entries.push(RenderedSection::Error {
                        full_text: "## Slice: (invalid)\nERROR: 'path' must be a non-empty string"
                            .to_string(),
                    });
                    continue;
                }
                let abs_path = resolve_path(ps, Some(&base_cwd));
                let rel_path = rel_display_path(&base_cwd, &abs_path);
                let Some(Value::Array(arr)) = obj.get("ranges") else {
                    section_entries.push(RenderedSection::Error {
                        full_text: format!(
                            "## Slice: {rel_path}\nERROR: 'ranges' must be a non-empty array of [startLine, endLine] pairs"
                        ),
                    });
                    continue;
                };
                if arr.is_empty() {
                    section_entries.push(RenderedSection::Error {
                        full_text: format!(
                            "## Slice: {rel_path}\nERROR: 'ranges' must be a non-empty array of [startLine, endLine] pairs"
                        ),
                    });
                    continue;
                }
                let mapped = arr
                    .iter()
                    .map(|r| match r {
                        Value::Array(pair) if pair.len() >= 2 => {
                            let a = pair.first().cloned().unwrap_or(Value::Null);
                            let b = pair.get(1).cloned().unwrap_or(Value::Null);
                            Some((a, b))
                        }
                        _ => None,
                    })
                    .collect();
                (ps, mapped)
            }
        };

        if js_trim(path_str).is_empty() {
            section_entries.push(RenderedSection::Error {
                full_text: "## Slice: (invalid)\nERROR: 'path' must be a non-empty string"
                    .to_string(),
            });
            continue;
        }
        let abs_path = resolve_path(path_str, Some(&base_cwd));
        let rel_path = rel_display_path(&base_cwd, &abs_path);
        if raw_ranges.is_empty() {
            section_entries.push(RenderedSection::Error {
                full_text: format!(
                    "## Slice: {rel_path}\nERROR: 'ranges' must be a non-empty array of [startLine, endLine] pairs"
                ),
            });
            continue;
        }

        match preloaded.get(&abs_path) {
            Some(Ok(PreloadedFile::Loaded { file: loaded, .. })) => {
                let total_lines = loaded.total_lines;
                let total_lines_i = i64::try_from(total_lines).unwrap_or(i64::MAX);
                let mut blocks: Vec<String> = Vec::new();
                let mut has_valid_range = false;
                let mut emitted_intervals: BTreeMap<usize, usize> = BTreeMap::new();

                for range_opt in raw_ranges {
                    let Some((va, vb)) = range_opt else {
                        blocks.push("ERROR: each range must be [startLine, endLine]".to_string());
                        continue;
                    };
                    let raw_start_f = js_to_f64(&va).trunc();
                    let raw_end_f = js_to_f64(&vb).trunc();
                    if !raw_start_f.is_finite() || !raw_end_f.is_finite() {
                        blocks.push(format!(
                            "ERROR: invalid range [{}, {}]",
                            js_string_of_value(&va),
                            js_string_of_value(&vb)
                        ));
                        continue;
                    }
                    let raw_start = f64_to_i64_sat(raw_start_f);
                    let raw_end = f64_to_i64_sat(raw_end_f);
                    if raw_start > raw_end {
                        blocks.push(format!(
                            "ERROR: startLine ({}) > endLine ({})",
                            format_f64_trunc_for_display(raw_start_f),
                            format_f64_trunc_for_display(raw_end_f)
                        ));
                        continue;
                    }
                    if raw_end < 1 {
                        blocks.push(format!(
                            "ERROR: endLine ({}) must be >= 1",
                            format_f64_trunc_for_display(raw_end_f)
                        ));
                        continue;
                    }
                    let start = raw_start.max(1);
                    let end = total_lines_i.min(raw_end);
                    if start > total_lines_i {
                        has_valid_range = true;
                        blocks.push(format!(
                            "--- L{}-L{} (out of bounds; file has {total_lines} lines) ---",
                            format_f64_trunc_for_display(raw_start_f),
                            format_f64_trunc_for_display(raw_end_f)
                        ));
                        continue;
                    }
                    has_valid_range = true;
                    let start_u = usize::try_from(start).unwrap_or(1);
                    let end_u = usize::try_from(end).unwrap_or(1);

                    // Deduplicate lines already emitted by earlier overlapping ranges in this slice
                    // request using an ordered interval index (no rescan of all earlier ranges).
                    let mut uncovered: Vec<(usize, usize)> = Vec::new();
                    let mut cursor = start_u;
                    if let Some((_, &pe)) = emitted_intervals.range(..=start_u).next_back()
                        && pe >= cursor
                    {
                        cursor = pe.saturating_add(1);
                    }
                    if cursor <= end_u {
                        for (&is, &ie) in emitted_intervals.range(cursor..) {
                            if is > end_u {
                                break;
                            }
                            if is > cursor {
                                uncovered.push((cursor, is - 1));
                            }
                            if ie >= end_u {
                                cursor = end_u.saturating_add(1);
                                break;
                            }
                            cursor = cursor.max(ie.saturating_add(1));
                        }
                    }
                    if cursor <= end_u {
                        uncovered.push((cursor, end_u));
                    }

                    if uncovered.is_empty() {
                        blocks.push(format!("--- L{start_u}-L{end_u} (already shown above) ---"));
                        continue;
                    }

                    for &(us, ue) in &uncovered {
                        let width = ue.to_string().len();
                        let mut snippet = Vec::with_capacity(ue - us + 2);
                        snippet.push(format!("--- L{us}-L{ue} (of {total_lines}) ---"));
                        for ln in us..=ue {
                            let line_text = loaded.lines.get(ln - 1).map_or("", String::as_str);
                            snippet.push(format!("{ln:>width$}: {line_text}"));
                        }
                        blocks.push(snippet.join("\n"));
                    }

                    let mut new_start = start_u;
                    let mut new_end = end_u;
                    if let Some((&ps, &pe)) = emitted_intervals.range(..=new_start).next_back()
                        && pe.saturating_add(1) >= new_start
                    {
                        new_start = ps;
                        new_end = new_end.max(pe);
                        emitted_intervals.remove(&ps);
                    }
                    while let Some((&ns, &ne)) = emitted_intervals.range(new_start..).next() {
                        if ns > new_end.saturating_add(1) {
                            break;
                        }
                        new_end = new_end.max(ne);
                        emitted_intervals.remove(&ns);
                    }
                    emitted_intervals.insert(new_start, new_end);
                }

                let full_text = format!(
                    "## Slice: {rel_path} ({total_lines} lines){}\n{}",
                    format_encoding_tag(loaded.encoding),
                    blocks.join("\n")
                );
                if has_valid_range {
                    section_entries.push(RenderedSection::Static { full_text });
                } else {
                    section_entries.push(RenderedSection::Error { full_text });
                }
            }
            Some(Err((msg, is_enoent))) => {
                let hint = if *is_enoent && remaining_suggest_hints > 0 {
                    remaining_suggest_hints -= 1;
                    format_did_you_mean_suffix_sync(&abs_path, &base_cwd, false)
                } else {
                    String::new()
                };
                section_entries.push(RenderedSection::Error {
                    full_text: format!("## Slice: {rel_path}\nERROR: {msg}{hint}"),
                });
            }
            _ => {
                section_entries.push(RenderedSection::Error {
                    full_text: format!(
                        "## Slice: {rel_path}\nERROR: Failed to load file: {}",
                        abs_path.display()
                    ),
                });
            }
        }
    }

    // Process symbol body requests
    for req in &symbol_requests {
        let abs_path = resolve_path(&req.path, Some(&base_cwd));
        let rel_path = rel_display_path(&base_cwd, &abs_path);

        match preloaded.get(&abs_path) {
            Some(Ok(PreloadedFile::Loaded {
                file: loaded,
                symbols,
            })) => {
                let total_lines = loaded.total_lines;
                let abs_str = abs_path.to_string_lossy();
                let owned_syms;
                let all_symbols: &[SymbolEntry] = if let Some(s) = symbols.as_deref() {
                    s
                } else {
                    owned_syms = extract_symbols_from_lines(&abs_str, &loaded.lines);
                    &owned_syms
                };

                let qualified = build_qualified_symbols(all_symbols);

                let mut blocks: Vec<String> = Vec::new();
                let mut has_symbol_hit = false;
                let mut emitted_spans: HashSet<(usize, usize)> = HashSet::new();
                for raw_query in &req.names {
                    let q_raw = js_trim(raw_query);
                    let q_normalized = normalize_symbol_query(q_raw);
                    let q_norm = normalize_qualified_sep(&q_normalized);
                    let q_lower = q_normalized.to_lowercase();
                    let q_norm_lower = q_norm.to_lowercase();

                    let mut hits: Vec<&QualifiedSym<'_>> = qualified
                        .iter()
                        .filter(|it| {
                            it.exact_names
                                .iter()
                                .any(|n| n == q_raw || n == &q_normalized || n == &q_norm)
                        })
                        .collect();
                    if hits.is_empty() {
                        hits = qualified
                            .iter()
                            .filter(|it| {
                                it.exact_names_lower
                                    .iter()
                                    .any(|n| n == &q_lower || n == &q_norm_lower)
                            })
                            .collect();
                    }
                    if hits.is_empty() {
                        hits = qualified
                            .iter()
                            .filter(|it| {
                                it.sym.detail.as_deref().is_some_and(|d| {
                                    contains_word_bounded(&d.to_lowercase(), &q_lower)
                                })
                            })
                            .collect();
                    }

                    if hits.is_empty() {
                        let sample = qualified
                            .iter()
                            .take(12)
                            .map(|x| format!("{}(L{})", x.qualified_name, x.sym.start_line))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let avail = if sample.is_empty() { "(none)" } else { &sample };
                        blocks.push(format!(
                            "--- Symbol '{q_raw}' NOT FOUND ---\nAvailable symbols: {avail}"
                        ));
                        continue;
                    }

                    // Prioritize multi-line definitions over single-line overload declarations.
                    hits.sort_by_key(|it| u8::from(it.sym.end_line <= it.sym.start_line));

                    has_symbol_hit = true;
                    let shown_count = hits.len().min(3);
                    for hit in hits.iter().take(shown_count) {
                        let start = hit.sym.start_line.max(1);
                        let end = total_lines.min(hit.sym.end_line);
                        let detail_tag = match hit.sym.detail.as_deref() {
                            Some(d) if !d.is_empty() => format!(" {d}"),
                            _ => String::new(),
                        };
                        if !emitted_spans.insert((start, end)) {
                            blocks.push(format!(
                                "--- [{}] {}{detail_tag} L{start}-L{end} (already shown above) ---",
                                hit.sym.kind, hit.qualified_name
                            ));
                            continue;
                        }
                        let width = end.to_string().len();
                        let mut snippet = Vec::with_capacity(end.saturating_sub(start) + 2);
                        snippet.push(format!(
                            "--- [{}] {}{detail_tag} L{start}-L{end} (of {total_lines}) ---",
                            hit.sym.kind, hit.qualified_name
                        ));
                        if start <= end {
                            for ln in start..=end {
                                let line_text = loaded.lines.get(ln - 1).map_or("", String::as_str);
                                snippet.push(format!("{ln:>width$}: {line_text}"));
                            }
                        }
                        blocks.push(snippet.join("\n"));
                    }
                    if hits.len() > shown_count {
                        blocks.push(format!(
                            "... (+{} more matches for '{q_raw}')",
                            hits.len() - shown_count
                        ));
                    }
                }

                let full_text = format!(
                    "## Symbols: {rel_path} ({total_lines} lines){}\n{}",
                    format_encoding_tag(loaded.encoding),
                    blocks.join("\n")
                );
                if has_symbol_hit {
                    section_entries.push(RenderedSection::Static { full_text });
                } else {
                    section_entries.push(RenderedSection::Error { full_text });
                }
            }
            Some(Err((msg, is_enoent))) => {
                let hint = if *is_enoent && remaining_suggest_hints > 0 {
                    remaining_suggest_hints -= 1;
                    format_did_you_mean_suffix_sync(&abs_path, &base_cwd, false)
                } else {
                    String::new()
                };
                section_entries.push(RenderedSection::Error {
                    full_text: format!("## Symbols: {rel_path}\nERROR: {msg}{hint}"),
                });
            }
            _ => {
                section_entries.push(RenderedSection::Error {
                    full_text: format!(
                        "## Symbols: {rel_path}\nERROR: Failed to load file: {}",
                        abs_path.display()
                    ),
                });
            }
        }
    }

    let all_sections_failed = section_entries.iter().all(RenderedSection::is_error);
    let separator = "\n\n";
    let sep_count = section_entries.len().saturating_sub(1);
    let sep_chars = separator.len() * sep_count;
    let sep_bytes = separator.len() * sep_count;

    let char_sizes: Vec<usize> = section_entries
        .iter()
        .map(|s| utf16_len(s.full_text()))
        .collect();
    let byte_sizes: Vec<usize> = section_entries
        .iter()
        .map(|s| s.full_text().len())
        .collect();
    let raw_chars: usize = char_sizes.iter().sum::<usize>() + sep_chars;
    let raw_bytes: usize = byte_sizes.iter().sum::<usize>() + sep_bytes;
    let is_over_budget = raw_chars > max_chars || raw_bytes > max_bytes;

    if !is_over_budget {
        let joined = section_entries
            .into_iter()
            .map(RenderedSection::into_full_text)
            .collect::<Vec<_>>()
            .join(separator);
        return ReadSlicesResult {
            text: joined,
            is_error: false,
            all_sections_failed,
        };
    }

    let has_slices_or_symbols = !slices.is_empty() || !symbol_requests.is_empty();
    let is_multi_file_outline = outlines.len() > 1;
    let max_possible_footer = if has_slices_or_symbols {
        if is_multi_file_outline {
            Some(format!(
                "{}{SLICE_TRUNCATION_TIP}",
                format_outline_truncation_footer(
                    outlines.len(),
                    outlines.len(),
                    outline_mode,
                    true
                )
            ))
        } else {
            Some(SLICE_TRUNCATION_TIP.to_string())
        }
    } else if is_multi_file_outline {
        Some(format_outline_truncation_footer(
            outlines.len(),
            outlines.len(),
            outline_mode,
            false,
        ))
    } else {
        None
    };

    let (can_reserve_footer, reserved_chars, reserved_bytes) = match &max_possible_footer {
        Some(f) if max_chars > utf16_len(f) + 200 && max_bytes > f.len() + 200 => {
            (true, utf16_len(f), f.len())
        }
        _ => (false, 0, 0),
    };
    let body_max_chars = max_chars.saturating_sub(reserved_chars);
    let body_max_bytes = max_bytes.saturating_sub(reserved_bytes);

    let avail_chars = body_max_chars.saturating_sub(sep_chars);
    let avail_bytes = body_max_bytes.saturating_sub(sep_bytes);
    let char_budgets = compute_water_fill_budgets(&char_sizes, avail_chars);
    let byte_budgets = compute_water_fill_budgets(&byte_sizes, avail_bytes);

    let mut truncated_outline_count = 0usize;
    let sections: Vec<String> = section_entries
        .into_iter()
        .enumerate()
        .map(|(idx, entry)| {
            let is_outline_section = idx < outlines.len();
            let c_size = char_sizes.get(idx).copied().unwrap_or(0);
            let b_size = byte_sizes.get(idx).copied().unwrap_or(0);
            let c_budget = char_budgets.get(idx).copied().unwrap_or(0);
            let b_budget = byte_budgets.get(idx).copied().unwrap_or(0);
            let exceeds_budget = c_size > c_budget || b_size > b_budget;
            match entry {
                RenderedSection::Outline {
                    header,
                    symbols,
                    full_text: _,
                } if exceeds_budget => {
                    let (text, truncated) =
                        pack_outline_to_budget(&header, &symbols, c_budget, b_budget);
                    if is_outline_section
                        && (truncated || utf16_len(&text) > c_budget || text.len() > b_budget)
                    {
                        truncated_outline_count += 1;
                    }
                    text
                }
                RenderedSection::Skeleton {
                    header,
                    blocks,
                    full_text: _,
                } if exceeds_budget => {
                    let packed = pack_skeleton_to_budget(&header, &blocks, c_budget, b_budget);
                    if is_outline_section
                        && (packed.truncated
                            || utf16_len(&packed.text) > c_budget
                            || packed.text.len() > b_budget)
                    {
                        truncated_outline_count += 1;
                    }
                    packed.text
                }
                other => {
                    if is_outline_section && exceeds_budget {
                        truncated_outline_count += 1;
                    }
                    other.into_full_text()
                }
            }
        })
        .collect();

    let body = fit_sections_to_byte_budget(
        &sections,
        body_max_chars,
        Some(body_max_bytes),
        separator,
        TruncateMode::Head,
    );

    let mut actual_footer = String::new();
    if can_reserve_footer {
        if has_slices_or_symbols {
            actual_footer = if is_multi_file_outline && truncated_outline_count > 0 {
                format!(
                    "{}{SLICE_TRUNCATION_TIP}",
                    format_outline_truncation_footer(
                        truncated_outline_count,
                        outlines.len(),
                        outline_mode,
                        true
                    )
                )
            } else {
                SLICE_TRUNCATION_TIP.to_string()
            };
        } else if is_multi_file_outline && truncated_outline_count > 0 {
            actual_footer = format_outline_truncation_footer(
                truncated_outline_count,
                outlines.len(),
                outline_mode,
                false,
            );
        }
    }

    if !actual_footer.is_empty()
        && utf16_len(&body) + utf16_len(&actual_footer) <= max_chars
        && body.len() + actual_footer.len() <= max_bytes
    {
        return ReadSlicesResult {
            text: format!("{body}{actual_footer}"),
            is_error: false,
            all_sections_failed,
        };
    }

    ReadSlicesResult {
        text: body,
        is_error: false,
        all_sections_failed,
    }
}

/// Detailed `read_slices` entrypoint exposing `all_sections_failed` for CLI callers.
#[must_use]
pub fn run_read_slices_detailed(args: &Map<String, Value>, default_cwd: &Path) -> ReadSlicesResult {
    run_read_slices_sync(args, default_cwd, OutlineMode::Outline)
}

/// MCP `read_slices` tool entrypoint.
#[must_use]
pub fn run_read_slices(args: &Map<String, Value>, default_cwd: &Path) -> McpToolResult {
    run_read_slices_sync(args, default_cwd, OutlineMode::Outline).into()
}

/// Detailed `quick_outline` entrypoint exposing `all_sections_failed` for CLI callers.
#[must_use]
pub fn run_quick_outline_detailed(
    args: &Map<String, Value>,
    default_cwd: &Path,
) -> ReadSlicesResult {
    let raw_paths = args
        .get("paths")
        .or_else(|| args.get("outlines"))
        .or_else(|| args.get("files"));

    let Some(raw_paths_val) = raw_paths else {
        return ReadSlicesResult {
            text: with_validation_example(
                "Error: provide at least one file path in 'paths'.",
                EXAMPLE_QUICK_OUTLINE,
            ),
            is_error: true,
            all_sections_failed: false,
        };
    };

    let mut corrupted_items: Vec<OwnedCorruptedItem> = Vec::new();
    let mut first_invalid_error: Option<String> = None;
    let mut paths: Vec<Value> = Vec::new();

    match parse_maybe_string_or_json_array(Some(raw_paths_val)) {
        ParsedArrayResult::CorruptedLiteral { value, .. } => {
            corrupted_items.push(OwnedCorruptedItem {
                label: "paths".to_string(),
                value: Some(corrupted_literal_value(value)),
                expected: "an array of file path strings",
            });
        }
        ParsedArrayResult::Missing { detail }
        | ParsedArrayResult::InvalidJson { detail }
        | ParsedArrayResult::WrongType { detail } => {
            if is_null_or_bool(raw_paths_val) {
                corrupted_items.push(OwnedCorruptedItem {
                    label: "paths".to_string(),
                    value: Some(raw_paths_val.clone()),
                    expected: "an array of file path strings",
                });
            } else {
                first_invalid_error = Some(with_validation_example(
                    &format!(
                        "Error: 'paths' must be an array of non-empty file path strings ({detail})."
                    ),
                    EXAMPLE_QUICK_OUTLINE,
                ));
            }
        }
        ParsedArrayResult::Ok(items) => {
            for (i, item) in items.iter().enumerate() {
                if is_null_or_bool(item) {
                    corrupted_items.push(OwnedCorruptedItem {
                        label: format!("paths[{i}]"),
                        value: Some(item.clone()),
                        expected: "a non-empty file path string",
                    });
                } else if let Some(s) = item.as_str()
                    && !js_trim(s).is_empty()
                {
                    paths.push(Value::String(s.to_string()));
                } else if first_invalid_error.is_none() {
                    first_invalid_error = Some(with_validation_example(
                        &format!("Error: paths[{i}] must be a non-empty file path string."),
                        EXAMPLE_QUICK_OUTLINE,
                    ));
                }
            }
        }
    }

    if !corrupted_items.is_empty() {
        return ReadSlicesResult {
            text: format_owned_corrupted(
                "Validation failed",
                "quick_outline",
                &corrupted_items,
                "immediately fall back to parallel built-in read_file(StartLine, EndLine) calls.",
            ),
            is_error: true,
            all_sections_failed: false,
        };
    }
    if let Some(err) = first_invalid_error {
        return ReadSlicesResult {
            text: err,
            is_error: true,
            all_sections_failed: false,
        };
    }

    if paths.is_empty() {
        return ReadSlicesResult {
            text: with_validation_example(
                "Error: provide at least one file path in 'paths'.",
                EXAMPLE_QUICK_OUTLINE,
            ),
            is_error: true,
            all_sections_failed: false,
        };
    }
    if paths.len() > MAX_OUTLINES {
        return ReadSlicesResult {
            text: format!("Error: limit exceeded (max {MAX_OUTLINES} paths per call)."),
            is_error: true,
            all_sections_failed: false,
        };
    }

    let mut mode = OutlineMode::Outline;
    if let Some(raw_mode) = args.get("mode")
        && !raw_mode.is_null()
        && raw_mode.as_str() != Some("")
    {
        match raw_mode.as_str() {
            Some("outline") => mode = OutlineMode::Outline,
            Some("skeleton") => mode = OutlineMode::Skeleton,
            _ => {
                return ReadSlicesResult {
                    text: with_validation_example(
                        &format!(
                            "Error: 'mode' must be \"outline\" or \"skeleton\" (got {}).",
                            json_stringify(raw_mode)
                        ),
                        EXAMPLE_QUICK_OUTLINE,
                    ),
                    is_error: true,
                    all_sections_failed: false,
                };
            }
        }
    }

    let mut forwarded = Map::new();
    if let Some(cwd) = args.get("cwd") {
        forwarded.insert("cwd".to_string(), cwd.clone());
    }
    forwarded.insert("outlines".to_string(), Value::Array(paths));
    if let Some(mc) = args.get("maxChars") {
        forwarded.insert("maxChars".to_string(), mc.clone());
    }
    run_read_slices_sync(&forwarded, default_cwd, mode)
}

/// MCP `quick_outline` tool entrypoint.
#[must_use]
pub fn run_quick_outline(args: &Map<String, Value>, default_cwd: &Path) -> McpToolResult {
    run_quick_outline_detailed(args, default_cwd).into()
}

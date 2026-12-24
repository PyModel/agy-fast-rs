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
    EXAMPLE_QUICK_OUTLINE, EXAMPLE_READ_SLICES, EXAMPLE_READ_SLICES_LINE_RANGE,
    EXAMPLE_READ_SLICES_SYMBOLS, OwnedCorruptedItem, ParsedArrayResult, corrupted_literal_value,
    format_owned_corrupted, is_null_or_bool, is_plain_object, js_string_of_value, js_to_f64,
    parse_maybe_json_array, parse_maybe_string_or_json_array, with_validation_example,
};
use crate::utils::fs_utils::{
    DecodeTextBufferOptions, FileFingerprint, TextFileEncoding, decode_text_buffer,
    fingerprint_from_meta, relative_path, resolve_path, to_posix_path,
};
use crate::utils::output_filter::{
    DEFAULT_INLINE_MAX_BYTES, TruncateMode, compute_water_fill_budgets,
    fit_sections_to_byte_budget_with_parts,
};
use crate::utils::symbol_shorthand::{
    split_symbol_shorthand_candidates, split_symbol_shorthand_spec,
};
use crate::utils::utf16::{js_trim, utf16_len};
use crate::utils::workspace_cache::{
    content_sha256, format_did_you_mean_suffix_sync, get_cached_outline,
    get_cached_outline_with_hash, get_cached_skeleton, set_cached_outline_with_hash,
    set_cached_skeleton,
};

const MAX_OUTLINES: usize = 40;
const MAX_SLICE_FILES: usize = 30;
const DEFAULT_MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const SLICE_TRUNCATION_TIP: &str = "\n[tip: MCP responses are hard-capped <=9.6KB inline; for >150 lines across files, use parallel read_file(StartLine, EndLine) (46KB/call, 0 remote check)]";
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

enum RenderedSection {
    Symbols {
        full_text: String,
        alternatives: Vec<(std::ops::Range<usize>, String)>,
    },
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
            | Self::Symbols { full_text, .. }
            | Self::Skeleton { full_text, .. }
            | Self::Static { full_text }
            | Self::Error { full_text } => full_text,
        }
    }

    fn into_full_text(self) -> String {
        match self {
            Self::Outline { full_text, .. }
            | Self::Symbols { full_text, .. }
            | Self::Skeleton { full_text, .. }
            | Self::Static { full_text }
            | Self::Error { full_text } => full_text,
        }
    }

    const fn is_error(&self) -> bool {
        matches!(self, Self::Error { .. })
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
    let raw_pack = args.get("pack");
    let base_cwd = match args.get("cwd").and_then(Value::as_str) {
        Some(c) if !c.is_empty() => resolve_path(c, Some(default_cwd)),
        _ => resolve_path(&default_cwd.to_string_lossy(), None),
    };

    let has_non_null_selector = raw_outlines.is_some_and(|v| !v.is_null())
        || raw_slices.is_some_and(|v| !v.is_null())
        || raw_line_ranges.is_some_and(|v| !v.is_null())
        || raw_symbols.is_some_and(|v| !v.is_null())
        || raw_pack.is_some_and(|v| !v.is_null());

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

    let pack_opt = match parse_pack_option(args) {
        Ok(opt) => opt,
        Err(msg) => {
            return ReadSlicesResult {
                text: msg,
                is_error: true,
                all_sections_failed: true,
            };
        }
    };
    let delta_opts = match parse_delta_options(args) {
        Ok(opts) => opts,
        Err(msg) => {
            return ReadSlicesResult {
                text: msg,
                is_error: true,
                all_sections_failed: true,
            };
        }
    };

    if let Some(pack_req) = pack_opt {
        if !outlines.is_empty() || !slices.is_empty() || !symbol_requests.is_empty() {
            return ReadSlicesResult {
                text: "Error: 'pack' cannot be combined with 'outlines', 'slices', 'lineRanges', or 'symbols' in the same call.".to_owned(),
                is_error: true,
                all_sections_failed: true,
            };
        }
        let pack_max_chars = pack_req
            .max_chars
            .unwrap_or_else(|| parse_max_chars(args, 500));
        return crate::tools::context_pack::run_context_pack(
            &base_cwd,
            &pack_req,
            pack_max_chars,
            delta_opts.delta,
            delta_opts.session_id.as_deref(),
        );
    }

    if outlines.is_empty() && slices.is_empty() && symbol_requests.is_empty() {
        return ReadSlicesResult {
            text: with_validation_example(
                "Error: provide at least one entry in 'outlines', 'slices', 'lineRanges', 'symbols', or 'pack'.",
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

    let max_chars = parse_max_chars(args, 1_000);
    let fallback = match args.get("skeletonFallback") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        _ => {
            return ReadSlicesResult {
                text: "Error: skeletonFallback must be a boolean".to_owned(),
                is_error: true,
                all_sections_failed: true,
            };
        }
    };

    render_slices(
        &base_cwd,
        &outlines,
        &slices,
        &symbol_requests,
        &RenderOptions {
            outline_mode,
            max_chars,
            fallback,
            delta: delta_opts.delta,
            session_id: delta_opts.session_id.as_deref(),
        },
    )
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

mod budget;
use budget::{
    EmittedSpanCandidate, fit_symbols, format_outline_truncation_footer, pack_outline_to_budget,
    record_emitted_within_fitted_sections,
};
mod preload;
use preload::{
    FileLoadPlan, PreloadedFile, ensure_plan, format_encoding_tag, preload_unique_files,
    rel_display_path,
};
mod symbols;
use symbols::{
    contains_word_bounded, extract_container_names, is_container_symbol_kind,
    normalize_qualified_sep, normalize_symbol_query,
};
mod render;
use render::{RenderOptions, render_slices};

mod requests;
use requests::{
    RawSliceRequest, SymbolSliceRequest, f64_to_i64_sat, format_f64_trunc_for_display,
    json_stringify, parse_delta_options, parse_max_chars, parse_pack_option, parse_slice_shorthand,
    parse_symbol_shorthand,
};

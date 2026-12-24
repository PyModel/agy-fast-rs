use crate::tools::context_pack::PackRequest;
use crate::utils::output_filter::DEFAULT_INLINE_MAX_BYTES;
use crate::utils::utf16::is_js_whitespace;

use super::{
    EXAMPLE_READ_SLICES, EXAMPLE_READ_SLICES_LINE_RANGE, EXAMPLE_READ_SLICES_SYMBOLS, Map,
    OwnedCorruptedItem, ParsedArrayResult, Path, RE_SLICE_SHORTHAND, Value,
    corrupted_literal_value, is_null_or_bool, js_to_f64, js_trim, parse_maybe_json_array,
    resolve_path, split_symbol_shorthand_candidates, split_symbol_shorthand_spec,
    with_validation_example,
};
use super::{OutlineMode, ReadSlicesResult, SpillToolName, run_read_slices_sync};
use crate::utils::read_session::{ActiveReadSession, SharedReadSession};

pub(super) fn format_f64_trunc_for_display(v: f64) -> String {
    if v.is_finite() {
        #[expect(clippy::cast_possible_truncation, reason = "validated finite")]
        let i = v.trunc() as i64;
        i.to_string()
    } else {
        v.to_string()
    }
}

pub(super) fn f64_to_i64_sat(v: f64) -> i64 {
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

pub(super) fn parse_max_chars(args: &Map<String, Value>, min_chars: usize) -> usize {
    let raw_max_chars = args
        .get("maxChars")
        .filter(|v| !v.is_null())
        .map_or(f64::INFINITY, js_to_f64);
    if raw_max_chars.is_finite() {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the cast saturates and the result is clamped"
        )]
        {
            (raw_max_chars as usize).clamp(min_chars, DEFAULT_INLINE_MAX_BYTES)
        }
    } else {
        DEFAULT_INLINE_MAX_BYTES
    }
}

pub(super) fn parse_pack_option(args: &Map<String, Value>) -> Result<Option<PackRequest>, String> {
    let Some(raw) = args.get("pack") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let Some(obj) = raw.as_object() else {
        return Err("Error: 'pack' must be a { query, path?, maxChars? } object.".to_owned());
    };
    let query = match obj.get("query").and_then(Value::as_str) {
        Some(raw_q) if !js_trim(raw_q).is_empty() => js_trim(raw_q).to_owned(),
        _ => return Err("Error: 'pack.query' must be a non-empty string.".to_owned()),
    };
    let path = match obj.get("path") {
        None | Some(Value::Null) => None,
        Some(Value::String(path)) if !js_trim(path).is_empty() => {
            if path.ends_with(is_js_whitespace) {
                return Err("Error: 'pack.path' does not support trailing whitespace.".to_owned());
            }
            // Keep a literal leading space through resolve_path's input trimming.
            Some(if path.starts_with(is_js_whitespace) {
                format!("./{path}")
            } else {
                path.clone()
            })
        }
        _ => return Err("Error: 'pack.path' must be a non-empty string.".to_owned()),
    };
    let max_chars = match obj.get("maxChars") {
        None | Some(Value::Null) => None,
        Some(Value::Number(num)) => {
            let valid_int = num.as_u64().filter(|&v| v > 0).or_else(|| {
                num.as_f64()
                    .filter(|v| {
                        v.is_finite() && *v >= 1.0 && v.fract() == 0.0 && *v <= f64::from(u32::MAX)
                    })
                    .map(|v| {
                        #[expect(
                            clippy::cast_possible_truncation,
                            clippy::cast_sign_loss,
                            reason = "validated positive integral f64 within u32 range"
                        )]
                        {
                            v as u64
                        }
                    })
            });
            let Some(raw_int) = valid_int else {
                return Err("Error: 'pack.maxChars' must be a positive integer.".to_owned());
            };
            let clamped = usize::try_from(raw_int)
                .unwrap_or(DEFAULT_INLINE_MAX_BYTES)
                .clamp(500, DEFAULT_INLINE_MAX_BYTES);
            Some(clamped)
        }
        _ => return Err("Error: 'pack.maxChars' must be a positive integer.".to_owned()),
    };
    Ok(Some(PackRequest {
        query,
        path,
        max_chars,
    }))
}

pub(super) fn json_stringify(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
}

pub(crate) fn prepare_read_slices(
    args: &Map<String, Value>,
    cwd: &Path,
    shared: Option<SharedReadSession>,
) -> (ReadSlicesResult, ActiveReadSession) {
    let mut session = match open_read_session(args, shared) {
        Ok(session) => session,
        Err(text) => {
            return (
                ReadSlicesResult {
                    text,
                    is_error: true,
                    all_sections_failed: true,
                },
                ActiveReadSession::Noop,
            );
        }
    };
    let result = run_read_slices_sync(
        args,
        cwd,
        OutlineMode::Outline,
        SpillToolName::ReadSlices,
        &mut session,
    );
    (result, session)
}

fn open_read_session(
    args: &Map<String, Value>,
    shared: Option<SharedReadSession>,
) -> Result<ActiveReadSession, String> {
    let delta = match args.get("delta") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        _ => return Err("Error: delta must be a boolean".to_owned()),
    };
    let session_id = match args.get("session") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => Some(crate::utils::read_session::validate_session_id(raw)?),
        _ => return Err("Error: session must be a non-empty string".to_owned()),
    };
    if shared.is_some() && session_id.is_some() {
        return Err("Error: named sessions are only available on the CLI".into());
    }
    Ok(ActiveReadSession::open(
        session_id.as_deref(),
        delta,
        shared,
    ))
}

pub(super) enum RawSliceRequest {
    Parsed {
        path: String,
        ranges: Vec<(f64, f64)>,
    },
    RawObject(Map<String, Value>),
}

pub(super) struct SymbolSliceRequest {
    pub(super) path: String,
    pub(super) names: Vec<String>,
}

pub(super) fn validate_slice_object_ranges(
    obj: &mut Map<String, Value>,
    index: usize,
    corrupted_items: &mut Vec<OwnedCorruptedItem>,
    slice_format_error: &mut Option<String>,
) {
    let Some(ranges_val) = obj.get("ranges").cloned() else {
        return;
    };
    match parse_maybe_json_array(Some(&ranges_val)) {
        ParsedArrayResult::CorruptedLiteral { value, .. } => {
            corrupted_items.push(OwnedCorruptedItem {
                label: format!("slices[{index}].ranges"),
                value: Some(corrupted_literal_value(value)),
                expected: "an array of [startLine, endLine] pairs",
            });
        }
        ParsedArrayResult::Ok(arr) => {
            for (j, r) in arr.iter().enumerate() {
                if is_null_or_bool(r) {
                    corrupted_items.push(OwnedCorruptedItem {
                        label: format!("slices[{index}].ranges[{j}]"),
                        value: Some(r.clone()),
                        expected: "a [startLine, endLine] pair",
                    });
                }
            }
            if ranges_val.is_string() {
                obj.insert("ranges".to_string(), Value::Array(arr));
            }
        }
        _ if is_null_or_bool(&ranges_val) => {
            corrupted_items.push(OwnedCorruptedItem {
                label: format!("slices[{index}].ranges"),
                value: Some(ranges_val),
                expected: "an array of [startLine, endLine] pairs",
            });
        }
        _ if slice_format_error.is_none() => {
            *slice_format_error = Some(with_validation_example(
                &format!(
                    "Error: slices[{index}].ranges must be an array of [startLine, endLine] pairs."
                ),
                EXAMPLE_READ_SLICES,
            ));
        }
        _ => {}
    }
}

pub(super) fn parse_slice_shorthand(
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

pub(super) fn parse_symbol_shorthand(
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

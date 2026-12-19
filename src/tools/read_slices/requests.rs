use super::{
    CorruptedItem, EXAMPLE_READ_SLICES_LINE_RANGE, EXAMPLE_READ_SLICES_SYMBOLS, Map, Path,
    RE_SLICE_SHORTHAND, Value, format_corrupted_array_error, js_trim, resolve_path,
    split_symbol_shorthand_candidates, split_symbol_shorthand_spec, with_validation_example,
};

pub(super) struct OwnedCorruptedItem {
    pub(super) label: String,
    pub(super) value: Option<Value>,
    pub(super) expected: &'static str,
}

pub(super) fn format_owned_corrupted(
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

pub(super) fn corrupted_literal_value(value: Option<bool>) -> Value {
    match value {
        Some(b) => Value::Bool(b),
        None => Value::Null,
    }
}

pub(super) fn is_null_or_bool(v: &Value) -> bool {
    matches!(v, Value::Null | Value::Bool(_))
}

pub(super) fn json_stringify(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
}

pub(super) fn js_to_f64(v: &Value) -> f64 {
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

pub(super) fn js_string_of_value(v: &Value) -> String {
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

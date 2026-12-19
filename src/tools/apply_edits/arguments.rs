use super::{CorruptedItem, McpToolResult, Value, format_corrupted_array_error, js_trim};

pub(super) struct OwnedCorruptedItem {
    pub(super) label: String,
    pub(super) value: Option<Value>,
    pub(super) expected: &'static str,
}

pub(super) fn corrupted_edits_error(items: &[OwnedCorruptedItem]) -> McpToolResult {
    let borrowed: Vec<CorruptedItem<'_>> = items
        .iter()
        .map(|it| CorruptedItem {
            label: it.label.clone(),
            value: it.value.as_ref(),
            expected: Some(it.expected),
        })
        .collect();
    McpToolResult {
        text: format_corrupted_array_error(
            "Validation failed (0 files modified)",
            "apply_edits",
            &borrowed,
            "fall back to built-in edit_file / write_file for this batch only. Use apply_edits again for the next batch.",
        ),
        is_error: true,
    }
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

pub(super) fn parse_optional_f64(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    match val {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => {
            let trimmed = js_trim(s);
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<f64>().ok().filter(|f| f.is_finite())
            }
        }
        _ => None,
    }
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

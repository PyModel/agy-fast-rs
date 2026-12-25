//! Port of `src/utils/arg-validation.ts`.

use crate::utils::utf16::{js_trim, utf16_len};
use serde_json::Value;

#[must_use]
pub fn is_plain_object(value: &Value) -> bool {
    value.is_object()
}

#[must_use]
pub fn describe_value_type(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(Value::Array(arr)) => format!("array (len={})", arr.len()),
        Some(Value::Bool(b)) => format!("boolean ({b})"),
        Some(Value::Number(n)) => format!("number ({n})"),
        Some(Value::String(s)) => format!("string (len={})", utf16_len(s)),
        Some(Value::Object(_)) => "object".to_string(),
    }
}

#[derive(Debug, Clone)]
pub enum ParsedArrayResult {
    Ok(Vec<Value>),
    CorruptedLiteral {
        detail: String,
        value: Option<bool>, // None = null, Some(b) = bool
    },
    Missing {
        detail: String,
    },
    InvalidJson {
        detail: String,
    },
    WrongType {
        detail: String,
    },
}

#[must_use]
pub fn parse_maybe_json_array(value: Option<&Value>) -> ParsedArrayResult {
    let Some(val) = value else {
        return ParsedArrayResult::Missing {
            detail: "undefined".to_string(),
        };
    };
    if let Some(arr) = val.as_array() {
        return ParsedArrayResult::Ok(arr.clone());
    }
    if let Some(s) = val.as_str() {
        let trimmed = js_trim(s);
        if trimmed.is_empty() {
            return ParsedArrayResult::WrongType {
                detail: "empty string".to_string(),
            };
        }
        return match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::Array(arr)) => ParsedArrayResult::Ok(arr),
            Ok(Value::Null) => ParsedArrayResult::CorruptedLiteral {
                detail: "null".to_string(),
                value: None,
            },
            Ok(Value::Bool(b)) => ParsedArrayResult::CorruptedLiteral {
                detail: format!("boolean ({b})"),
                value: Some(b),
            },
            Ok(other) => ParsedArrayResult::InvalidJson {
                detail: format!(
                    "decoded to {} instead of a JSON array",
                    describe_value_type(Some(&other))
                ),
            },
            Err(err) => ParsedArrayResult::InvalidJson {
                detail: err.to_string(),
            },
        };
    }
    ParsedArrayResult::WrongType {
        detail: describe_value_type(Some(val)),
    }
}

pub fn parse_maybe_string_or_json_array(value: Option<&Value>) -> ParsedArrayResult {
    let parsed = parse_maybe_json_array(value);
    match &parsed {
        ParsedArrayResult::Ok(_)
        | ParsedArrayResult::CorruptedLiteral { .. }
        | ParsedArrayResult::Missing { .. } => return parsed,
        ParsedArrayResult::InvalidJson { detail } if detail.starts_with("decoded to ") => {
            return parsed;
        }
        ParsedArrayResult::InvalidJson { .. } | ParsedArrayResult::WrongType { .. } => {}
    }
    if let Some(s) = value.and_then(Value::as_str) {
        let trimmed = js_trim(s);
        if trimmed.is_empty()
            || trimmed.starts_with('[')
            || trimmed.starts_with('{')
            || trimmed.starts_with("```")
            || trimmed.contains(['\r', '\n'])
        {
            return parsed;
        }
        return ParsedArrayResult::Ok(vec![Value::String(trimmed.to_string())]);
    }
    parsed
}

pub const EXAMPLE_BATCH_SEARCH: &str =
    r#"{"queries":[{"type":"text","pattern":"foo","path":"src"}]}"#;
pub const EXAMPLE_APPLY_EDITS: &str =
    r#"{"edits":[{"path":"src/app.ts","hunks":[{"target":"old","replacement":"new"}]}]}"#;
pub const EXAMPLE_APPLY_EDITS_CREATE: &str = r#"{"edits":[{"path":"src/app.ts","hunks":[{"target":"old","replacement":"new"}]},{"path":"src/new.ts","create":"whole file text"}]}"#;
pub const EXAMPLE_READ_SLICES: &str =
    r#"{"outlines":["src/app.ts"],"lineRanges":["src/app.ts:1-60"]}"#;
pub const EXAMPLE_READ_SLICES_LINE_RANGE: &str = r#"{"lineRanges":["src/app.ts:1-60"]}"#;
pub const EXAMPLE_READ_SLICES_SYMBOLS: &str = r#"{"symbols":["src/app.ts::main,MyClass.run"]}"#;
pub const EXAMPLE_QUICK_OUTLINE: &str = r#"{"paths":["src/app.ts"]}"#;
pub const EXAMPLE_RUN_CHECKS: &str = r#"{"commands":[{"name":"test","command":"npm test"}]}"#;

#[must_use]
pub fn with_validation_example(message: &str, example_json: &str) -> String {
    format!("{message}\nExample: {example_json}")
}

#[derive(Debug, Clone)]
pub struct CorruptedItem<'a> {
    pub label: String,
    pub value: Option<&'a Value>,
    pub expected: Option<&'a str>,
}

#[must_use]
pub fn format_corrupted_array_error(
    header: &str,
    tool_name: &str,
    items: &[CorruptedItem<'_>],
    fallback_advice: &str,
) -> String {
    crate::utils::telemetry::record_corrupted_args();
    let mut lines = Vec::with_capacity(items.len().min(8) + 4);
    lines.push(format!(
        "{header}: nested argument serialization corruption detected in call_mcp_tool."
    ));
    for item in items.iter().take(8) {
        let expected = item.expected.unwrap_or("an object");
        lines.push(format!(
            "- {}: received {} instead of {expected}",
            item.label,
            describe_value_type(item.value)
        ));
    }
    if items.len() > 8 {
        lines.push(format!(
            "- ... (+{} more corrupted entries)",
            items.len() - 8
        ));
    }
    lines.push(String::new());
    lines.push(format!(
        "Hint: untyped call_mcp_tool Arguments can occasionally collapse nested objects/arrays into booleans, null, or an empty array. Do NOT retry the same {tool_name} payload — {fallback_advice}"
    ));
    lines.join("\n")
}

pub(crate) struct OwnedCorruptedItem {
    pub(crate) label: String,
    pub(crate) value: Option<Value>,
    pub(crate) expected: &'static str,
}

pub(crate) fn format_owned_corrupted(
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

pub(crate) const fn corrupted_literal_value(value: Option<bool>) -> Value {
    match value {
        Some(b) => Value::Bool(b),
        None => Value::Null,
    }
}

pub(crate) const fn is_null_or_bool(v: &Value) -> bool {
    matches!(v, Value::Null | Value::Bool(_))
}

pub(crate) fn js_to_f64(v: &Value) -> f64 {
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

pub(crate) fn js_string_of_value(v: &Value) -> String {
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

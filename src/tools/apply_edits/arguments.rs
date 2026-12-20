use super::{McpToolResult, OwnedCorruptedItem, Value, format_owned_corrupted, js_trim};

pub(super) fn corrupted_edits_error(items: &[OwnedCorruptedItem]) -> McpToolResult {
    McpToolResult {
        text: format_owned_corrupted(
            "Validation failed (0 files modified)",
            "apply_edits",
            items,
            "fall back to built-in edit_file / write_file for this batch only. Use apply_edits again for the next batch.",
        ),
        is_error: true,
    }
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

use super::{
    McpToolResult, OwnedCorruptedItem, Value, VerifySpec, format_owned_corrupted, js_trim,
};
use crate::utils::arg_validation::describe_value_type;

pub(super) fn create_type_error(create: &Value) -> Option<String> {
    (!create.is_string()).then(|| {
        format!(
            "'create' must be a string that holds the whole file text; received {}",
            describe_value_type(Some(create))
        )
    })
}

pub(super) const EXAMPLE_APPLY_EDITS_CREATE: &str = r#"{"edits":[{"path":"src/app.ts","hunks":[{"target":"old","replacement":"new"}]},{"path":"src/new.ts","create":"whole file text"}]}"#;

pub(super) fn corrupted_edits_error(items: &[OwnedCorruptedItem]) -> McpToolResult {
    McpToolResult {
        text: format_owned_corrupted(
            "Validation failed (0 files modified)",
            "apply_edits",
            items,
            "use edit_file / write_file for this batch. For future call_mcp_tool edits, encode the entire edits list as a JSON array string.",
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

pub(super) fn parse_verify(raw: Option<&Value>) -> Result<Option<VerifySpec>, &'static str> {
    let (command, cwd, timeout_sec) = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) if js_trim(s).is_empty() => return Ok(None),
        Some(Value::String(s)) => (s.as_str(), None, None),
        Some(Value::Object(obj)) => {
            let command = obj
                .get("command")
                .and_then(Value::as_str)
                .filter(|cmd| !js_trim(cmd).is_empty())
                .ok_or("'verify.command' must be a non-empty string.")?;
            let cwd = match obj.get("cwd") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                _ => return Err("'verify.cwd' must be a string."),
            };
            (command, cwd, parse_optional_f64(obj.get("timeoutSec")))
        }
        _ => {
            return Err(
                "'verify' must be a command string or { command, cwd?, timeoutSec? } object. To skip verification, omit 'verify'.",
            );
        }
    };
    super::super::validate_shell_command(command)?;
    Ok(Some(VerifySpec {
        command: command.to_owned(),
        cwd,
        timeout_sec,
    }))
}

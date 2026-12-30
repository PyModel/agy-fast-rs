//! Antigravity MCP call identities shared by routing, attribution and transcript analysis.

use std::borrow::Cow;

use serde_json::{Map, Value};

use crate::runtime::AgyFastToolName;

pub(crate) const LAZY_CALL: &str =
    "Lazy MCP: `call_mcp_tool` (ServerName: agy-fast_fast, ToolName, Arguments).";

pub(crate) const SERVER_KEYS: [&str; 6] = [
    "ServerName",
    "serverName",
    "server_name",
    "server",
    "mcpServer",
    "mcp_server",
];
pub(crate) const TOOL_KEYS: [&str; 4] = ["ToolName", "toolName", "tool_name", "name"];

pub(crate) fn is_wrapper(name: &str) -> bool {
    matches!(name, "mcp_tool" | "call_mcp_tool")
}

fn qualified_tool(name: &str) -> Option<&str> {
    name.strip_prefix("mcp_agy-fast_fast_")
        .or_else(|| name.strip_prefix("mcp_agy-fast_"))
}

pub(crate) fn is_candidate(name: &str) -> bool {
    is_wrapper(name) || qualified_tool(name).is_some()
}

// Transcripts can encode a field as a JSON string inside a string.
fn identifier(value: &Value) -> Option<Cow<'_, str>> {
    let raw = value.as_str()?;
    if raw.trim_start().starts_with('"') {
        serde_json::from_str::<String>(raw).ok().map(Cow::Owned)
    } else {
        Some(Cow::Borrowed(raw))
    }
}

/// Require an exact registered tool and a known server or plugin-qualified name.
/// Every supplied identity field must agree. Never inspect tool inputs for evidence.
fn resolve_tool(name: &str, args: Option<&Map<String, Value>>) -> Option<&'static str> {
    let mut selected = if is_wrapper(name) {
        None
    } else {
        Some(AgyFastToolName::from_name(qualified_tool(name)?)?)
    };
    let Some(args) = args else {
        return selected.map(AgyFastToolName::as_str);
    };
    let mut identified = selected.is_some();
    for value in SERVER_KEYS.iter().filter_map(|key| args.get(*key)) {
        if !matches!(
            identifier(value)?.as_ref(),
            "fast" | "agy-fast_fast" | "agy-fast"
        ) {
            return None;
        }
        identified = true;
    }
    for value in TOOL_KEYS.iter().filter_map(|key| args.get(*key)) {
        let raw = identifier(value)?;
        let qualified = qualified_tool(&raw);
        identified |= qualified.is_some();
        let tool = AgyFastToolName::from_name(qualified.unwrap_or(&raw))?;
        if selected.is_some_and(|prior| prior != tool) {
            return None;
        }
        selected = Some(tool);
    }
    identified.then_some(selected?.as_str())
}

#[derive(Default)]
pub(crate) struct ParsedCall<'a> {
    pub(crate) outer: Option<Cow<'a, Map<String, Value>>>,
    pub(crate) mcp_tool: Option<&'static str>,
}

/// Null aliases deserialize as missing in transcripts. An invalid or conflicting map
/// must not fall back to identifying a qualified call by its name alone.
pub(crate) fn parse_call<'a>(
    name: &str,
    args: Option<&'a Value>,
    arguments: Option<&'a Value>,
) -> ParsedCall<'a> {
    let mut outer = None;
    for value in [args, arguments]
        .into_iter()
        .flatten()
        .filter(|v| !v.is_null())
    {
        let Some(map) = decode_map(value) else {
            return ParsedCall::default();
        };
        if outer.as_ref().is_some_and(|prior| prior != &map) {
            return ParsedCall::default();
        }
        outer = Some(map);
        if !is_candidate(name) {
            break;
        }
    }
    ParsedCall {
        mcp_tool: resolve_tool(name, outer.as_deref()),
        outer,
    }
}

pub(crate) fn tool_arguments<'a>(
    name: &str,
    outer: Option<&'a Map<String, Value>>,
) -> Option<Cow<'a, Map<String, Value>>> {
    let outer = outer?;
    if !is_wrapper(name) {
        return Some(Cow::Borrowed(outer));
    }
    decode_map(outer.get("Arguments").or_else(|| outer.get("arguments"))?)
}

/// Borrow objects and decode at most two layers of JSON string wrapping.
fn decode_map(inner: &Value) -> Option<Cow<'_, Map<String, Value>>> {
    if let Some(map) = inner.as_object() {
        return Some(Cow::Borrowed(map));
    }
    match serde_json::from_str::<Value>(inner.as_str()?).ok()? {
        Value::Object(map) => Some(Cow::Owned(map)),
        Value::String(encoded) => serde_json::from_str(&encoded).ok().map(Cow::Owned),
        _ => None,
    }
}

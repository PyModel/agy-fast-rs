//! `mcp_config.json` parsing, tool-profile inference, and native mutation.

use std::collections::HashSet;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::{
    EXPECTED_MCP_TOOLS, InstallerOptions, NATIVE_MCP_COMMAND, bundle, config,
    is_native_mcp_command, native_binary_path, resolve_source_repo_root,
    tool_profile_tools_or_default,
};
use crate::utils::fs_utils::resolve_path;

#[derive(Debug, Clone, Default)]
pub struct ExtractedMcpTools {
    pub configured_tools: Option<Vec<String>>,
    pub mcp_server_args: Vec<String>,
    pub mcp_raw_args: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct ApplyResult {
    pub applied: bool,
    pub reason: Option<&'static str>,
}

#[must_use]
pub fn resolve_mcp_entry_posix(opts: &InstallerOptions) -> (String, bool) {
    let target = native_binary_path(&resolve_path(&opts.target_dir.to_string_lossy(), None));
    let repo = native_binary_path(&resolve_source_repo_root());
    let chosen = if !opts.is_custom_target
        && !opts.is_project
        && !super::is_executable_file(&target)
        && super::is_executable_file(&repo)
    {
        repo
    } else {
        target
    };
    let exists = super::is_executable_file(&chosen);
    (
        chosen
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/"),
        exists,
    )
}

pub fn extract_configured_mcp_tools(
    installed_mcp_cfg: Option<&Map<String, Value>>,
) -> ExtractedMcpTools {
    let Some(fast) =
        installed_mcp_cfg.and_then(|c| c.get("mcpServers")?.as_object()?.get("fast")?.as_object())
    else {
        return ExtractedMcpTools::default();
    };
    let raw_args: Vec<String> = fast
        .get("args")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let raw_tools = raw_args
        .iter()
        .enumerate()
        .find_map(|(i, a)| {
            if a == "--tools" {
                raw_args.get(i + 1).cloned()
            } else {
                a.strip_prefix("--tools=").map(str::to_string)
            }
        })
        .or_else(|| {
            fast.get("env")
                .and_then(|e| e.get("AGY_FAST_TOOLS"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let mut seen = HashSet::new();
    let unique: Vec<String> = raw_tools
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|p| EXPECTED_MCP_TOOLS.contains(p) && seen.insert(*p))
        .map(str::to_string)
        .collect();
    if unique.is_empty() {
        return ExtractedMcpTools {
            configured_tools: None,
            mcp_server_args: Vec::new(),
            mcp_raw_args: raw_args,
        };
    }
    let joined = unique.join(",");
    ExtractedMcpTools {
        configured_tools: Some(unique),
        mcp_server_args: vec!["--tools".into(), joined],
        mcp_raw_args: raw_args,
    }
}

pub fn infer_tool_profile_from_list(tool_list: Option<&[String]>) -> &'static str {
    let Some(list) = tool_list.filter(|l| !l.is_empty()) else {
        return "full";
    };
    ["full", "readonly", "minimal"]
        .into_iter()
        .find(|&p| same_tool_set(list, tool_profile_tools_or_default(p)))
        .unwrap_or("custom")
}

pub fn same_tool_set(a: &[String], b: &[&str]) -> bool {
    let (mut sa, mut sb): (Vec<&str>, Vec<&str>) =
        (a.iter().map(String::as_str).collect(), b.to_vec());
    sa.sort_unstable();
    sa.dedup();
    sb.sort_unstable();
    sb.dedup();
    sa == sb
}

pub fn apply_tool_loading_to_copied_plugin_dir(
    plugin_dir: &Path,
    mode: &str,
    profile: &str,
    command: Option<&str>,
) -> Result<ApplyResult, String> {
    if let Some(r) = config::copied_plugin_skip_reason(plugin_dir) {
        return Ok(ApplyResult {
            applied: false,
            reason: Some(r),
        });
    }
    let mcp_path = plugin_dir.join("mcp_config.json");
    let Some(mut cfg) = config::read_json_safe(&mcp_path) else {
        return Ok(ApplyResult {
            applied: false,
            reason: Some("invalid-mcp-config"),
        });
    };
    let Some(fast) = cfg
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .and_then(|s| s.get_mut("fast"))
        .and_then(Value::as_object_mut)
    else {
        return Ok(ApplyResult {
            applied: false,
            reason: Some("invalid-mcp-config"),
        });
    };
    let existing_cmd = fast
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let eff_prof = config::parse_tool_profile_value(profile).unwrap_or("full");
    let enabled_tools = tool_profile_tools_or_default(eff_prof);

    if let Some(args) = fast.get("args").and_then(Value::as_array) {
        let (mut cleaned, mut i) = (Vec::with_capacity(args.len() + 2), 0);
        while i < args.len() {
            if args[i].as_str() == Some("--tools") {
                i += 2;
                continue;
            }
            if !args[i].as_str().is_some_and(|s| s.starts_with("--tools=")) {
                cleaned.push(args[i].clone());
            }
            i += 1;
        }
        if eff_prof != "full" {
            cleaned.extend([
                Value::String("--tools".into()),
                Value::String(enabled_tools.join(",")),
            ]);
        }
        fast.insert("args".into(), Value::Array(cleaned));
    }

    let unexpanded =
        existing_cmd.contains("${PLUGIN_ROOT}") || existing_cmd.contains("${PLUGIN_DATA}");
    if let Some(cmd) = command
        .map(str::trim)
        .filter(|c| !c.is_empty() && is_native_mcp_command(c))
    {
        fast.insert("command".into(), Value::String(cmd.into()));
    } else if existing_cmd.is_empty()
        || existing_cmd == NATIVE_MCP_COMMAND
        || existing_cmd == "agy-fast-mcp"
        || existing_cmd == "agy-fast"
        || !is_native_mcp_command(&existing_cmd)
        || unexpanded
    {
        fast.insert(
            "command".into(),
            Value::String(bundle::render_installed_native_mcp_command(plugin_dir)),
        );
    }
    if mode == "lazy" {
        fast.shift_remove("tools");
    } else {
        fast.insert(
            "tools".into(),
            Value::Object(
                enabled_tools
                    .iter()
                    .map(|&t| (t.into(), json!({ "eager": true })))
                    .collect(),
            ),
        );
    }
    bundle::write_pretty_json(&mcp_path, cfg)?;
    Ok(ApplyResult {
        applied: true,
        reason: None,
    })
}

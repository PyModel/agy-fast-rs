//! Port of `src/mcp-server-core.ts` — `MCP` tool schemas, CLI arg parsing,
//! schema compatibility filtering, `cwd` resolution, and server construction.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Map, Value, json};

use crate::protocol::mcp::{
    McpInitializeInfo, McpServerOptions, McpStdioServer, McpToolAnnotations, McpToolDefinition,
    McpToolDefinitionProvider, McpToolFuture, McpToolHandler, McpToolResult,
};
use crate::utils::fs_utils::{normalize_lexical, resolve_path};
use crate::utils::host_compat::{
    EditsFormatMode, HostSignals, MCP_CALL_BUDGET_SEC, ResolvedEditsFormat, ResolvedHostCompat,
    read_saved_edits_format_sync, resolve_host_compat, should_always_load_tools,
};
use crate::utils::mcp_cwd::{
    detect_non_workspace_cwd, infer_cwd_from_all_absolute_tool_args,
    is_explicit_absolute_or_home_path,
};
use crate::utils::session_workspace::{detect_plugin_install_dir, resolve_home_from_env};
use crate::utils::utf16::js_trim;

/// Advertised `MCP` server version (matches `package.json`).
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Canonical `MCP` tool names in deterministic registration order.
pub const ALL_MCP_TOOLS: [&str; 5] = [
    "batch_search",
    "apply_edits",
    "read_slices",
    "quick_outline",
    "run_checks",
];

const MINIMAL_SCHEMA_STRIPPED_KEYWORDS: [&str; 10] = [
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "minItems",
    "maxItems",
    "minLength",
    "maxLength",
    "pattern",
    "multipleOf",
];

/// Canonical identifier for an `agy-fast` `MCP` tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgyFastToolName {
    BatchSearch,
    ApplyEdits,
    ReadSlices,
    QuickOutline,
    RunChecks,
}

impl AgyFastToolName {
    /// Return the wire tool name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BatchSearch => "batch_search",
            Self::ApplyEdits => "apply_edits",
            Self::ReadSlices => "read_slices",
            Self::QuickOutline => "quick_outline",
            Self::RunChecks => "run_checks",
        }
    }

    /// Parse an exact wire tool name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "batch_search" => Some(Self::BatchSearch),
            "apply_edits" => Some(Self::ApplyEdits),
            "read_slices" => Some(Self::ReadSlices),
            "quick_outline" => Some(Self::QuickOutline),
            "run_checks" => Some(Self::RunChecks),
            _ => None,
        }
    }
}

/// JSON Schema keyword profile for `tools/list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaCompatMode {
    Standard,
    Minimal,
}

impl SchemaCompatMode {
    /// Return the canonical string name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Minimal => "minimal",
        }
    }
}

/// Configuration options for [`create_agy_fast_server`].
#[derive(Default)]
pub struct AgyFastServerOptions {
    pub env: Option<HashMap<String, String>>,
    pub config_edits_format: Option<EditsFormatMode>,
    pub schema_compat: Option<SchemaCompatMode>,
    pub process_cwd: Option<Arc<dyn Fn() -> PathBuf + Send + Sync>>,
    pub plugin_root: Option<PathBuf>,
    pub tools: Option<Vec<AgyFastToolName>>,
}

impl std::fmt::Debug for AgyFastServerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgyFastServerOptions")
            .field("env", &self.env.as_ref().map(|_| "<redacted>"))
            .field("config_edits_format", &self.config_edits_format)
            .field("schema_compat", &self.schema_compat)
            .field("process_cwd", &self.process_cwd.as_ref().map(|_| "<fn>"))
            .field("plugin_root", &self.plugin_root)
            .field("tools", &self.tools)
            .finish()
    }
}

/// Result of parsing `MCP` server CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedServerCliArgs {
    Help,
    Version,
    Run {
        schema_compat: Option<SchemaCompatMode>,
        tools: Option<HashSet<AgyFastToolName>>,
    },
}

pub(crate) fn default_plugin_root() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        return parent
            .parent()
            .map_or_else(|| parent.to_path_buf(), Path::to_path_buf);
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub(crate) const fn edits_format_mode_str(mode: EditsFormatMode) -> &'static str {
    match mode {
        EditsFormatMode::Auto => "auto",
        EditsFormatMode::Array => "array",
        EditsFormatMode::String => "string",
    }
}

fn env_get(env: Option<&HashMap<String, String>>, key: &str) -> Option<String> {
    match env {
        Some(map) => map.get(key).cloned(),
        None => std::env::var(key).ok(),
    }
}

fn json_quote(raw: &str) -> String {
    serde_json::to_string(raw).unwrap_or_else(|_| format!("\"{raw}\""))
}

fn json_object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Parse a comma-separated tool filter string (`--tools` or `AGY_FAST_TOOLS`).
pub fn parse_tool_filter(
    raw: &str,
    source_label: &str,
) -> Result<HashSet<AgyFastToolName>, String> {
    let parts: Vec<&str> = raw.split(',').map(js_trim).collect();
    let valid_list = ALL_MCP_TOOLS.join(", ");
    if parts.is_empty() || parts.iter().any(|part| part.is_empty()) {
        return Err(format!(
            "Invalid {source_label} value \"{raw}\". Expected comma-separated tool names from: {valid_list}."
        ));
    }
    let mut invalid = Vec::new();
    let mut out = HashSet::new();
    for part in parts {
        match AgyFastToolName::from_name(part) {
            Some(tool) => {
                out.insert(tool);
            }
            None => invalid.push(part),
        }
    }
    if !invalid.is_empty() {
        return Err(format!(
            "Unknown tool(s) in {source_label}: {}. Valid tools: {valid_list}.",
            invalid.join(", ")
        ));
    }
    Ok(out)
}

/// Parse a `--schema-compat` / `AGY_FAST_SCHEMA_COMPAT` value.
#[must_use]
pub fn parse_schema_compat_mode(raw: &str) -> Option<SchemaCompatMode> {
    match js_trim(raw).to_ascii_lowercase().as_str() {
        "standard" => Some(SchemaCompatMode::Standard),
        "minimal" => Some(SchemaCompatMode::Minimal),
        _ => None,
    }
}

/// Recursively strip JSON Schema range/length constraint keywords (`minimum`,
/// `maximum`, `minItems`, `maxItems`, etc.) while preserving schema structure
/// and property names (including properties literally named `"pattern"`).
#[must_use]
pub fn sanitize_schema_to_minimal_subset(node: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in node {
        if MINIMAL_SCHEMA_STRIPPED_KEYWORDS.contains(&key.as_str()) {
            continue;
        }
        if key == "properties"
            && let Value::Object(props_map) = value
        {
            let mut props = Map::new();
            for (prop_name, prop_schema) in props_map {
                let sanitized = match prop_schema {
                    Value::Object(obj) => Value::Object(sanitize_schema_to_minimal_subset(obj)),
                    other => other.clone(),
                };
                props.insert(prop_name.clone(), sanitized);
            }
            out.insert(key.clone(), Value::Object(props));
        } else if key == "items"
            && let Value::Object(items_obj) = value
        {
            out.insert(
                key.clone(),
                Value::Object(sanitize_schema_to_minimal_subset(items_obj)),
            );
        } else {
            let sanitized = match value {
                Value::Array(arr) => Value::Array(
                    arr.iter()
                        .map(|item| match item {
                            Value::Object(obj) => {
                                Value::Object(sanitize_schema_to_minimal_subset(obj))
                            }
                            other => other.clone(),
                        })
                        .collect(),
                ),
                Value::Object(obj) => Value::Object(sanitize_schema_to_minimal_subset(obj)),
                other => other.clone(),
            };
            out.insert(key.clone(), sanitized);
        }
    }
    out
}

/// Parse CLI arguments for the `MCP` stdio server (`--tools`, `--schema-compat`, `-h`/`--help`).
#[expect(
    clippy::implicit_hasher,
    reason = "Matches crate::utils::host_compat and mcp_cwd env parameter conventions"
)]
pub fn parse_mcp_server_cli_args(
    argv: &[String],
    env: Option<&HashMap<String, String>>,
) -> Result<ParsedServerCliArgs, String> {
    let mut schema_compat: Option<SchemaCompatMode> = None;
    let mut tools: Option<HashSet<AgyFastToolName>> = None;
    let valid_list = ALL_MCP_TOOLS.join(", ");

    let mut i = 0usize;
    while i < argv.len() {
        let Some(arg) = argv.get(i).map(String::as_str) else {
            break;
        };
        if arg == "-h" || arg == "--help" {
            return Ok(ParsedServerCliArgs::Help);
        }
        if arg == "-V" || arg == "--version" {
            return Ok(ParsedServerCliArgs::Version);
        }
        if arg == "--tools" || arg.starts_with("--tools=") {
            let raw_tools = if let Some(rest) = arg.strip_prefix("--tools=") {
                rest
            } else {
                let next = argv.get(i + 1).map(String::as_str);
                match next {
                    Some(val) if !val.starts_with('-') => {
                        i += 1;
                        val
                    }
                    _ => {
                        return Err(format!(
                            "Missing value after --tools. Valid tools: {valid_list}."
                        ));
                    }
                }
            };
            tools = Some(parse_tool_filter(raw_tools, "--tools")?);
            i += 1;
            continue;
        }
        if arg == "--schema-compat" || arg.starts_with("--schema-compat=") {
            let raw_value = if let Some(rest) = arg.strip_prefix("--schema-compat=") {
                Some(rest)
            } else {
                i += 1;
                argv.get(i).map(String::as_str)
            };
            let Some(val) = raw_value.filter(|v| !js_trim(v).is_empty()) else {
                return Err(
                    "Missing value for --schema-compat (expected: standard | minimal).".to_owned(),
                );
            };
            let Some(parsed) = parse_schema_compat_mode(val) else {
                return Err(format!(
                    "Invalid --schema-compat value {} (expected: standard | minimal).",
                    json_quote(val)
                ));
            };
            schema_compat = Some(parsed);
            i += 1;
            continue;
        }
        return Err(format!(
            "Unknown argument {}. Run with --help for usage.",
            json_quote(arg)
        ));
    }

    if tools.is_none()
        && let Some(env_tools) = env_get(env, "AGY_FAST_TOOLS")
    {
        let trimmed = js_trim(&env_tools);
        if !trimmed.is_empty() {
            tools = Some(parse_tool_filter(trimmed, "AGY_FAST_TOOLS")?);
        }
    }

    Ok(ParsedServerCliArgs::Run {
        schema_compat,
        tools,
    })
}

/// Format the exact `MCP` stdio server help message (including trailing newline).
#[must_use]
pub fn format_mcp_server_help() -> String {
    let valid_list = ALL_MCP_TOOLS.join(", ");
    let valid_line = format!("      (valid: {valid_list}; env: AGY_FAST_TOOLS).");
    [
        "agy-fast MCP stdio server",
        "",
        "Usage:",
        "  agy-fast-mcp [--tools <tool1,tool2,...>] [--schema-compat <standard|minimal>]",
        "  agy-fast mcp [--tools <tool1,tool2,...>] [--schema-compat <standard|minimal>]",
        "  agy-fast-mcp --cli <search|outline|slice|edit|check> [args...]",
        "",
        "Options:",
        "  --tools <list>",
        "      Comma-separated subset of MCP tools to expose",
        valid_line.as_str(),
        "  --schema-compat <standard|minimal>",
        "      Schema keyword profile for tools/list (env: AGY_FAST_SCHEMA_COMPAT).",
        "      'minimal' strips numeric/array range keywords (minimum/maximum/minItems/maxItems)",
        "      for strict JSON Schema subset hosts while keeping all runtime checks intact.",
        "  -h, --help",
        "      Show this help message.",
        "  -V, --version",
        "      Show server version.",
        "",
    ]
    .join("\n")
}

/// Write the `MCP` stdio server help text to stdout.
pub fn print_mcp_server_help() {
    let help = format_mcp_server_help();
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(help.as_bytes());
    let _ = stdout.flush();
}

fn apply_schema_compat(def: McpToolDefinition, mode: SchemaCompatMode) -> McpToolDefinition {
    match mode {
        SchemaCompatMode::Standard => def,
        SchemaCompatMode::Minimal => McpToolDefinition {
            input_schema: sanitize_schema_to_minimal_subset(&def.input_schema),
            ..def
        },
    }
}

fn build_apply_edits_tool_definition(compat: &ResolvedHostCompat) -> McpToolDefinition {
    let prefer_string_edits = compat.edits_format == ResolvedEditsFormat::String;
    let edits_schema = if prefer_string_edits {
        json!({
            "type": "string",
            "description": "JSON array string (1-50 files): [{\"path\",\"hunks\"?:[{\"target\",\"replacement\",\"startLine\"?,\"endLine\"?,\"replaceAll\"?}],\"create\"?,\"overwrite\"?}]. Exact target in 1-based window (all if replaceAll). Nonempty hunks XOR full-file create. overwrite allows replacing via create. Native arrays also work, but call_mcp_tool can turn long ones into []."
        })
    } else {
        json!({
            "type": "array",
            "minItems": 1,
            "maxItems": 50,
            "items": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "hunks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "target": { "type": "string" },
                                "replacement": { "type": "string" },
                                "startLine": { "type": "integer", "minimum": 1 },
                                "endLine": { "type": "integer", "minimum": 1 },
                                "replaceAll": { "type": "boolean" }
                            },
                            "required": ["target", "replacement"]
                        }
                    },
                    "create": { "type": "string" },
                    "overwrite": { "type": "boolean" }
                },
                "required": ["path"]
            }
        })
    };

    let base_desc = format!(
        "Atomic edits. One edits entry per file. Copy exact target text. Omit line bounds for a unique target (1-based). bestEffort writes valid files. dryRun validates only. verify runs in cwd after writes (60s/4000 chars, {MCP_CALL_BUDGET_SEC}s max, CI=1). diff shows +-2 lines. 8800B UTF-8 max. Absolute cwd if no roots/list."
    );
    let description = if prefer_string_edits {
        base_desc
    } else {
        format!(
            "{base_desc} Use create XOR hunks; overwrite replaces files; replaceAll covers scope."
        )
    };

    McpToolDefinition {
        name: "apply_edits".to_owned(),
        description,
        input_schema: json_object(json!({
            "type": "object",
            "properties": {
                "cwd": { "type": "string" },
                "edits": edits_schema,
                "dryRun": { "type": "boolean" },
                "bestEffort": { "type": "boolean" },
                "diff": { "type": "boolean" },
                "verify": { "type": "string" },
                "verifyTimeoutSec": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MCP_CALL_BUDGET_SEC
                },
                "maxVerifyChars": {
                    "type": "integer",
                    "minimum": 300,
                    "maximum": 7500
                }
            },
            "required": ["edits"]
        })),
        annotations: Some(McpToolAnnotations {
            title: Some("Apply Batched Edits".to_owned()),
            read_only_hint: Some(false),
            destructive_hint: Some(true),
            idempotent_hint: Some(false),
            open_world_hint: Some(true),
        }),
        meta: None,
    }
}

fn build_batch_search_tool_definition() -> McpToolDefinition {
    McpToolDefinition {
        name: "batch_search".to_owned(),
        description: "Parallel text|regex|symbol|related|fuzzy|glob(*/{a,b}, no |)|git(read-only). outputMode (not type): content|files_with_matches|count. Query path (alias cwd). Abs cwd if no roots/list. symbol=def-first, related=imports/tests, enclosing=fn/class. Skips lockfiles, *.min.*, *.map. Defaults: content, contextLines=0(<=20), maxResults=40, maxChars=8500 (8800B).".to_owned(),
        input_schema: json_object(json!({
            "type": "object",
            "properties": {
                "cwd": { "type": "string" },
                "queries": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 20,
                    "items": {
                        "type": "object",
                        "properties": {
                            "type": {
                                "type": "string",
                                "enum": ["text", "regex", "glob", "fuzzy", "git", "symbol", "related"]
                            },
                            "pattern": { "type": "string" },
                            "path": { "type": "string" },
                            "cwd": { "type": "string" },
                            "glob": { "type": "string" },
                            "multiline": { "type": "boolean" },
                            "outputMode": {
                                "type": "string",
                                "enum": ["content", "files_with_matches", "count"]
                            },
                            "fileType": { "type": "string" },
                            "sortBy": { "type": "string", "enum": ["path", "mtime"] },
                            "caseSensitive": { "type": "boolean" },
                            "contextLines": { "type": "integer", "minimum": 0 },
                            "maxResults": { "type": "integer", "minimum": 1, "maximum": 200 },
                            "enclosing": { "type": "boolean" }
                        },
                        "required": ["type", "pattern"]
                    }
                },
                "maxChars": { "type": "integer", "minimum": 500, "maximum": 8800 }
            },
            "required": ["queries"]
        })),
        annotations: Some(McpToolAnnotations {
            title: Some("Batched Workspace Search".to_owned()),
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        }),
        meta: None,
    }
}

fn build_read_slices_tool_definition() -> McpToolDefinition {
    McpToolDefinition {
        name: "read_slices".to_owned(),
        description: "Batch outlines (TS/JS/HTML/Vue/Svelte/CSS/Py/GDScript/Go/Rust/Java/MD/JSON/YAML; prefer 5-8 medium/large, max 40), symbol bodies, + tiny <=120-line slices. For >150 known lines total, prefer parallel read_file(StartLine, EndLine) if available (agy: 46KB/call, no remote check). Absolute cwd if no roots/list (Desktop 2.0 Hub). symbols: 'path::sym1,Cls.m'; lineRanges: 'path:start-end,s2-e2'; slices: 1-based [start,end]. maxChars 8500; 8800B cap.".to_owned(),
        input_schema: json_object(json!({
            "type": "object",
            "properties": {
                "cwd": { "type": "string" },
                "outlines": {
                    "type": "array",
                    "maxItems": 40,
                    "items": { "type": "string" }
                },
                "symbols": {
                    "type": "array",
                    "maxItems": 30,
                    "items": { "type": "string" }
                },
                "slices": {
                    "type": "array",
                    "maxItems": 30,
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "ranges": {
                                "type": "array",
                                "minItems": 1,
                                "items": {
                                    "type": "array",
                                    "minItems": 2,
                                    "maxItems": 2,
                                    "items": { "type": "integer", "minimum": 1 }
                                }
                            }
                        },
                        "required": ["path", "ranges"]
                    }
                },
                "lineRanges": {
                    "type": "array",
                    "maxItems": 30,
                    "items": { "type": "string" }
                },
                "maxChars": { "type": "integer", "minimum": 1000, "maximum": 8800 }
            }
        })),
        annotations: Some(McpToolAnnotations {
            title: Some("Read Symbol Slices & Outlines".to_owned()),
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        }),
        meta: None,
    }
}

fn build_quick_outline_tool_definition() -> McpToolDefinition {
    McpToolDefinition {
        name: "quick_outline".to_owned(),
        description: "Fast symbol/section outlines or signatures-only skeleton (mode='skeleton') for large files (TS/JS/HTML/Vue/Svelte/CSS/Py/GDScript/Go/Rust/Java/MD/JSON/YAML; prefer 5-8 medium/large, more for small/skeleton, max 40) before ranged read_file. Absolute cwd if no roots/list (Desktop 2.0 Hub). maxChars default 8500; 8800B UTF-8 max.".to_owned(),
        input_schema: json_object(json!({
            "type": "object",
            "properties": {
                "cwd": { "type": "string" },
                "paths": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 40,
                    "items": { "type": "string" }
                },
                "mode": { "type": "string", "enum": ["outline", "skeleton"] },
                "maxChars": { "type": "integer", "minimum": 1000, "maximum": 8800 }
            },
            "required": ["paths"]
        })),
        annotations: Some(McpToolAnnotations {
            title: Some("Quick Symbol Outline".to_owned()),
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        }),
        meta: None,
    }
}

fn build_run_checks_tool_definition() -> McpToolDefinition {
    McpToolDefinition {
        name: "run_checks".to_owned(),
        description: format!(
            "Batch >=2 independent tests, builds, lints, or pass/fail checks concurrently (for 1 command or stdout inspection, use run_command; use parallel run_command for full-stdout CLI queries). Defaults CI=1 (override with empty CI=). outputMode='compact' default (1-line pass summary + failures); use 'full' ONLY to inspect passing (exit-0) warnings. concurrency=4; failFast aborts remaining cmds on first fail. timeoutSec=60; shared {MCP_CALL_BUDGET_SEC}s budget (agy drops at 180s; unstarted marked not run). Abs cwd if no roots/list; command.cwd overrides; name is label. maxChars 8000; 8800B."
        ),
        input_schema: json_object(json!({
            "type": "object",
            "properties": {
                "cwd": { "type": "string" },
                "commands": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 12,
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" },
                            "command": { "type": "string" },
                            "cwd": { "type": "string" },
                            "timeoutSec": {
                                "type": "integer",
                                "minimum": 1,
                                "maximum": MCP_CALL_BUDGET_SEC
                            }
                        },
                        "required": ["command"]
                    }
                },
                "concurrency": { "type": "integer", "minimum": 1, "maximum": 8 },
                "timeoutSec": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MCP_CALL_BUDGET_SEC
                },
                "outputMode": { "type": "string", "enum": ["compact", "full"] },
                "failFast": { "type": "boolean" },
                "maxChars": { "type": "integer", "minimum": 500, "maximum": 8800 }
            },
            "required": ["commands"]
        })),
        annotations: Some(McpToolAnnotations {
            title: Some("Run Concurrent Checks".to_owned()),
            read_only_hint: Some(false),
            destructive_hint: Some(true),
            idempotent_hint: Some(false),
            open_world_hint: Some(true),
        }),
        meta: None,
    }
}

struct SharedServerState {
    default_cwd: Option<PathBuf>,
    always_load_tools: bool,
    host_compat: ResolvedHostCompat,
}

struct CwdResolver {
    env: Option<HashMap<String, String>>,
    process_cwd: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    script_plugin_root: PathBuf,
    shared: Arc<Mutex<SharedServerState>>,
}

impl CwdResolver {
    fn resolve(
        &self,
        tool_name: AgyFastToolName,
        mut args: Map<String, Value>,
    ) -> Result<(Map<String, Value>, PathBuf), String> {
        if let Some(raw) = args.get("cwd")
            && !raw.is_null()
            && !raw.is_string()
        {
            let kind = match raw {
                Value::Array(_) => "array",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::Object(_) => "object",
                Value::Null | Value::String(_) => "unknown",
            };
            return Err(format!(
                "Error: 'cwd' must be a string path (received {kind})."
            ));
        }

        let raw_cwd = args
            .get("cwd")
            .and_then(Value::as_str)
            .map_or("", js_trim)
            .to_owned();
        let default_cwd = lock_or_recover(&self.shared).default_cwd.clone();
        let env_ref = self.env.as_ref();

        if raw_cwd.is_empty() {
            if let Some(dir) = default_cwd {
                let dir_str = dir.to_string_lossy().into_owned();
                args.insert("cwd".to_owned(), Value::String(dir_str));
                return Ok((args, dir));
            }
            let proc_cwd = (self.process_cwd)();
            if let Some(plugin_fallback_dir) =
                detect_plugin_install_dir(&proc_cwd, &self.script_plugin_root, env_ref, false)
            {
                if let Some(inferred) =
                    infer_cwd_from_all_absolute_tool_args(tool_name.as_str(), &args, env_ref)
                {
                    let inferred_str = inferred.to_string_lossy().into_owned();
                    args.insert("cwd".to_owned(), Value::String(inferred_str));
                    return Ok((args, inferred));
                }
                return Err(format!(
                    "Error: 'cwd' is required because this host did not report a workspace root via MCP roots/list and the MCP server started inside the plugin directory ({plugin_fallback_dir}). Pass the active workspace root explicitly in 'cwd'."
                ));
            }
            if let Some(non_workspace) = detect_non_workspace_cwd(env_ref, &proc_cwd) {
                if let Some(inferred) =
                    infer_cwd_from_all_absolute_tool_args(tool_name.as_str(), &args, env_ref)
                {
                    let inferred_str = inferred.to_string_lossy().into_owned();
                    args.insert("cwd".to_owned(), Value::String(inferred_str));
                    return Ok((args, inferred));
                }
                return Err(format!(
                    "Error: 'cwd' is required because this host did not report a workspace root via MCP roots/list and the MCP server started in {} ({}), which is not a workspace. Pass the active workspace root explicitly in 'cwd'.",
                    non_workspace.place,
                    non_workspace.dir.display()
                ));
            }
            args.remove("cwd");
            return Ok((args, proc_cwd));
        }

        if !is_explicit_absolute_or_home_path(&raw_cwd) {
            if let Some(dir) = default_cwd {
                let resolved = resolve_path(&raw_cwd, Some(&dir));
                let resolved_str = resolved.to_string_lossy().into_owned();
                args.insert("cwd".to_owned(), Value::String(resolved_str));
                return Ok((args, resolved));
            }
            let proc_cwd = (self.process_cwd)();
            if let Some(plugin_fallback_dir) =
                detect_plugin_install_dir(&proc_cwd, &self.script_plugin_root, env_ref, false)
            {
                return Err(format!(
                    "Error: 'cwd' must be an absolute workspace path because this host did not report a workspace root via MCP roots/list and the MCP server started inside the plugin directory ({plugin_fallback_dir}). Received relative cwd: {}.",
                    json_quote(&raw_cwd)
                ));
            }
            if let Some(non_workspace) = detect_non_workspace_cwd(env_ref, &proc_cwd) {
                return Err(format!(
                    "Error: 'cwd' must be an absolute workspace path because this host did not report a workspace root via MCP roots/list and the MCP server started in {} ({}), which is not a workspace. Received relative cwd: {}.",
                    non_workspace.place,
                    non_workspace.dir.display(),
                    json_quote(&raw_cwd)
                ));
            }
            let resolved = resolve_path(&raw_cwd, Some(&proc_cwd));
            let resolved_str = resolved.to_string_lossy().into_owned();
            args.insert("cwd".to_owned(), Value::String(resolved_str));
            return Ok((args, resolved));
        }

        let effective = if raw_cwd == "~" {
            resolve_home_from_env(env_ref).unwrap_or_else(|| resolve_path(&raw_cwd, None))
        } else if let Some(rest) = raw_cwd
            .strip_prefix("~/")
            .or_else(|| raw_cwd.strip_prefix("~\\"))
            && let Some(home) = resolve_home_from_env(env_ref)
        {
            normalize_lexical(&home.join(rest))
        } else {
            resolve_path(&raw_cwd, None)
        };
        let effective_str = effective.to_string_lossy().into_owned();
        args.insert("cwd".to_owned(), Value::String(effective_str));
        Ok((args, effective))
    }
}

fn make_tool_handler<F, Fut>(
    resolver: Arc<CwdResolver>,
    tool_name: AgyFastToolName,
    invoke: F,
) -> McpToolHandler
where
    F: Fn(Map<String, Value>, PathBuf) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = McpToolResult> + Send + 'static,
{
    let invoke = Arc::new(invoke);
    Arc::new(move |args: Map<String, Value>| -> McpToolFuture {
        let resolver = Arc::clone(&resolver);
        let invoke = Arc::clone(&invoke);
        Box::pin(async move {
            match resolver.resolve(tool_name, args) {
                Ok((resolved_args, effective_cwd)) => {
                    Ok(invoke(resolved_args, effective_cwd).await)
                }
                Err(error) => Ok(McpToolResult {
                    text: error,
                    is_error: true,
                }),
            }
        })
    })
}

/// Construct and register all selected `agy-fast` tools on an [`McpStdioServer`].
pub fn create_agy_fast_server(options: AgyFastServerOptions) -> Result<McpStdioServer, String> {
    let selected_tools: Option<HashSet<AgyFastToolName>> = match options.tools {
        Some(list) => {
            if list.is_empty() {
                return Err(format!(
                    "Invalid options.tools value (empty). Expected at least one tool from: {}.",
                    ALL_MCP_TOOLS.join(", ")
                ));
            }
            Some(list.into_iter().collect())
        }
        None => None,
    };

    let should_register = |name: AgyFastToolName| -> bool {
        selected_tools
            .as_ref()
            .is_none_or(|set| set.contains(&name))
    };

    let env = options.env;
    let env_ref = env.as_ref();
    let process_cwd = options.process_cwd.unwrap_or_else(|| {
        Arc::new(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    });
    let script_plugin_root = options.plugin_root.unwrap_or_else(default_plugin_root);
    let saved_edits_format = options
        .config_edits_format
        .or_else(|| read_saved_edits_format_sync(env_ref));
    let schema_compat = options
        .schema_compat
        .or_else(|| {
            env_get(env_ref, "AGY_FAST_SCHEMA_COMPAT").and_then(|v| parse_schema_compat_mode(&v))
        })
        .unwrap_or(SchemaCompatMode::Standard);

    let initial_host_compat = resolve_host_compat(&HostSignals {
        env: env.clone(),
        config_edits_format: saved_edits_format.map(|m| edits_format_mode_str(m).to_owned()),
        ..HostSignals::default()
    });
    let initial_always_load = should_always_load_tools(None, env_ref);

    let shared = Arc::new(Mutex::new(SharedServerState {
        default_cwd: None,
        always_load_tools: initial_always_load,
        host_compat: initial_host_compat,
    }));

    let meta_shared = Arc::clone(&shared);
    let init_shared = Arc::clone(&shared);
    let init_env = env.clone();
    let roots_shared = Arc::clone(&shared);
    let roots_env = env.clone();
    let roots_plugin_root = script_plugin_root.clone();

    let server = McpStdioServer::new(McpServerOptions {
        name: "agy-fast".to_owned(),
        version: SERVER_VERSION.to_owned(),
        tool_definition_meta: Some(Arc::new(move || {
            let always = lock_or_recover(&meta_shared).always_load_tools;
            if always {
                let mut meta = Map::new();
                meta.insert("anthropic/alwaysLoad".to_owned(), Value::Bool(true));
                Some(meta)
            } else {
                None
            }
        })),
        on_initialize: Some(Arc::new(move |info: McpInitializeInfo| {
            let client_name = info.client_info.as_ref().and_then(|c| c.name.as_deref());
            let client_version = info.client_info.as_ref().and_then(|c| c.version.clone());
            let always = should_always_load_tools(client_name, init_env.as_ref());
            let compat = resolve_host_compat(&HostSignals {
                client_name: client_name.map(ToOwned::to_owned),
                client_version,
                env: init_env.clone(),
                config_edits_format: saved_edits_format
                    .map(|m| edits_format_mode_str(m).to_owned()),
                ..HostSignals::default()
            });
            let mut guard = lock_or_recover(&init_shared);
            guard.always_load_tools = always;
            guard.host_compat = compat;
        })),
        should_request_roots: Some(Arc::new(|_tool_name: &str, args: &Map<String, Value>| {
            let Some(raw_cwd) = args.get("cwd") else {
                return true;
            };
            if raw_cwd.is_null() {
                return true;
            }
            let Some(s) = raw_cwd.as_str() else {
                return false;
            };
            if js_trim(s).is_empty() {
                return true;
            }
            !is_explicit_absolute_or_home_path(s)
        })),
        on_workspace_roots: Some(Arc::new(move |paths: Vec<String>| {
            let pick_root = || {
                for candidate in paths {
                    let candidate_path = PathBuf::from(&candidate);
                    if detect_plugin_install_dir(
                        &candidate_path,
                        &roots_plugin_root,
                        roots_env.as_ref(),
                        false,
                    )
                    .is_some()
                    {
                        continue;
                    }
                    if detect_non_workspace_cwd(roots_env.as_ref(), &candidate_path).is_some() {
                        continue;
                    }
                    if std::fs::metadata(&candidate_path).is_ok_and(|meta| meta.is_dir()) {
                        return Some(candidate_path);
                    }
                }
                None
            };
            let chosen = match tokio::runtime::Handle::try_current() {
                Ok(handle)
                    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
                {
                    tokio::task::block_in_place(pick_root)
                }
                _ => pick_root(),
            };
            lock_or_recover(&roots_shared).default_cwd = chosen;
        })),
        roots_timeout_ms: None,
        max_frame_bytes: None,
    });

    let resolver = Arc::new(CwdResolver {
        env,
        process_cwd,
        script_plugin_root,
        shared: Arc::clone(&shared),
    });

    if should_register(AgyFastToolName::BatchSearch) {
        server.register_tool(
            McpToolDefinitionProvider::Static(apply_schema_compat(
                build_batch_search_tool_definition(),
                schema_compat,
            )),
            make_tool_handler(
                Arc::clone(&resolver),
                AgyFastToolName::BatchSearch,
                |args_map, cwd| async move {
                    let res = crate::tools::batch_search::run_batch_search(&args_map, &cwd).await;
                    McpToolResult {
                        text: res.text,
                        is_error: res.is_error,
                    }
                },
            ),
        );
    }

    if should_register(AgyFastToolName::ApplyEdits) {
        let def_shared = Arc::clone(&shared);
        server.register_tool(
            McpToolDefinitionProvider::Dynamic(Arc::new(move || {
                let compat = lock_or_recover(&def_shared).host_compat.clone();
                apply_schema_compat(build_apply_edits_tool_definition(&compat), schema_compat)
            })),
            make_tool_handler(
                Arc::clone(&resolver),
                AgyFastToolName::ApplyEdits,
                |args_map, cwd| async move {
                    let res = crate::tools::apply_edits::run_apply_edits(&args_map, &cwd).await;
                    McpToolResult {
                        text: res.text,
                        is_error: res.is_error,
                    }
                },
            ),
        );
    }

    if should_register(AgyFastToolName::ReadSlices) {
        server.register_tool(
            McpToolDefinitionProvider::Static(apply_schema_compat(
                build_read_slices_tool_definition(),
                schema_compat,
            )),
            make_tool_handler(
                Arc::clone(&resolver),
                AgyFastToolName::ReadSlices,
                |args_map, cwd| async move {
                    match tokio::task::spawn_blocking(move || {
                        crate::tools::read_slices::run_read_slices(&args_map, &cwd)
                    })
                    .await
                    {
                        Ok(res) => res,
                        Err(err) => McpToolResult {
                            text: format!("Error: read_slices task failed: {err}"),
                            is_error: true,
                        },
                    }
                },
            ),
        );
    }

    if should_register(AgyFastToolName::QuickOutline) {
        server.register_tool(
            McpToolDefinitionProvider::Static(apply_schema_compat(
                build_quick_outline_tool_definition(),
                schema_compat,
            )),
            make_tool_handler(
                Arc::clone(&resolver),
                AgyFastToolName::QuickOutline,
                |args_map, cwd| async move {
                    match tokio::task::spawn_blocking(move || {
                        crate::tools::read_slices::run_quick_outline(&args_map, &cwd)
                    })
                    .await
                    {
                        Ok(res) => res,
                        Err(err) => McpToolResult {
                            text: format!("Error: quick_outline task failed: {err}"),
                            is_error: true,
                        },
                    }
                },
            ),
        );
    }

    if should_register(AgyFastToolName::RunChecks) {
        server.register_tool(
            McpToolDefinitionProvider::Static(apply_schema_compat(
                build_run_checks_tool_definition(),
                schema_compat,
            )),
            make_tool_handler(
                Arc::clone(&resolver),
                AgyFastToolName::RunChecks,
                |args_map, cwd| async move {
                    let res = crate::tools::run_checks::run_checks(&args_map, &cwd).await;
                    McpToolResult {
                        text: res.text,
                        is_error: res.is_error,
                    }
                },
            ),
        );
    }

    Ok(server)
}

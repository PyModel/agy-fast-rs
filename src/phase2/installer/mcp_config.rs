//! `mcp-config` subcommand and `mcp_config.json` / `hooks.json` generation & merging.

use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::{
    EXPECTED_MCP_TOOLS, InstallerOptions, NATIVE_MCP_COMMAND, bundle, config,
    escape_posix_double_quoted, escape_posix_single_quoted, has_control_chars,
    is_native_mcp_command, native_binary_path, resolve_source_repo_root, rules, tool_profile_tools,
    tool_profile_tools_or_default, write_file_atomically,
};
use crate::utils::fs_utils::{is_native_rust_plugin_install, resolve_path};
use crate::utils::rules_profile::COMPACT_RULES_MARKER;

const POSIX_HOOK_TAIL_MARKER: &str = "; [ -n \"$N\" ] && exec \"$N\" ";
const POSIX_HOOK_END_SUFFIX: &str = " || printf '{}'";

static BARE_NODE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?s)^node\s+(.+)$").ok());
static WIN_CALL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?s)^call\s+"[^"]+"\s+(.+)$"#).ok());
static WIN_PINNED_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"^call\s+"([^"]+)"\s+"#).ok());

/// Extracted `--tools` subset and forwarded CLI args from an installed `mcp_config.json`.
#[derive(Debug, Clone, Default)]
pub struct ExtractedMcpTools {
    pub configured_tools: Option<Vec<String>>,
    pub mcp_server_args: Vec<String>,
    pub mcp_raw_args: Vec<String>,
}

/// Outcome of applying config updates to an installed plugin directory.
#[derive(Debug, Clone, Copy)]
pub struct ApplyResult {
    pub applied: bool,
    pub reason: Option<&'static str>,
}

pub fn parse_mcp_config_tools(raw_tools: Option<&str>) -> Result<Option<Vec<String>>, String> {
    let Some(raw) = raw_tools else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "Invalid --tools value \"{raw}\". Expected comma-separated tool names from: {}.",
            EXPECTED_MCP_TOOLS.join(", ")
        ));
    }
    let parts: Vec<&str> = trimmed.split(',').map(str::trim).collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err(format!(
            "Invalid --tools value \"{raw}\": empty tool entry in comma-separated list. Valid tools: {}.",
            EXPECTED_MCP_TOOLS.join(", ")
        ));
    }
    let invalid: Vec<&str> = parts
        .iter()
        .copied()
        .filter(|name| !EXPECTED_MCP_TOOLS.contains(name))
        .collect();
    if !invalid.is_empty() {
        return Err(format!(
            "Unknown tool(s) in --tools: {}. Valid tools: {}.",
            invalid.join(", "),
            EXPECTED_MCP_TOOLS.join(", ")
        ));
    }
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for p in parts {
        if seen.insert(p) {
            unique.push(p.to_string());
        }
    }
    Ok(Some(unique))
}

#[must_use]
pub fn resolve_mcp_entry_posix(opts: &InstallerOptions) -> (String, bool) {
    let target_dir = resolve_path(&opts.target_dir.to_string_lossy(), None);
    let target_mcp = native_binary_path(&target_dir);
    let repo_mcp = native_binary_path(&resolve_source_repo_root());
    let chosen = if !opts.is_custom_target
        && !opts.is_project
        && !super::is_executable_file(&target_mcp)
        && super::is_executable_file(&repo_mcp)
    {
        repo_mcp
    } else {
        target_mcp
    };
    let exists = super::is_executable_file(&chosen);
    let posix = chosen
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/");
    (posix, exists)
}

pub fn render_mcp_config_snippet(
    host: &str,
    mcp_entry_posix: &str,
    opts: &InstallerOptions,
    selected_tools: Option<&[String]>,
    command: &str,
) -> String {
    let (effective_command, mut args) = if is_native_mcp_command(command) {
        (command.to_string(), Vec::new())
    } else if is_native_mcp_command(mcp_entry_posix) {
        let cmd = if host == "antigravity" && mcp_entry_posix.is_empty() {
            String::from(NATIVE_MCP_COMMAND)
        } else {
            mcp_entry_posix.to_string()
        };
        (cmd, Vec::new())
    } else {
        (command.to_string(), vec![mcp_entry_posix.to_string()])
    };
    if let Some(tools) = selected_tools {
        args.push(String::from("--tools"));
        args.push(tools.join(","));
    }
    if opts.schema_compat == "minimal" {
        args.push(String::from("--schema-compat=minimal"));
    }

    let mut server_cfg = Map::new();
    server_cfg.insert(String::from("command"), Value::String(effective_command));
    server_cfg.insert(
        String::from("args"),
        Value::Array(args.into_iter().map(Value::String).collect()),
    );

    let server_key = if host == "antigravity" {
        if opts.tool_loading != "lazy" {
            let mut tools_map = Map::new();
            match selected_tools {
                Some(list) => {
                    for name in list {
                        tools_map.insert(name.clone(), json!({ "eager": true }));
                    }
                }
                None => {
                    for name in EXPECTED_MCP_TOOLS {
                        tools_map.insert((*name).to_string(), json!({ "eager": true }));
                    }
                }
            }
            server_cfg.insert(String::from("tools"), Value::Object(tools_map));
        }
        "fast"
    } else {
        "agy-fast"
    };

    let mut servers = Map::new();
    servers.insert(server_key.to_string(), Value::Object(server_cfg));
    let mut root = Map::new();
    root.insert(String::from("mcpServers"), Value::Object(servers));

    let body = serde_json::to_string_pretty(&Value::Object(root)).unwrap_or_default();
    format!("{body}\n")
}

fn cli_subcommands_for(enabled: &HashSet<&str>) -> Vec<&'static str> {
    let cli_map = [
        ("batch_search", "search"),
        ("quick_outline", "outline"),
        ("read_slices", "slice"),
        ("apply_edits", "edit"),
        ("run_checks", "check"),
    ];
    cli_map
        .into_iter()
        .filter(|(tool, _)| enabled.contains(tool))
        .map(|(_, sub)| sub)
        .collect()
}

fn render_compact_generic_rules_template(
    selected_tools: Option<&[String]>,
    mcp_entry_posix: &str,
) -> String {
    let enabled: HashSet<&str> = match selected_tools {
        Some(list) => list.iter().map(String::as_str).collect(),
        None => EXPECTED_MCP_TOOLS.iter().copied().collect(),
    };
    let mut tool_bullets: Vec<String> = Vec::new();
    if enabled.contains("batch_search") {
        tool_bullets.push(String::from(
            "- **Batch search (`batch_search`)**: Pack `>=2` text/regex/symbol/related/glob/fuzzy/read-only git queries into 1 call (start broad scans with `outputMode: \"files_with_matches\"`/`\"count\"`, use `type: \"symbol\"` with `enclosing: true` for definitions, and `type: \"related\"` for importers/tests).",
        ));
    }
    if enabled.contains("quick_outline") || enabled.contains("read_slices") {
        let slice_hint = if enabled.contains("read_slices") {
            " Use `read_slices` only for targeted `symbols` or `<=120`-line slices."
        } else {
            ""
        };
        tool_bullets.push(format!(
            "- **Tiered file reading (`quick_outline` + native reads)**: For known files `<=800` lines (cap `<=3`, never blind fan-out after `glob`), read in parallel; for unknown-length / `>800`-line / `>=3` files, run `quick_outline(mode: \"skeleton\")` or search first, then read in `300-600`-line chunks (no repeated narrow slices or re-reads).{slice_hint}"
        ));
    }
    if enabled.contains("apply_edits") {
        tool_bullets.push(String::from(
            "- **Atomic edits (`apply_edits`)**: Pack edits across `>=2` files or multiple hunks in 1 file into 1 call (**omit `startLine`/`endLine` on unique targets**; pass bounds only for duplicates; `bestEffort: true` for `>=3` files; skip in read-only plan modes). Keep single small edits on the native editor.",
        ));
    }
    if enabled.contains("run_checks") {
        tool_bullets.push(String::from(
            "- **Batch checks (`run_checks`)**: Pack `>=2` independent non-interactive checks (tests, builds, lints) into 1 call (default `compact`, `CI=1`, shared 150s budget). Keep single commands or full-stdout probes on the native shell.",
        ));
    }
    let cli_subcmds = cli_subcommands_for(&enabled);
    if !cli_subcmds.is_empty() {
        let escaped = escape_posix_double_quoted(mcp_entry_posix);
        let invoke_prefix = if is_native_mcp_command(mcp_entry_posix) {
            format!("\"{escaped}\"")
        } else {
            format!("node \"{escaped}\"")
        };
        tool_bullets.push(format!(
            "- **Subagent/CLI fallback**: `{invoke_prefix} --cli <{}> ...` (supports `--from-file`/`--file <json>`).",
            cli_subcmds.join("|")
        ));
    }

    let mut lines = vec![
        String::from("## Efficient Execution & `agy-fast` Routing (Compact)"),
        COMPACT_RULES_MARKER.to_string(),
        String::new(),
        String::from(
            "Every extra round-trip replays full context and adds latency. Minimize turns, batch same-kind work, and keep outputs compact.",
        ),
        String::new(),
        String::from("### 1. Parallelism & Output Discipline"),
        String::from(
            "- **Parallelize independent read-only ops**: Issue independent searches, reads, and checks in the same turn; combine fragmented shell probes into one compound or inline heredoc command (no temporary write-then-run scripts).",
        ),
        String::from(
            "- **Avoid stdout spills & redundant turns**: Print counts, key lines, or failure summaries (`git status --short && git diff --stat` over full `git diff`). Read `Full output saved:` spill paths on demand. Finish immediately once final checks pass.",
        ),
        String::new(),
        String::from("### 2. `agy-fast` vs Native Tools (8800B UTF-8 cap)"),
        String::from(
            "Always pass absolute `cwd` when `roots/list` is unavailable, and avoid parallel calls to the same `agy-fast` tool in one turn:",
        ),
    ];
    lines.extend(tool_bullets);
    lines.push(String::new());
    lines.join("\n")
}

pub fn render_generic_rules_template(
    selected_tools: Option<&[String]>,
    mcp_entry_posix: &str,
    rules_profile: &str,
) -> String {
    if rules::parse_rules_profile_value(rules_profile) == Some("compact") {
        return render_compact_generic_rules_template(selected_tools, mcp_entry_posix);
    }
    let enabled: HashSet<&str> = match selected_tools {
        Some(list) => list.iter().map(String::as_str).collect(),
        None => EXPECTED_MCP_TOOLS.iter().copied().collect(),
    };
    let mut rows: Vec<&str> = Vec::new();
    if enabled.contains("quick_outline") {
        rows.push("| Map symbol/section line ranges in unknown-length or large files (>800 lines, or >=3 files to explore; prefer 5–8 medium/large, more for small/`skeleton`, max 40) | `quick_outline` | `mode: \"skeleton\"` before ranged reads; avoid blind whole-file dumps |");
    }
    if enabled.contains("read_slices") {
        rows.push("| Read multiple <=120-line symbol ranges across files in one call | `read_slices` | Inline cap <=8.8 KB UTF-8 |");
    }
    if enabled.contains("batch_search") {
        rows.push("| Run >=2 text/regex/symbol/related/glob/fuzzy/read-only git queries (even across repos) | `batch_search` | `pattern` required; `enclosing: true` over high `contextLines` (0..20) |");
    }
    if enabled.contains("apply_edits") {
        rows.push("| Apply >=2 non-contiguous hunks, multi-file edits, or edit + inline `verify` | `apply_edits` | `create` XOR `hunks`; omit bounds on unique blocks |");
    }
    if enabled.contains("run_checks") {
        rows.push("| Run >=2 independent tests, builds, lints, or pass/fail checks concurrently | `run_checks` | Default `compact`; parallel native shell for stdout probes; shared 150s budget |");
    }

    let mut bullets: Vec<String> = vec![String::from(
        "- **Pass explicit `cwd` when `roots/list` is unavailable**: Provide an absolute workspace `cwd` on tool calls when running in hosts without MCP `roots/list` (or pass explicit full absolute target paths).",
    )];
    if enabled.contains("quick_outline") {
        bullets.push(String::from(
            "- **Outline before reading**: For unknown-length or large (>800-line) files (or >=3 files to explore), run `quick_outline` (`mode: \"skeleton\"` for signatures/APIs without bodies; prefer 5–8 medium/large, max 40) or `batch_search` first before reading ranges—never fire blind whole-file read fan-outs.",
        ));
    }
    if enabled.contains("read_slices") {
        bullets.push(String::from(
            "- **Use `read_slices` for targeted small ranges**: Prefer `lineRanges: ['path:start-end,s2-e2']` (or `symbols: ['path::sym1,Cls.m']`) for <=150 total lines (max 30 symbols/slices/lineRanges; outlines prefer 5–8 medium/large, max 40); for larger reads, use native ranged file reads instead of bulk-slicing >150 lines (8.8 KB inline cap).",
        ));
    }
    if enabled.contains("batch_search") {
        bullets.push(String::from(
            "- **Batch searches & respect schema bounds**: Pack multiple queries into one `batch_search` using per-query `path` (`symbol` for def-first lookup, `related` for imports/tests/co-change, `enclosing: true` over high `contextLines`); `pattern` is always required (e.g., `\"*\"` for `glob`), glob uses `*`/`{a,b}` (no `|`), `contextLines` is `0..20`, and for large `git diff`/`git show` run `--stat` or path-scoped diffs first.",
        ));
    }
    if enabled.contains("apply_edits") {
        bullets.push(String::from(
            "- **Safe multi-file edits**: Never call `apply_edits` in read-only plan modes; writes stay inside `cwd` by default (`AGY_FAST_ALLOW_OUTSIDE_CWD=1` to opt out). Use `create` XOR `hunks` per entry; omit `startLine`/`endLine` on unique code blocks (unique drifts `<=50` lines auto-recover); pass `bestEffort: true` when touching >=3 files so one mismatch does not roll back valid edits, pass `diff: true` for compact `+-2`-line diffs when helpful, and keep inline `verify` commands fast (<=45s; `verifyTimeoutSec` max `150`s).",
        ));
    }
    if enabled.contains("run_checks") {
        bullets.push(String::from(
            "- **Use `run_checks` for >=2 pass/fail checks**: Keep single lightweight commands and multi-command full-stdout probes in the native shell (or use `run_checks` when 1 command emits >10 KB noisy logs); default to `outputMode: \"compact\"` (use `\"full\"` only for exit-0 warnings), use `failFast: true` when you want to stop on the first failure, and stay within the shared `150`s MCP budget.",
        ));
    }
    if enabled.contains("batch_search")
        || enabled.contains("apply_edits")
        || enabled.contains("run_checks")
    {
        bullets.push(String::from(
            "- **Inspect saved spill files on demand**: When a truncated output ends with `Full output saved: <path>`, inspect the saved file via targeted ranged reads or `batch_search`.",
        ));
    }
    let cli_subcmds = cli_subcommands_for(&enabled);
    if !cli_subcmds.is_empty() {
        let mut cli_notes = Vec::new();
        if enabled.contains("batch_search") {
            cli_notes.push("put per-query modifiers before each query");
        }
        cli_notes.push("supports `--from-file`/`--file <json>` for JSON payloads");
        let escaped = escape_posix_double_quoted(mcp_entry_posix);
        let invoke_prefix = if is_native_mcp_command(mcp_entry_posix) {
            format!("\"{escaped}\"")
        } else {
            format!("node \"{escaped}\"")
        };
        bullets.push(format!(
            "- **CLI fallback for subagents/scripts**: Invoke `{invoke_prefix} --cli <{}> ...` ({}).",
            cli_subcmds.join("|"),
            cli_notes.join("; ")
        ));
    }

    let mut lines = vec![
        String::from("# agy-fast Tool Routing Rules"),
        String::new(),
        String::from(
            "Batch independent operations into one `agy-fast` MCP call whenever possible (output hard-capped at <=8.8 KB UTF-8):",
        ),
        String::new(),
        String::from("| Task | Preferred Tool | Notes |"),
        String::from("| :--- | :--- | :--- |"),
    ];
    for row in rows {
        lines.push(row.to_string());
    }
    lines.push(String::new());
    lines.push(String::from("## Guidelines"));
    lines.push(String::new());
    lines.extend(bullets);
    lines.push(String::new());
    lines.join("\n")
}

pub fn extract_configured_mcp_tools(
    installed_mcp_cfg: Option<&Map<String, Value>>,
) -> ExtractedMcpTools {
    let Some(fast) = installed_mcp_cfg
        .and_then(|c| c.get("mcpServers"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("fast"))
        .and_then(Value::as_object)
    else {
        return ExtractedMcpTools::default();
    };
    let mcp_raw_args: Vec<String> = fast
        .get("args")
        .and_then(Value::as_array)
        .map(|args| {
            args.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut raw_tools: Option<String> = None;
    if let Some(args) = fast.get("args").and_then(Value::as_array) {
        let mut i = 0usize;
        while i < args.len() {
            if let Some(a) = args.get(i).and_then(Value::as_str) {
                if a == "--tools"
                    && let Some(next) = args.get(i + 1).and_then(Value::as_str)
                {
                    raw_tools = Some(next.to_string());
                    i += 1;
                } else if let Some(rest) = a.strip_prefix("--tools=") {
                    raw_tools = Some(rest.to_string());
                }
            }
            i += 1;
        }
    }
    if raw_tools.is_none()
        && let Some(env_val) = fast
            .get("env")
            .and_then(Value::as_object)
            .and_then(|e| e.get("AGY_FAST_TOOLS"))
            .and_then(Value::as_str)
    {
        raw_tools = Some(env_val.to_string());
    }
    let Some(raw) = raw_tools.filter(|s| !s.trim().is_empty()) else {
        return ExtractedMcpTools {
            configured_tools: None,
            mcp_server_args: Vec::new(),
            mcp_raw_args,
        };
    };
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for part in raw.split(',').map(str::trim) {
        if EXPECTED_MCP_TOOLS.contains(&part) && seen.insert(part) {
            unique.push(part.to_string());
        }
    }
    if unique.is_empty() {
        return ExtractedMcpTools {
            configured_tools: None,
            mcp_server_args: Vec::new(),
            mcp_raw_args,
        };
    }
    let joined = unique.join(",");
    ExtractedMcpTools {
        configured_tools: Some(unique),
        mcp_server_args: vec![String::from("--tools"), joined],
        mcp_raw_args,
    }
}

pub fn infer_tool_profile_from_list(tool_list: Option<&[String]>) -> &'static str {
    let Some(list) = tool_list.filter(|l| !l.is_empty()) else {
        return "full";
    };
    let mut sorted: Vec<&str> = list.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.dedup();
    for profile in ["full", "readonly", "minimal"] {
        let mut preset: Vec<&str> = tool_profile_tools_or_default(profile).to_vec();
        preset.sort_unstable();
        if sorted == preset {
            return profile;
        }
    }
    "custom"
}

pub fn same_tool_set(a: &[String], b: &[&str]) -> bool {
    let mut sa: Vec<&str> = a.iter().map(String::as_str).collect();
    let mut sb: Vec<&str> = b.to_vec();
    sa.sort_unstable();
    sa.dedup();
    sb.sort_unstable();
    sb.dedup();
    sa == sb
}

/// Apply `toolLoading`, `toolProfile`, and optional command to `mcp_config.json`, preserving unrelated keys.
pub fn apply_tool_loading_to_copied_plugin_dir(
    plugin_dir: &Path,
    mode: &str,
    profile: &str,
    command: Option<&str>,
) -> Result<ApplyResult, String> {
    if let Some(reason) = config::copied_plugin_skip_reason(plugin_dir) {
        return Ok(ApplyResult {
            applied: false,
            reason: Some(reason),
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
    let is_native_install =
        is_native_rust_plugin_install(plugin_dir) || is_native_mcp_command(&existing_cmd);

    let effective_profile = config::parse_tool_profile_value(profile).unwrap_or("full");
    let enabled_tools = tool_profile_tools_or_default(effective_profile);

    let is_legacy_node_cmd = existing_cmd == "node"
        || Path::new(&existing_cmd)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("node") || n.eq_ignore_ascii_case("node.exe"));
    let is_legacy_entry_arg = |s: &str| {
        Path::new(s)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mjs"))
            || s.ends_with("/mcp-server.js")
            || s.ends_with("\\mcp-server.js")
    };
    let has_unrecognized_positional_args = |args: &[Value]| -> bool {
        let mut idx = 0usize;
        while idx < args.len() {
            if let Some(s) = args.get(idx).and_then(Value::as_str) {
                if s == "--tools" || s == "--schema-compat" {
                    idx += 2;
                    continue;
                }
                if !s.starts_with('-') && !is_legacy_entry_arg(s) {
                    return true;
                }
            }
            idx += 1;
        }
        false
    };

    let mut migrated_native_args: Option<Vec<Value>> = None;
    let mut cleaned_args_empty = fast
        .get("args")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    let mut keep_legacy_node = false;
    if let Some(args) = fast.get("args").and_then(Value::as_array) {
        let mut cleaned: Vec<Value> = Vec::with_capacity(args.len() + 2);
        let mut i = 0usize;
        while i < args.len() {
            if let Some(item) = args.get(i) {
                if item.as_str() == Some("--tools") {
                    if i + 1 < args.len() {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                if item.as_str().is_some_and(|s| s.starts_with("--tools=")) {
                    i += 1;
                    continue;
                }
                cleaned.push(item.clone());
            }
            i += 1;
        }
        if effective_profile != "full" {
            cleaned.push(Value::String(String::from("--tools")));
            cleaned.push(Value::String(enabled_tools.join(",")));
        }
        if is_legacy_node_cmd && is_native_install {
            if has_unrecognized_positional_args(&cleaned) {
                keep_legacy_node = true;
            } else {
                let stripped: Vec<Value> = cleaned
                    .iter()
                    .filter(|a| !a.as_str().is_some_and(is_legacy_entry_arg))
                    .cloned()
                    .collect();
                migrated_native_args = Some(stripped);
            }
        }
        cleaned_args_empty = cleaned.is_empty();
        fast.insert(String::from("args"), Value::Array(cleaned));
    }

    let has_unexpanded_plugin_var =
        existing_cmd.contains("${PLUGIN_ROOT}") || existing_cmd.contains("${PLUGIN_DATA}");
    let concrete_native_cmd = bundle::render_installed_native_mcp_command(plugin_dir);
    let mut switched_to_native = false;

    if let Some(cmd) = command.map(str::trim).filter(|s| !s.is_empty()) {
        if (cmd == "node" && (is_native_install || cleaned_args_empty))
            || (is_native_install && !is_native_mcp_command(cmd))
        {
            if !keep_legacy_node
                && (!is_native_mcp_command(&existing_cmd) || has_unexpanded_plugin_var)
            {
                fast.insert(String::from("command"), Value::String(concrete_native_cmd));
                switched_to_native = true;
            }
        } else {
            fast.insert(String::from("command"), Value::String(cmd.to_string()));
        }
    } else if !keep_legacy_node
        && ((is_native_install
            && (existing_cmd.is_empty()
                || is_legacy_node_cmd
                || existing_cmd == NATIVE_MCP_COMMAND
                || has_unexpanded_plugin_var))
            || (existing_cmd == "node" && cleaned_args_empty))
    {
        fast.insert(String::from("command"), Value::String(concrete_native_cmd));
        switched_to_native = true;
    }
    if switched_to_native && let Some(stripped) = migrated_native_args {
        fast.insert(String::from("args"), Value::Array(stripped));
    }

    if mode == "lazy" {
        fast.shift_remove("tools");
    } else {
        let mut tools_map = Map::new();
        for tool in enabled_tools {
            tools_map.insert((*tool).to_string(), json!({ "eager": true }));
        }
        fast.insert(String::from("tools"), Value::Object(tools_map));
    }

    let serialized = serde_json::to_string_pretty(&Value::Object(cfg))
        .map_err(|e| format!("Failed to serialize mcp_config.json: {e}"))?;
    write_file_atomically(&mcp_path, &format!("{serialized}\n"), None)?;
    Ok(ApplyResult {
        applied: true,
        reason: None,
    })
}

pub fn extract_session_start_node_args(command: &str) -> Option<String> {
    let trimmed = command.trim();
    if let Some(caps) = BARE_NODE_RE.as_ref().and_then(|re| re.captures(trimmed)) {
        return caps.get(1).map(|m| m.as_str().to_string());
    }
    if let Some(caps) = WIN_CALL_RE.as_ref().and_then(|re| re.captures(trimmed)) {
        return caps.get(1).map(|m| m.as_str().to_string());
    }
    if let Some(marker_idx) = trimmed.find(POSIX_HOOK_TAIL_MARKER)
        && trimmed.ends_with(POSIX_HOOK_END_SUFFIX)
    {
        let start = marker_idx + POSIX_HOOK_TAIL_MARKER.len();
        let end = trimmed.len().saturating_sub(POSIX_HOOK_END_SUFFIX.len());
        if end > start {
            return trimmed.get(start..end).map(str::to_string);
        }
    }
    None
}

pub fn extract_pinned_hook_node_path(command: &str) -> Option<String> {
    let trimmed = command.trim();
    if let Some(caps) = WIN_PINNED_RE.as_ref().and_then(|re| re.captures(trimmed)) {
        return caps.get(1).map(|m| m.as_str().to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("N='")
        && let Some(end_idx) = rest.find("'; [ -f \"$N\" ]")
        && end_idx > 0
    {
        return rest.get(..end_idx).map(|s| s.replace("'\\''", "'"));
    }
    None
}

pub fn render_session_start_hook_command(
    node_args: &str,
    node_command: &str,
) -> Result<String, String> {
    if node_command == "node" {
        return Ok(format!("node {node_args}"));
    }
    if has_control_chars(node_command) {
        return Err(format!(
            "Unsafe control character in Node executable path: {node_command}"
        ));
    }
    if cfg!(windows) {
        if node_command.contains('"') {
            return Err(format!(
                "Unsafe quote character in Windows Node executable path: {node_command}"
            ));
        }
        return Ok(format!("call \"{node_command}\" {node_args}"));
    }
    let quoted = format!("'{}'", escape_posix_single_quoted(node_command));
    Ok(format!(
        "N={quoted}; [ -f \"$N\" ] && [ -x \"$N\" ] || {{ N=''; for c in \"$(command -v node 2>/dev/null || true)\" /opt/homebrew/bin/node /usr/local/bin/node /home/linuxbrew/.linuxbrew/bin/node /opt/local/bin/node /usr/bin/node \"${{HOME:+$HOME/.local/bin/node}}\" \"${{HOME:+$HOME/.volta/bin/node}}\" \"${{HOME:+$HOME/.local/share/fnm/aliases/default/bin/node}}\" \"${{HOME:+$HOME/.nvm/current/bin/node}}\" \"${{ANTIGRAVITY_NODE_PATH:-}}\" \"${{HOME:+$HOME/Library/Application Support/Antigravity/bin/agy-node}}\"; do [ -n \"$c\" ] && [ -f \"$c\" ] && [ -x \"$c\" ] && N=\"$c\" && break; done; :; }}; [ -n \"$N\" ] && exec \"$N\" {node_args}{POSIX_HOOK_END_SUFFIX}"
    ))
}

/// Update `hooks.json` `SessionStart` hook commands while preserving unrelated keys.
pub fn apply_command_to_copied_hooks(
    plugin_dir: &Path,
    command: &str,
) -> Result<ApplyResult, String> {
    let trimmed_cmd = command.trim();
    if trimmed_cmd.is_empty() {
        return Ok(ApplyResult {
            applied: false,
            reason: Some("no-node-command"),
        });
    }
    if let Some(reason) = config::copied_plugin_skip_reason(plugin_dir) {
        return Ok(ApplyResult {
            applied: false,
            reason: Some(reason),
        });
    }
    if is_native_rust_plugin_install(plugin_dir) || is_native_mcp_command(trimmed_cmd) {
        return Ok(ApplyResult {
            applied: true,
            reason: None,
        });
    }
    let hooks_path = plugin_dir.join("hooks.json");
    let Some(mut cfg) = config::read_json_safe(&hooks_path) else {
        return Ok(ApplyResult {
            applied: false,
            reason: Some("invalid-hooks-config"),
        });
    };
    let Some(session_start) = cfg
        .get_mut("agy-fast-snapshot")
        .and_then(Value::as_object_mut)
        .and_then(|s| s.get_mut("SessionStart"))
        .and_then(Value::as_array_mut)
    else {
        return Ok(ApplyResult {
            applied: false,
            reason: Some("invalid-hooks-config"),
        });
    };
    if session_start.is_empty() {
        return Ok(ApplyResult {
            applied: false,
            reason: Some("invalid-hooks-config"),
        });
    }
    let mut changed = false;
    for entry in session_start {
        let Some(obj) = entry.as_object_mut() else {
            continue;
        };
        let Some(existing_cmd) = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let Some(node_args) = extract_session_start_node_args(&existing_cmd) else {
            continue;
        };
        let next_cmd = render_session_start_hook_command(&node_args, trimmed_cmd)?;
        if next_cmd != existing_cmd {
            obj.insert(String::from("command"), Value::String(next_cmd));
            changed = true;
        }
    }
    if !changed {
        return Ok(ApplyResult {
            applied: true,
            reason: None,
        });
    }
    let serialized = serde_json::to_string_pretty(&Value::Object(cfg))
        .map_err(|e| format!("Failed to serialize hooks.json: {e}"))?;
    write_file_atomically(&hooks_path, &format!("{serialized}\n"), None)?;
    Ok(ApplyResult {
        applied: true,
        reason: None,
    })
}

pub fn run_mcp_config(opts: &InstallerOptions) -> Result<(), String> {
    let host = if opts.mcp_host.is_empty() {
        "mcp-only"
    } else {
        opts.mcp_host.as_str()
    };
    if !opts.tool_profile.is_empty() && opts.mcp_tools_raw.is_some() {
        return Err(String::from(
            "Cannot combine --profile and --tools; specify one or the other.",
        ));
    }
    let tools = if opts.tool_profile.is_empty() {
        parse_mcp_config_tools(opts.mcp_tools_raw.as_deref())?
    } else if opts.tool_profile == "full" {
        None
    } else {
        tool_profile_tools(&opts.tool_profile)
            .map(|slice| slice.iter().map(|s| (*s).to_string()).collect())
    };

    if opts.print_rules && !opts.mcp_host.is_empty() && !opts.quiet {
        eprintln!(
            "Warning: --host '{}' is ignored when --rules is set.",
            opts.mcp_host
        );
    }
    let (posix, exists) = resolve_mcp_entry_posix(opts);
    if !exists && !opts.quiet {
        eprintln!(
            "Warning: MCP server entrypoint not found at {posix} (run 'install' or build first)."
        );
    }
    if opts.print_rules {
        let profile = if opts.rules_profile.is_empty() {
            "default"
        } else {
            opts.rules_profile.as_str()
        };
        print!(
            "{}",
            render_generic_rules_template(tools.as_deref(), &posix, profile)
        );
        return Ok(());
    }
    let snippet_cmd = if opts.node_path.is_empty() || opts.node_path == "auto" {
        if exists {
            posix.as_str()
        } else if host == "antigravity" {
            NATIVE_MCP_COMMAND
        } else {
            posix.as_str()
        }
    } else {
        opts.node_path.as_str()
    };
    print!(
        "{}",
        render_mcp_config_snippet(host, &posix, opts, tools.as_deref(), snippet_cmd)
    );
    Ok(())
}

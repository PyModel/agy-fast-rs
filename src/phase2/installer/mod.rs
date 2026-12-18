//! Pure-Rust port of `scripts/install.mjs` (zero dynamic `import()`, zero Node.js dependency).
//!
//! Preserves backward compatibility with `plugin.json`, `mcp_config.json`, `hooks.json`,
//! `config.json`, `rules/AGENTS.md`, `rules/AGENTS.local.md`, and `swarm-rules-state.json`
//! (`ADR-006`).

pub mod config;
pub mod doctor;
pub mod install;
pub mod mcp_config;
pub mod rules;

use std::fs::{self, Metadata, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::json;

use crate::utils::fs_utils::{expand_home, normalize_lexical, relative_path, resolve_path};

pub const PLUGIN_NAME: &str = "agy-fast";
pub const INSTALLER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const EXPECTED_MCP_TOOLS: &[&str] = &[
    "batch_search",
    "apply_edits",
    "read_slices",
    "quick_outline",
    "run_checks",
];

pub const TOOL_PROFILE_FULL: &[&str] = &[
    "batch_search",
    "apply_edits",
    "read_slices",
    "quick_outline",
    "run_checks",
];
pub const TOOL_PROFILE_READONLY: &[&str] = &["batch_search", "quick_outline", "read_slices"];
pub const TOOL_PROFILE_MINIMAL: &[&str] = &["batch_search", "apply_edits", "run_checks"];

pub const SUPPORTED_MCP_CONFIG_HOSTS: &[&str] = &["mcp-only", "json", "generic", "antigravity"];

pub const MAX_LOCAL_RULE_BYTES: u64 = 256 * 1024;
pub const SPILL_TTL_MS: u64 = 24 * 60 * 60 * 1000;
pub const SPILL_SCAN_MAX_ENTRIES: usize = 200;
pub const SPILL_CONFIG_MAX_BYTES: u64 = 64 * 1024;

pub const SWARM_RULES_START_MARKER: &str = "<!-- agy-fast:swarm-cli:start -->";
pub const SWARM_RULES_END_MARKER: &str = "<!-- agy-fast:swarm-cli:end -->";
pub const SWARM_RULES_EXCLUDE_START: &str = "# agy-fast:swarm-cli:start";
pub const SWARM_RULES_EXCLUDE_END: &str = "# agy-fast:swarm-cli:end";
pub const SWARM_RULES_STATE_FILENAME: &str = "swarm-rules-state.json";

pub const DEFAULT_REPO_URL: &str = "https://github.com/PyModel/agy-fast-rs.git";
pub const DEFAULT_CHECK_INTERVAL_HOURS: f64 = 4.0;
pub(crate) const MAX_CONFIG_FILE_BYTES: u64 = 1024 * 1024;
pub(crate) const NATIVE_BIN_NAME: &str = if cfg!(windows) {
    "agy-fast-mcp.exe"
} else {
    "agy-fast-mcp"
};
pub(crate) const NATIVE_MCP_COMMAND: &str = if cfg!(windows) {
    "${PLUGIN_ROOT}/bin/agy-fast-mcp.exe"
} else {
    "${PLUGIN_ROOT}/bin/agy-fast-mcp"
};

pub const ANTIGRAVITY_RULE_CAP_BYTES: u64 = 24_000;
pub const ANTIGRAVITY_RULE_NEAR_CAP_BYTES: u64 = 20_000;
pub const LOCAL_RULE_OVERHEAD_WARN_BYTES: u64 = 4096;
pub const LOCAL_RULE_OVERHEAD_WARN_TOKENS: usize = 1000;
pub const MAX_INSPECTED_LOCAL_RULE_FILES: usize = 32;

pub const VALID_LOCAL_RULE_TRIGGERS: &[&str] = &["always_on", "model_decision", "glob", "manual"];

pub const CONFIG_PREFERENCE_KEYS: &[&str] = &[
    "autoUpdate",
    "checkIntervalHours",
    "channel",
    "repoUrl",
    "editsFormat",
    "toolLoading",
    "toolProfile",
    "rulesProfile",
    "nodePath",
    "spill",
    "swarmRules",
];

pub const KNOWN_COMMANDS: &[&str] = &[
    "install",
    "update",
    "config",
    "mcp-config",
    "swarm-brief",
    "uninstall",
    "status",
    "doctor",
];

pub const RUNTIME_FILES: &[&str] = &[
    "plugin.json",
    "mcp_config.json",
    "hooks.json",
    "rules/AGENTS.md",
    "assets/logo.svg",
    "LICENSE",
    "README.md",
];

pub const OPTIONAL_DOC_FILES: &[&str] = &[
    "assets/logo-light.svg",
    "assets/logo-dark.svg",
    "CHANGELOG.md",
    "CONTRIBUTING.md",
    "SECURITY.md",
    "docs/CLI_AND_CONFIG.md",
];

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
static SEMVER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^v?(\d+)\.(\d+)\.(\d+)$").ok());
static SEMVER_EXTRACT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"v?(\d+\.\d+\.\d+)").ok());

/// Parsed command-line options for the installer CLI.
#[derive(Debug, Clone)]
pub struct InstallerOptions {
    pub command: String,
    pub target_dir: PathBuf,
    pub is_project: bool,
    pub is_custom_target: bool,
    pub use_link: bool,
    pub skip_enable: bool,
    pub skip_acp: bool,
    pub quiet: bool,
    pub json: bool,
    pub reset: bool,
    pub show_help: bool,
    pub show_version: bool,
    pub check_only: bool,
    pub prompt_update: bool,
    pub skip_version: String,
    pub force: bool,
    pub dry_run: bool,
    pub auto_update: String,
    pub interval_hours: Option<f64>,
    pub channel: String,
    pub repo_url: String,
    pub clear_repo_url: bool,
    pub edits_format: String,
    pub tool_loading: String,
    pub tool_profile: String,
    pub rules_profile: String,
    pub node_path: String,
    pub spill: Option<bool>,
    pub swarm_rules: Option<bool>,
    pub mcp_host: String,
    pub mcp_tools_raw: Option<String>,
    pub schema_compat: String,
    pub print_rules: bool,
    pub bin_shim: bool,
    pub bin_shim_dir: String,
}

impl Default for InstallerOptions {
    fn default() -> Self {
        Self {
            command: String::from("install"),
            target_dir: config::get_global_plugin_dir(),
            is_project: false,
            is_custom_target: false,
            use_link: false,
            skip_enable: false,
            skip_acp: false,
            quiet: false,
            json: false,
            reset: false,
            show_help: false,
            show_version: false,
            check_only: false,
            prompt_update: false,
            skip_version: String::new(),
            force: false,
            dry_run: false,
            auto_update: String::new(),
            interval_hours: None,
            channel: String::new(),
            repo_url: String::new(),
            clear_repo_url: false,
            edits_format: String::new(),
            tool_loading: String::new(),
            tool_profile: String::new(),
            rules_profile: String::new(),
            node_path: String::new(),
            spill: None,
            swarm_rules: None,
            mcp_host: String::new(),
            mcp_tools_raw: None,
            schema_compat: String::new(),
            print_rules: false,
            bin_shim: false,
            bin_shim_dir: String::new(),
        }
    }
}

#[must_use]
pub fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n'))
}

#[must_use]
pub fn tool_profile_tools(profile: &str) -> Option<&'static [&'static str]> {
    match profile {
        "full" => Some(TOOL_PROFILE_FULL),
        "readonly" => Some(TOOL_PROFILE_READONLY),
        "minimal" => Some(TOOL_PROFILE_MINIMAL),
        _ => None,
    }
}

#[must_use]
pub fn tool_profile_tools_or_default(profile: &str) -> &'static [&'static str] {
    tool_profile_tools(profile).unwrap_or(EXPECTED_MCP_TOOLS)
}

fn match_flag(arg: &str, flag_name: &str) -> bool {
    if arg == flag_name {
        return true;
    }
    arg.strip_prefix(flag_name)
        .is_some_and(|rest| rest.starts_with('='))
}

fn consume_flag_value(
    args: &[String],
    idx: usize,
    flag_name: &str,
    allow_empty: bool,
    missing_message: &str,
) -> Result<(String, usize), String> {
    let arg = args.get(idx).map_or("", String::as_str);
    let eq_value = arg
        .strip_prefix(flag_name)
        .and_then(|rest| rest.strip_prefix('='));
    let is_equals = eq_value.is_some();
    let (value_opt, next_idx) = match eq_value {
        Some(v) => (Some(v), idx),
        None => (args.get(idx + 1).map(String::as_str), idx + 1),
    };
    let err_msg = || {
        if missing_message.is_empty() {
            format!("Missing value after {flag_name}")
        } else {
            missing_message.to_string()
        }
    };
    let Some(value) = value_opt else {
        return Err(err_msg());
    };
    if !is_equals && value.starts_with('-') {
        return Err(err_msg());
    }
    if !allow_empty && value.trim().is_empty() {
        return Err(err_msg());
    }
    if has_control_chars(value) {
        return Err(format!(
            "Invalid control character in value for {flag_name}"
        ));
    }
    Ok((value.to_string(), next_idx))
}

fn parse_js_finite_number(trimmed: &str) -> Option<f64> {
    if trimmed.is_empty() {
        return None;
    }
    let parsed = trimmed.parse::<f64>().ok()?;
    if parsed.is_finite() {
        Some(parsed)
    } else {
        None
    }
}

/// Parse CLI arguments (excluding binary/script name) into [`InstallerOptions`].
pub fn parse_args(args: &[String]) -> Result<InstallerOptions, String> {
    let mut opts = InstallerOptions {
        target_dir: PathBuf::new(),
        ..InstallerOptions::default()
    };
    let mut project_dir = String::new();
    let mut target_dir_raw = String::new();
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0usize;
    while i < args.len() {
        let a = args.get(i).map_or("", String::as_str);
        if a == "-h" || a == "--help" {
            opts.show_help = true;
        } else if a == "-v" || a == "--version" {
            opts.show_version = true;
        } else if a == "--link" {
            opts.use_link = true;
        } else if a == "--no-enable" {
            opts.skip_enable = true;
        } else if a == "--no-acp" {
            opts.skip_acp = true;
        } else if a == "--quiet" || a == "-q" {
            opts.quiet = true;
        } else if a == "--json" {
            opts.json = true;
        } else if a == "--reset" {
            opts.reset = true;
        } else if a == "--check" {
            opts.check_only = true;
        } else if a == "--prompt" || a == "--interactive" || a == "-i" {
            opts.prompt_update = true;
        } else if a == "--force" {
            opts.force = true;
        } else if a == "--dry-run" {
            opts.dry_run = true;
        } else if a == "--rules" {
            opts.print_rules = true;
        } else if a == "--bin-shim" {
            opts.bin_shim = true;
        } else if match_flag(a, "--skip-version") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--skip-version",
                false,
                "Missing version after --skip-version (expected e.g. 0.3.0 or 'none' to clear)",
            )?;
            i = next_idx;
            let trimmed = value.trim();
            if trimmed.starts_with('-') {
                return Err(String::from(
                    "Missing version after --skip-version (expected e.g. 0.3.0 or 'none' to clear)",
                ));
            }
            opts.skip_version = trimmed.to_string();
        } else if match_flag(a, "--auto-update") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--auto-update",
                false,
                "Invalid value after --auto-update (expected: auto | notify | off)",
            )?;
            i = next_idx;
            let norm = value.trim().to_ascii_lowercase();
            if !matches!(norm.as_str(), "auto" | "notify" | "off") {
                return Err(String::from(
                    "Invalid value after --auto-update (expected: auto | notify | off)",
                ));
            }
            opts.auto_update = norm;
        } else if match_flag(a, "--interval") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--interval",
                false,
                "Invalid value after --interval (expected hours between 1 and 720)",
            )?;
            i = next_idx;
            let Some(parsed) = parse_js_finite_number(value.trim()) else {
                return Err(String::from(
                    "Invalid value after --interval (expected hours between 1 and 720)",
                ));
            };
            if !(1.0..=720.0).contains(&parsed) {
                return Err(String::from(
                    "Invalid value after --interval (expected hours between 1 and 720)",
                ));
            }
            opts.interval_hours = Some(parsed);
        } else if match_flag(a, "--channel") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--channel",
                false,
                "Invalid value after --channel (expected: release | main)",
            )?;
            i = next_idx;
            let norm = value.trim().to_ascii_lowercase();
            if !matches!(norm.as_str(), "release" | "main") {
                return Err(String::from(
                    "Invalid value after --channel (expected: release | main)",
                ));
            }
            opts.channel = norm;
        } else if match_flag(a, "--repo") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--repo",
                false,
                "Missing repository URL after --repo",
            )?;
            i = next_idx;
            let trimmed = value.trim();
            if matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "default" | "none" | "clear" | "reset"
            ) {
                opts.repo_url.clear();
                opts.clear_repo_url = true;
            } else {
                if !config::is_valid_repo_url_format(trimmed) {
                    return Err(format!(
                        "Invalid repository URL after --repo: {value} (expected https://..., ssh://..., git@host:..., file://..., or local path)"
                    ));
                }
                opts.repo_url = trimmed.to_string();
                opts.clear_repo_url = false;
            }
        } else if match_flag(a, "--edits-format") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--edits-format",
                false,
                "Invalid value after --edits-format (expected: auto | array | string)",
            )?;
            i = next_idx;
            let norm = value.trim().to_ascii_lowercase();
            if !matches!(norm.as_str(), "auto" | "array" | "string") {
                return Err(String::from(
                    "Invalid value after --edits-format (expected: auto | array | string)",
                ));
            }
            opts.edits_format = norm;
        } else if match_flag(a, "--tool-loading") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--tool-loading",
                false,
                "Invalid value after --tool-loading (expected: eager | lazy)",
            )?;
            i = next_idx;
            let norm = value.trim().to_ascii_lowercase();
            if !matches!(norm.as_str(), "eager" | "lazy") {
                return Err(String::from(
                    "Invalid value after --tool-loading (expected: eager | lazy)",
                ));
            }
            opts.tool_loading = norm;
        } else if match_flag(a, "--profile") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--profile",
                false,
                "Invalid value after --profile (expected: full | readonly | minimal)",
            )?;
            i = next_idx;
            let norm = value.trim().to_ascii_lowercase();
            if tool_profile_tools(&norm).is_none() {
                return Err(format!(
                    "Invalid value after --profile '{value}' (expected: full | readonly | minimal)"
                ));
            }
            opts.tool_profile = norm;
        } else if match_flag(a, "--rules-profile") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--rules-profile",
                false,
                "Invalid value after --rules-profile (expected: default | compact)",
            )?;
            i = next_idx;
            let Some(norm) = rules::parse_rules_profile_value(&value) else {
                return Err(format!(
                    "Invalid value after --rules-profile '{value}' (expected: default | compact)"
                ));
            };
            opts.rules_profile = norm.to_string();
        } else if match_flag(a, "--node-path") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--node-path",
                false,
                "Missing value after --node-path (expected: auto | node | /path/to/node)",
            )?;
            i = next_idx;
            let trimmed = value.trim();
            let lower = trimmed.to_ascii_lowercase();
            if lower == "auto" {
                opts.node_path = String::from("auto");
            } else if lower == "node" || lower == "bare" {
                opts.node_path = String::from("node");
            } else {
                if trimmed.starts_with('-') {
                    return Err(format!(
                        "Invalid value after --node-path '{value}' (expected: auto | node | /path/to/node)"
                    ));
                }
                let expanded = expand_home(trimmed);
                let resolved = if expanded.is_absolute() {
                    normalize_lexical(&expanded)
                } else {
                    resolve_path(&expanded.to_string_lossy(), None)
                };
                opts.node_path = resolved.to_string_lossy().into_owned();
            }
        } else if match_flag(a, "--spill") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--spill",
                false,
                "Missing value after --spill (expected: on | off | true | false | 1 | 0)",
            )?;
            i = next_idx;
            let Some(parsed) = config::parse_spill_flag_value(&value) else {
                return Err(format!(
                    "Invalid value after --spill '{value}' (expected: on | off | true | false | 1 | 0)"
                ));
            };
            opts.spill = Some(parsed);
        } else if match_flag(a, "--swarm-rules") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--swarm-rules",
                false,
                "Missing value after --swarm-rules (expected: on | off | true | false | 1 | 0)",
            )?;
            i = next_idx;
            let Some(parsed) = config::parse_swarm_rules_flag_value(&value) else {
                return Err(format!(
                    "Invalid value after --swarm-rules '{value}' (expected: on | off | true | false | 1 | 0)"
                ));
            };
            opts.swarm_rules = Some(parsed);
        } else if match_flag(a, "--host") {
            let missing = format!(
                "Missing value after --host (expected: {})",
                SUPPORTED_MCP_CONFIG_HOSTS.join(" | ")
            );
            let (value, next_idx) = consume_flag_value(args, i, "--host", false, &missing)?;
            i = next_idx;
            let norm = value.trim().to_ascii_lowercase();
            if !SUPPORTED_MCP_CONFIG_HOSTS.contains(&norm.as_str()) {
                return Err(format!(
                    "Invalid value after --host '{value}' (expected: {})",
                    SUPPORTED_MCP_CONFIG_HOSTS.join(" | ")
                ));
            }
            opts.mcp_host = norm;
        } else if match_flag(a, "--tools") {
            let missing = format!(
                "Missing value after --tools (valid tools: {})",
                EXPECTED_MCP_TOOLS.join(", ")
            );
            let (value, next_idx) = consume_flag_value(args, i, "--tools", true, &missing)?;
            i = next_idx;
            opts.mcp_tools_raw = Some(value);
        } else if match_flag(a, "--schema-compat") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--schema-compat",
                false,
                "Missing value after --schema-compat (expected: standard | minimal)",
            )?;
            i = next_idx;
            let norm = value.trim().to_ascii_lowercase();
            if !matches!(norm.as_str(), "standard" | "minimal") {
                return Err(format!(
                    "Invalid value after --schema-compat '{value}' (expected: standard | minimal)"
                ));
            }
            opts.schema_compat = norm;
        } else if match_flag(a, "--bin-shim-dir") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--bin-shim-dir",
                false,
                "Missing directory path after --bin-shim-dir",
            )?;
            i = next_idx;
            let resolved = resolve_path(value.trim(), None);
            opts.bin_shim_dir = resolved.to_string_lossy().into_owned();
            opts.bin_shim = true;
        } else if match_flag(a, "--target") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--target",
                false,
                "Missing directory path after --target",
            )?;
            i = next_idx;
            target_dir_raw = resolve_path(&value, None).to_string_lossy().into_owned();
        } else if match_flag(a, "--dir") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--dir",
                false,
                "Missing directory path after --dir",
            )?;
            i = next_idx;
            target_dir_raw = resolve_path(&value, None).to_string_lossy().into_owned();
        } else if a == "--project" {
            if let Some(next) = args.get(i + 1)
                && !next.starts_with('-')
            {
                if next.trim().is_empty() {
                    return Err(String::from("Missing directory path after --project"));
                }
                if has_control_chars(next) {
                    return Err(String::from(
                        "Invalid control character in value for --project",
                    ));
                }
                project_dir = resolve_path(next, None).to_string_lossy().into_owned();
                i += 1;
            } else {
                project_dir = std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .to_string_lossy()
                    .into_owned();
            }
        } else if a.starts_with("--project=") {
            let (value, _) = consume_flag_value(
                args,
                i,
                "--project",
                false,
                "Missing directory path after --project",
            )?;
            project_dir = resolve_path(&value, None).to_string_lossy().into_owned();
        } else if !a.starts_with('-') {
            positional.push(a.to_string());
        } else {
            return Err(format!("Unknown option: {a}"));
        }
        i += 1;
    }

    if let Some(extra) = positional.get(1) {
        return Err(format!(
            "Unexpected extra argument: '{extra}'. Run with --help for usage."
        ));
    }
    if let Some(cmd) = positional.first() {
        opts.command.clone_from(cmd);
    }

    opts.is_custom_target = !target_dir_raw.is_empty();
    opts.is_project = !project_dir.is_empty();
    opts.target_dir = if !target_dir_raw.is_empty() {
        PathBuf::from(target_dir_raw)
    } else if !project_dir.is_empty() {
        PathBuf::from(project_dir)
            .join(".agents")
            .join("plugins")
            .join(PLUGIN_NAME)
    } else {
        config::get_global_plugin_dir()
    };

    Ok(opts)
}

/// Validate cross-command flags and incompatible option combinations.
pub fn validate_command_options(opts: &InstallerOptions) -> Result<(), String> {
    if !KNOWN_COMMANDS.contains(&opts.command.as_str()) {
        return Err(format!(
            "Unknown command: {}. Run with --help for usage.",
            opts.command
        ));
    }

    let cmd = opts.command.as_str();
    let is_mcp_cfg_flag = !opts.mcp_host.is_empty()
        || !opts.schema_compat.is_empty()
        || opts.print_rules
        || (opts.mcp_tools_raw.is_some() && cmd != "swarm-brief");
    if cmd != "mcp-config" && is_mcp_cfg_flag {
        return Err(String::from(
            "--host, --tools, --schema-compat, and --rules are only supported with the 'mcp-config' command (swarm-brief also accepts --tools).",
        ));
    }

    let mut update_only_flags = Vec::new();
    if opts.check_only {
        update_only_flags.push("--check");
    }
    if opts.prompt_update {
        update_only_flags.push("--prompt");
    }
    if !opts.skip_version.is_empty() {
        update_only_flags.push("--skip-version");
    }
    if opts.force && cmd != "install" {
        update_only_flags.push("--force");
    }
    if !update_only_flags.is_empty() && cmd != "update" {
        let verb = if update_only_flags.len() == 1 {
            "is"
        } else {
            "are"
        };
        return Err(format!(
            "{} {verb} only supported with the 'update' command.",
            update_only_flags.join(", ")
        ));
    }
    if cmd == "update" {
        if opts.prompt_update && opts.check_only {
            return Err(String::from("--prompt cannot be combined with --check."));
        }
        if !opts.skip_version.is_empty() && (opts.check_only || opts.prompt_update || opts.force) {
            return Err(String::from(
                "--skip-version cannot be combined with --check, --prompt, or --force.",
            ));
        }
    }

    if opts.dry_run && !matches!(cmd, "install" | "update" | "uninstall") {
        return Err(String::from(
            "--dry-run is only supported with 'install', 'update', or 'uninstall'.",
        ));
    }

    if opts.reset && cmd != "config" {
        return Err(String::from(
            "--reset is only supported with the 'config' command.",
        ));
    }

    let mut config_mutation_flags = Vec::new();
    if !opts.auto_update.is_empty() {
        config_mutation_flags.push("--auto-update");
    }
    if opts.interval_hours.is_some() {
        config_mutation_flags.push("--interval");
    }
    if !opts.channel.is_empty() {
        config_mutation_flags.push("--channel");
    }
    if !opts.repo_url.is_empty() || opts.clear_repo_url {
        config_mutation_flags.push("--repo");
    }
    if !opts.edits_format.is_empty() {
        config_mutation_flags.push("--edits-format");
    }
    if opts.spill.is_some() {
        config_mutation_flags.push("--spill");
    }
    if opts.swarm_rules.is_some() {
        config_mutation_flags.push("--swarm-rules");
    }

    if !config_mutation_flags.is_empty() && !matches!(cmd, "install" | "update" | "config") {
        let verb = if config_mutation_flags.len() == 1 {
            "is"
        } else {
            "are"
        };
        return Err(format!(
            "{} {verb} only supported with 'install', 'update', or 'config'.",
            config_mutation_flags.join(", ")
        ));
    }
    if !opts.tool_loading.is_empty()
        && !matches!(cmd, "install" | "update" | "config" | "mcp-config")
    {
        return Err(String::from(
            "--tool-loading is only supported with 'install', 'update', 'config', or 'mcp-config'.",
        ));
    }
    if !opts.tool_profile.is_empty()
        && !matches!(
            cmd,
            "install" | "update" | "config" | "mcp-config" | "swarm-brief"
        )
    {
        return Err(String::from(
            "--profile is only supported with 'install', 'update', 'config', 'mcp-config', or 'swarm-brief'.",
        ));
    }
    if !opts.rules_profile.is_empty()
        && !matches!(cmd, "install" | "update" | "config" | "mcp-config")
    {
        return Err(String::from(
            "--rules-profile is only supported with 'install', 'update', 'config', or 'mcp-config'.",
        ));
    }
    if cmd == "mcp-config" && !opts.rules_profile.is_empty() && !opts.print_rules {
        return Err(String::from(
            "--rules-profile with 'mcp-config' requires --rules.",
        ));
    }
    if !opts.node_path.is_empty() && !matches!(cmd, "install" | "update" | "config" | "mcp-config")
    {
        return Err(String::from(
            "--node-path is only supported with 'install', 'update', 'config', or 'mcp-config'.",
        ));
    }
    if !opts.tool_profile.is_empty() && opts.mcp_tools_raw.is_some() {
        return Err(String::from(
            "Cannot combine --profile and --tools; specify one or the other.",
        ));
    }
    if opts.reset
        && (!config_mutation_flags.is_empty()
            || !opts.tool_loading.is_empty()
            || !opts.tool_profile.is_empty()
            || !opts.rules_profile.is_empty()
            || !opts.node_path.is_empty())
    {
        return Err(String::from(
            "--reset cannot be combined with config modification flags (--auto-update, --interval, --channel, --repo, --edits-format, --tool-loading, --profile, --rules-profile, --node-path, --spill, --swarm-rules).",
        ));
    }
    if !opts.node_path.is_empty() && opts.node_path != "auto" && opts.node_path != "node" {
        let p = Path::new(&opts.node_path);
        if !is_executable_file(p) {
            return Err(format!(
                "Invalid value after --node-path '{}': executable file not found.",
                opts.node_path
            ));
        }
    }

    if opts.use_link && cmd != "install" {
        return Err(String::from(
            "--link is only supported with the 'install' command.",
        ));
    }
    if opts.skip_enable && cmd != "install" && cmd != "uninstall" {
        return Err(String::from(
            "--no-enable is only supported with the 'install' or 'uninstall' commands.",
        ));
    }
    if opts.skip_acp
        && !matches!(
            cmd,
            "install" | "update" | "config" | "uninstall" | "status" | "doctor"
        )
    {
        return Err(format!(
            "--no-acp is not supported with the '{cmd}' command."
        ));
    }
    if opts.json && !matches!(cmd, "doctor" | "status" | "config") {
        return Err(String::from(
            "--json is only supported with the 'doctor', 'status', or 'config' commands.",
        ));
    }
    if (opts.bin_shim || !opts.bin_shim_dir.is_empty())
        && !matches!(
            cmd,
            "install" | "update" | "status" | "doctor" | "uninstall"
        )
    {
        return Err(String::from(
            "--bin-shim and --bin-shim-dir are only supported with install, update, status, doctor, and uninstall.",
        ));
    }

    Ok(())
}

pub fn print_help() {
    println!(
        r"agy-fast installer (v{INSTALLER_VERSION})

Usage:
  agy-fast [command] [options]

Commands:
  install      Install agy-fast plugin (default)
  update       Check for and apply plugin updates
  config       View, persist, or reset preferences
  mcp-config   Print standard MCP JSON config snippet (or generic rules via --rules)
  swarm-brief  Print compact agy-fast --cli snippet for worker / Swarm briefs
  uninstall    Remove installed agy-fast plugin
  status       Check installation and run health checks
  doctor       Alias for status
  mcp          Start standalone MCP stdio server (forwards extra args)

Options (all value flags accept both '--flag value' and '--flag=value'):
  --project [dir]               Install/update <dir>/.agents/plugins/agy-fast
  --target, --dir <dir>         Use a custom plugin directory
  --link                        (install) Create a symlink to this repository (dev mode)
  --dry-run                     (install, update, uninstall) Print planned actions without modifying files
  --bin-shim                    (install, update) Expose agy-fast & agy-fast-mcp in a user PATH dir
  --bin-shim-dir <dir>          Install, inspect, or remove bin shims in <dir> (implies --bin-shim)
  --no-enable                   (install, uninstall) Skip running 'agy plugin enable/disable'
  --no-acp                      Skip syncing isolated T3 Code ACP / GEMINI_HOME profiles
  --check                       (update) Check for newer versions without applying
  --prompt, --interactive, -i   (update) Ask before updating ([y]es/[n]o/[s]kip)
  --skip-version <ver|none>     (update) Skip notifications/auto-updates for a version ('none' clears)
  --force                       (install, update) Re-apply even if already installed or on same version
  --auto-update notify|auto|off Configure background update mode (default notify)
  --interval <hours>            Configure background check interval in hours (default 4)
  --channel release|main        Configure update channel (default release)
  --repo <url|default>          Override git repository URL ('default'/'none'/'clear'/'reset' resets in config)
  --edits-format auto|array|string
                                Configure apply_edits.edits schema preference (default auto)
  --tool-loading eager|lazy     Configure MCP tool loading mode in mcp_config.json (default eager)
  --profile full|readonly|minimal
                                Configure enabled MCP tool preset (default full)
  --rules-profile default|compact
                                Configure always-on rules/AGENTS.md preset (default ~7.6 KB; compact ~2.5 KB)
  --node-path auto|node|<path>  Pin executable in copied configs (default auto)
  --spill on|off                Save >8.8 KB tool outputs to private spill cache (default on)
  --swarm-rules on|off          Inject compact Swarm worker CLI rules into workspace GEMINI.md on SessionStart
  --reset                       (config) Clear persisted preferences in config.json
  --json                        (doctor, status, config) Emit structured JSON output
  --host <target>               (mcp-config) Target JSON format: mcp-only | json | generic | antigravity
  --schema-compat standard|minimal
                                (mcp-config) Include --schema-compat=minimal in emitted args
  --tools <list>                (mcp-config/swarm-brief) Comma-separated tool subset for args, rules, or brief
  --rules                       (mcp-config) Print host-agnostic Markdown routing rules
  -v, --version                 Show installer version
  -h, --help                    Show this help"
    );
}

fn wants_json_error_fallback(args: &[String], parsed_json_mode: Option<bool>) -> bool {
    if let Some(flag) = parsed_json_mode {
        return flag;
    }
    if !args.iter().any(|a| a == "--json") {
        return false;
    }
    args.iter()
        .find(|a| KNOWN_COMMANDS.contains(&a.as_str()))
        .is_some_and(|c| matches!(c.as_str(), "doctor" | "status" | "config"))
}

fn dispatch_inner(args: &[String], parsed_json_mode: &mut Option<bool>) -> Result<u8, String> {
    if args.first().map(String::as_str) == Some("mcp") {
        return Err(String::from(
            "Invoke 'agy-fast-mcp' (or the standalone binary without the 'mcp' installer wrapper) to start the MCP stdio server.",
        ));
    }

    let opts = parse_args(args)?;
    if opts.show_help {
        print_help();
        return Ok(0);
    }
    if opts.show_version {
        println!("{INSTALLER_VERSION}");
        return Ok(0);
    }

    *parsed_json_mode =
        Some(opts.json && matches!(opts.command.as_str(), "doctor" | "status" | "config"));
    validate_command_options(&opts)?;

    match opts.command.as_str() {
        "install" => {
            install::run_install(&opts)?;
            Ok(0)
        }
        "update" => {
            install::run_update(&opts)?;
            Ok(0)
        }
        "config" => {
            config::run_config(&opts)?;
            Ok(0)
        }
        "mcp-config" => {
            mcp_config::run_mcp_config(&opts)?;
            Ok(0)
        }
        "swarm-brief" => {
            rules::run_swarm_brief(&opts)?;
            Ok(0)
        }
        "uninstall" => {
            install::run_uninstall(&opts)?;
            Ok(0)
        }
        "status" | "doctor" => {
            let check_isolated = !opts.is_project && !opts.is_custom_target && !opts.skip_acp;
            let doc_opts = doctor::DoctorOptions {
                check_isolated,
                allow_linked_isolated: false,
                check_storage: true,
                check_hygiene: true,
                workspace_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
                bin_shim_dir: opts.bin_shim_dir.clone(),
                check_bin_shims: true,
                skip_bin_shims: opts.is_project && opts.bin_shim_dir.is_empty(),
                json: opts.json,
            };
            let outcome = doctor::run_doctor(&opts.target_dir, opts.quiet, &doc_opts)?;
            Ok(u8::from(!outcome.ok))
        }
        other => Err(format!(
            "Unknown command: {other}. Run with --help for usage."
        )),
    }
}

/// Public entrypoint for the standalone `agy-fast` installer CLI.
#[must_use]
pub fn run_installer_cli(args: &[String]) -> u8 {
    let mut parsed_json_mode: Option<bool> = None;
    match dispatch_inner(args, &mut parsed_json_mode) {
        Ok(code) => code,
        Err(msg) => {
            if wants_json_error_fallback(args, parsed_json_mode)
                && let Ok(serialized) = serde_json::to_string_pretty(&json!({
                    "ok": false,
                    "error": msg,
                }))
            {
                println!("{serialized}");
            }
            eprintln!("Error: {msg}");
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Shared filesystem, path, and formatting helpers
// ---------------------------------------------------------------------------

#[must_use]
pub fn lstat_safe(p: &Path) -> Option<Metadata> {
    fs::symlink_metadata(p).ok()
}

#[must_use]
pub fn path_exists(p: &Path) -> bool {
    fs::metadata(p).is_ok()
}

#[must_use]
pub fn is_dir_safe(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_dir())
}

#[must_use]
pub fn is_owned_by_current_user(meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.uid() == rustix::process::getuid().as_raw()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

#[must_use]
pub fn is_safe_owned_entry(meta: &Metadata, kind: &str) -> bool {
    if meta.file_type().is_symlink() {
        return false;
    }
    let right_type = if kind == "dir" {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    right_type && is_owned_by_current_user(meta)
}

#[must_use]
pub fn to_compare_path(p: &Path) -> String {
    let resolved = resolve_path(&p.to_string_lossy(), None);
    let s = resolved.to_string_lossy();
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        s.to_lowercase()
    } else {
        s.into_owned()
    }
}

#[must_use]
pub fn canonicalize_existing_path(p: &Path) -> PathBuf {
    let resolved = resolve_path(&p.to_string_lossy(), None);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = resolved.clone();
    loop {
        match fs::canonicalize(&cur) {
            Ok(mut real) => {
                for seg in tail.into_iter().rev() {
                    real.push(seg);
                }
                return real;
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                let Some(parent) = cur.parent() else {
                    return resolved;
                };
                if parent == cur {
                    return resolved;
                }
                if let Some(name) = cur.file_name() {
                    tail.push(name.to_os_string());
                }
                cur = parent.to_path_buf();
            }
            Err(_) => return resolved,
        }
    }
}

#[must_use]
pub fn canonicalize_entry_compare_path(p: &Path) -> String {
    let resolved = resolve_path(&p.to_string_lossy(), None);
    if let Some(st) = lstat_safe(&resolved)
        && !st.file_type().is_symlink()
    {
        return to_compare_path(&canonicalize_existing_path(&resolved));
    }
    let Some(parent) = resolved.parent() else {
        return to_compare_path(&resolved);
    };
    if parent == resolved {
        return to_compare_path(&resolved);
    }
    let real_parent = canonicalize_existing_path(parent);
    match resolved.file_name() {
        Some(name) => to_compare_path(&real_parent.join(name)),
        None => to_compare_path(&real_parent),
    }
}

#[must_use]
pub fn is_strict_ancestor_path(ancestor: &str, descendant: &str) -> bool {
    let rel = relative_path(Path::new(ancestor), Path::new(descendant));
    if rel.as_os_str().is_empty() || rel.is_absolute() {
        return false;
    }
    !matches!(rel.components().next(), Some(Component::ParentDir))
}

#[must_use]
pub fn now_epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

pub fn write_file_atomically(
    file_path: &Path,
    content: &str,
    mode: Option<u32>,
) -> Result<(), String> {
    let dir = file_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base = file_path.file_name().map_or_else(
        || String::from("file"),
        |n| n.to_string_lossy().into_owned(),
    );
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(
        ".{base}.agy-tmp-{}-{}-{seq}",
        std::process::id(),
        now_epoch_ms()
    ));

    let write_res = (|| -> Result<(), String> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode.unwrap_or(0o644));
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut fh = opts
            .open(&tmp_path)
            .map_err(|e| format!("Failed to create temp file {}: {e}", tmp_path.display()))?;
        fh.write_all(content.as_bytes())
            .map_err(|e| format!("Failed to write temp file {}: {e}", tmp_path.display()))?;
        drop(fh);
        #[cfg(unix)]
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(m));
        }
        if let Err(rename_err) = fs::rename(&tmp_path, file_path) {
            let existing_stat = lstat_safe(file_path);
            if existing_stat
                .as_ref()
                .is_some_and(|st| st.file_type().is_symlink())
            {
                if let Err(unlink_err) = fs::remove_file(file_path)
                    && unlink_err.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(format!(
                        "Failed to unlink symlink {}: {unlink_err}",
                        file_path.display()
                    ));
                }
                if fs::rename(&tmp_path, file_path).is_ok() {
                    return Ok(());
                }
                let mut excl = OpenOptions::new();
                excl.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    excl.mode(mode.unwrap_or(0o644));
                }
                let mut fh = excl
                    .open(file_path)
                    .map_err(|e| format!("Failed to write {}: {e}", file_path.display()))?;
                fh.write_all(content.as_bytes())
                    .map_err(|e| format!("Failed to write {}: {e}", file_path.display()))?;
                return Ok(());
            }
            if cfg!(windows) && existing_stat.as_ref().is_some_and(Metadata::is_file) {
                fs::copy(&tmp_path, file_path).map_err(|e| {
                    format!(
                        "Failed to copy {} to {}: {e}",
                        tmp_path.display(),
                        file_path.display()
                    )
                })?;
                return Ok(());
            }
            return Err(format!(
                "Failed to replace {}: {rename_err}",
                file_path.display()
            ));
        }
        Ok(())
    })();

    let _ = fs::remove_file(&tmp_path);
    write_res
}

#[must_use]
pub fn format_byte_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "display formatting for byte sizes"
    )]
    let bf = bytes as f64;
    if bytes < 1024 * 1024 {
        format!("{:.1} KB", bf / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bf / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bf / (1024.0 * 1024.0 * 1024.0))
    }
}

pub fn compare_semver_simple(a: &str, b: &str) -> Option<i8> {
    let re = SEMVER_RE.as_ref()?;
    let ca = re.captures(a.trim())?;
    let cb = re.captures(b.trim())?;
    for idx in 1..=3 {
        let na = ca.get(idx)?.as_str().parse::<u64>().ok()?;
        let nb = cb.get(idx)?.as_str().parse::<u64>().ok()?;
        if na != nb {
            return Some(if na > nb { 1 } else { -1 });
        }
    }
    Some(0)
}

pub fn extract_semver_from_label(raw: &str) -> Option<String> {
    let re = SEMVER_EXTRACT_RE.as_ref()?;
    let caps = re.captures(raw)?;
    Some(caps.get(1)?.as_str().to_string())
}

#[must_use]
pub fn escape_posix_single_quoted(s: &str) -> String {
    s.replace('\'', "'\\''")
}

#[must_use]
pub fn escape_posix_double_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '"' | '\\' | '$' | '`') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub(crate) fn native_binary_path(plugin_dir: &Path) -> PathBuf {
    plugin_dir.join("bin").join(NATIVE_BIN_NAME)
}

pub(crate) fn is_native_mcp_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }
    let file_name = trimmed
        .rsplit(['/', '\\'])
        .next()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    matches!(
        file_name.as_str(),
        "agy-fast-mcp" | "agy-fast-mcp.exe" | "agy-fast" | "agy-fast.exe"
    )
}

pub(crate) fn read_file_nofollow_bounded_string(
    path: &Path,
    max_bytes: u64,
    require_current_user: bool,
) -> std::io::Result<String> {
    let bytes = crate::utils::fs_utils::read_regular_file_nofollow_bounded(
        path,
        max_bytes,
        require_current_user,
    )?;
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[must_use]
pub fn is_executable_file(file_path: &Path) -> bool {
    let Ok(meta) = fs::metadata(file_path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

#[must_use]
pub fn has_command(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Resolve the source plugin root directory for `install` / `update` / `mcp-config`.
#[must_use]
pub fn resolve_source_repo_root() -> PathBuf {
    for var in ["PLUGIN_ROOT", "AGY_PLUGIN_ROOT"] {
        if let Ok(raw) = std::env::var(var) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !has_control_chars(trimmed) {
                let cand = resolve_path(trimmed, None);
                if cand.join("plugin.json").is_file() {
                    return cand;
                }
            }
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Ok(real_exe) = fs::canonicalize(&exe)
    {
        let mut cur = real_exe.parent();
        for _ in 0..5 {
            let Some(dir) = cur else { break };
            if dir.join("plugin.json").is_file() && dir.join("mcp_config.json").is_file() {
                return dir.to_path_buf();
            }
            cur = dir.parent();
        }
    }
    if let Ok(cwd) = std::env::current_dir()
        && cwd.join("plugin.json").is_file()
    {
        return cwd;
    }
    config::resolve_plugin_root()
}

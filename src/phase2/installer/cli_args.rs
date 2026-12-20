//! Command-line option parsing, cross-flag validation, and help text for the
//! `agy-fast` installer CLI.

use std::path::{Path, PathBuf};

use super::{
    EXPECTED_MCP_TOOLS, INSTALLER_VERSION, KNOWN_COMMANDS, PLUGIN_NAME, SUPPORTED_MCP_CONFIG_HOSTS,
    config, is_executable_file, rules, tool_profile_tools,
};
use crate::utils::fs_utils::{expand_home, normalize_lexical, resolve_path};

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
    pub telemetry: Option<bool>,
    pub mcp_host: String,
    pub mcp_tools_raw: Option<String>,
    pub schema_compat: String,
    pub print_rules: bool,
    pub bin_shim: bool,
    pub bin_shim_dir: String,
    pub tune: bool,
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
            telemetry: None,
            mcp_host: String::new(),
            mcp_tools_raw: None,
            schema_compat: String::new(),
            print_rules: false,
            bin_shim: false,
            bin_shim_dir: String::new(),
            tune: false,
        }
    }
}

#[must_use]
pub fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n'))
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
        } else if a == "--tune" {
            opts.tune = true;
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
        } else if match_flag(a, "--telemetry") {
            let (value, next_idx) = consume_flag_value(
                args,
                i,
                "--telemetry",
                false,
                "Missing value after --telemetry (expected: on | off | true | false | 1 | 0)",
            )?;
            i = next_idx;
            let Some(parsed) = crate::utils::telemetry::parse_telemetry_flag_str(&value) else {
                return Err(format!(
                    "Invalid value after --telemetry '{value}' (expected: on | off | true | false | 1 | 0)"
                ));
            };
            opts.telemetry = Some(parsed);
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
                && !(positional.is_empty() && KNOWN_COMMANDS.contains(&next.as_str()))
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

    if !project_dir.is_empty() && !target_dir_raw.is_empty() {
        return Err(String::from(
            "Cannot combine --project with --target or --dir; specify one or the other.",
        ));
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
    if opts.is_project && opts.is_custom_target {
        return Err(String::from(
            "Cannot combine --project with --target or --dir; specify one or the other.",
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
    if opts.telemetry.is_some() {
        config_mutation_flags.push("--telemetry");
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
            "--reset cannot be combined with config modification flags (--auto-update, --interval, --channel, --repo, --edits-format, --tool-loading, --profile, --rules-profile, --node-path, --spill, --swarm-rules, --telemetry).",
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
    if opts.tune && !matches!(cmd, "doctor" | "status") {
        return Err(String::from(
            "--tune is only supported with the 'doctor' or 'status' commands.",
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
  agy-fast-mcp [server-options]   Start standalone MCP stdio server

Commands:
  install      Install agy-fast plugin (default)
  update       Check for and apply plugin updates
  config       View, persist, or reset preferences
  mcp-config   Print standard MCP JSON config snippet (or generic rules via --rules)
  swarm-brief  Print compact agy-fast --cli snippet for worker / Swarm briefs
  uninstall    Remove installed agy-fast plugin
  status       Check installation and run health checks
  doctor       Alias for status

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
                                Configure always-on rules/AGENTS.md preset (default ~3.9 KB; compact ~2.7 KB)
  --node-path auto|node|<path>  Pin executable in copied configs (default auto)
  --spill on|off                Save >8.8 KB tool outputs to private spill cache (default on)
  --swarm-rules on|off          Inject compact Swarm worker CLI rules into workspace GEMINI.md on SessionStart
  --telemetry on|off            Record local-only speed, token savings, and error telemetry (default on)
  --reset                       (config) Clear persisted preferences in config.json
  --json                        (doctor, status, config) Emit structured JSON output
  --tune                        (doctor, status) Include local tuning recommendations
  --host <target>               (mcp-config) Target JSON format: mcp-only | json | generic | antigravity
  --schema-compat standard|minimal
                                (mcp-config) Include --schema-compat=minimal in emitted args
  --tools <list>                (mcp-config/swarm-brief) Comma-separated tool subset for args, rules, or brief
  --rules                       (mcp-config) Print host-agnostic Markdown routing rules
  -v, --version                 Show installer version
  -h, --help                    Show this help"
    );
}

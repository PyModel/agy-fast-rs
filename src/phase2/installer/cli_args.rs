//! Command-line option parsing, cross-flag validation, and help text for the `agy-fast` CLI.

use std::path::PathBuf;

use super::{INSTALLER_VERSION, KNOWN_COMMANDS, PLUGIN_NAME, config, rules, tool_profile_tools};
use crate::utils::fs_utils::resolve_path;

/// Parsed command-line options for the installer CLI.
#[derive(Debug, Clone, Default)]
pub struct InstallerOptions {
    pub command: String,
    pub target_dir: PathBuf,
    pub is_project: bool,
    pub is_custom_target: bool,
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
    pub spill: Option<bool>,
    pub swarm_rules: Option<bool>,
    pub telemetry: Option<bool>,
    pub bin_shim: bool,
    pub bin_shim_dir: String,
    pub tune: bool,
}

#[must_use]
pub fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n'))
}

fn take_val(
    args: &[String],
    i: &mut usize,
    flag: &str,
    eq: Option<&str>,
    missing_msg: &str,
) -> Result<String, String> {
    let val_opt = if let Some(v) = eq {
        Some(v)
    } else {
        *i += 1;
        args.get(*i).map(String::as_str)
    };
    let err = || {
        if missing_msg.is_empty() {
            format!("Missing value after {flag}")
        } else {
            missing_msg.into()
        }
    };
    let val = val_opt.ok_or_else(err)?;
    if (eq.is_none() && val.starts_with('-')) || val.trim().is_empty() {
        return Err(err());
    }
    if has_control_chars(val) {
        return Err(format!("Invalid control character in value for {flag}"));
    }
    Ok(val.into())
}

fn take_enum(
    args: &[String],
    i: &mut usize,
    flag: &str,
    eq: Option<&str>,
    allowed: &[&str],
) -> Result<String, String> {
    let label = allowed.join(" | ");
    let val = take_val(
        args,
        i,
        flag,
        eq,
        &format!("Invalid value after {flag} (expected: {label})"),
    )?;
    let norm = val.trim().to_ascii_lowercase();
    allowed
        .contains(&norm.as_str())
        .then_some(norm)
        .ok_or_else(|| format!("Invalid value after {flag} '{val}' (expected: {label})"))
}

fn take_bool(
    args: &[String],
    i: &mut usize,
    flag: &str,
    eq: Option<&str>,
    parse: fn(&str) -> Option<bool>,
) -> Result<bool, String> {
    let exp = "on | off | true | false | 1 | 0";
    let val = take_val(
        args,
        i,
        flag,
        eq,
        &format!("Missing value after {flag} (expected: {exp})"),
    )?;
    parse(&val).ok_or_else(|| format!("Invalid value after {flag} '{val}' (expected: {exp})"))
}

fn take_dir(
    args: &[String],
    i: &mut usize,
    flag: &str,
    eq: Option<&str>,
) -> Result<String, String> {
    let val = take_val(
        args,
        i,
        flag,
        eq,
        &format!("Missing directory path after {flag}"),
    )?;
    Ok(resolve_path(val.trim(), None)
        .to_string_lossy()
        .into_owned())
}

/// Parse CLI arguments (excluding binary name) into [`InstallerOptions`].
pub fn parse_args(args: &[String]) -> Result<InstallerOptions, String> {
    let mut opts = InstallerOptions {
        command: "install".into(),
        ..InstallerOptions::default()
    };
    let (mut project_dir, mut target_raw, mut positional) =
        (String::new(), String::new(), Vec::new());

    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        let (flag, eq) = a.split_once('=').map_or((a, None), |(f, v)| (f, Some(v)));
        match flag {
            "-h" | "--help" if eq.is_none() => opts.show_help = true,
            "-v" | "--version" if eq.is_none() => opts.show_version = true,
            "--no-enable" if eq.is_none() => opts.skip_enable = true,
            "--no-acp" if eq.is_none() => opts.skip_acp = true,
            "--quiet" | "-q" if eq.is_none() => opts.quiet = true,
            "--json" if eq.is_none() => opts.json = true,
            "--reset" if eq.is_none() => opts.reset = true,
            "--check" if eq.is_none() => opts.check_only = true,
            "--prompt" | "--interactive" | "-i" if eq.is_none() => opts.prompt_update = true,
            "--force" if eq.is_none() => opts.force = true,
            "--dry-run" if eq.is_none() => opts.dry_run = true,
            "--bin-shim" if eq.is_none() => opts.bin_shim = true,
            "--tune" if eq.is_none() => opts.tune = true,
            "--skip-version" => {
                let msg =
                    "Missing version after --skip-version (expected e.g. 0.3.0 or 'none' to clear)";
                let val = take_val(args, &mut i, flag, eq, msg)?;
                if val.trim().starts_with('-') {
                    return Err(msg.into());
                }
                opts.skip_version = val.trim().into();
            }
            "--auto-update" => {
                opts.auto_update = take_enum(args, &mut i, flag, eq, &["auto", "notify", "off"])?;
            }
            "--interval" => {
                let msg = "Invalid value after --interval (expected hours between 1 and 720)";
                let val = take_val(args, &mut i, flag, eq, msg)?;
                opts.interval_hours = Some(
                    val.trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite() && (1.0..=720.0).contains(v))
                        .ok_or_else(|| msg.to_string())?,
                );
            }
            "--channel" => {
                opts.channel = take_enum(args, &mut i, flag, eq, &["release", "main"])?;
            }
            "--repo" => {
                let val = take_val(
                    args,
                    &mut i,
                    flag,
                    eq,
                    "Missing repository URL after --repo",
                )?;
                let t = val.trim();
                if matches!(
                    t.to_ascii_lowercase().as_str(),
                    "default" | "none" | "clear" | "reset"
                ) {
                    opts.repo_url.clear();
                    opts.clear_repo_url = true;
                } else if config::is_valid_repo_url_format(t) {
                    opts.repo_url = t.into();
                    opts.clear_repo_url = false;
                } else {
                    return Err(format!(
                        "Invalid repository URL after --repo: {val} (expected https://..., ssh://..., git@host:..., file://..., or local path)"
                    ));
                }
            }
            "--edits-format" => {
                opts.edits_format =
                    take_enum(args, &mut i, flag, eq, &["auto", "array", "string"])?;
            }
            "--tool-loading" => {
                opts.tool_loading = take_enum(args, &mut i, flag, eq, &["eager", "lazy"])?;
            }
            "--profile" => {
                opts.tool_profile =
                    take_enum(args, &mut i, flag, eq, &["full", "readonly", "minimal"])?;
                debug_assert!(tool_profile_tools(&opts.tool_profile).is_some());
            }
            "--rules-profile" => {
                let val = take_val(
                    args,
                    &mut i,
                    flag,
                    eq,
                    "Invalid value after --rules-profile (expected: default | compact)",
                )?;
                opts.rules_profile = rules::parse_rules_profile_value(&val)
                    .ok_or_else(|| {
                        format!(
                            "Invalid value after --rules-profile '{val}' (expected: default | compact)"
                        )
                    })?
                    .into();
            }
            "--spill" => {
                opts.spill = Some(take_bool(
                    args,
                    &mut i,
                    flag,
                    eq,
                    config::parse_spill_flag_value,
                )?);
            }
            "--swarm-rules" => {
                opts.swarm_rules = Some(take_bool(
                    args,
                    &mut i,
                    flag,
                    eq,
                    config::parse_swarm_rules_flag_value,
                )?);
            }
            "--telemetry" => {
                opts.telemetry = Some(take_bool(
                    args,
                    &mut i,
                    flag,
                    eq,
                    crate::utils::telemetry::parse_telemetry_flag_str,
                )?);
            }
            "--bin-shim-dir" => {
                opts.bin_shim_dir = take_dir(args, &mut i, flag, eq)?;
                opts.bin_shim = true;
            }
            "--target" | "--dir" => target_raw = take_dir(args, &mut i, flag, eq)?,
            "--project" if eq.is_some() => project_dir = take_dir(args, &mut i, flag, eq)?,
            "--project" => {
                if let Some(next) = args.get(i + 1)
                    && !next.starts_with('-')
                    && !(positional.is_empty() && KNOWN_COMMANDS.contains(&next.as_str()))
                {
                    if next.trim().is_empty() {
                        return Err("Missing directory path after --project".into());
                    }
                    if has_control_chars(next) {
                        return Err("Invalid control character in value for --project".into());
                    }
                    project_dir = resolve_path(next, None).to_string_lossy().into_owned();
                    i += 1;
                } else {
                    project_dir = std::env::current_dir()
                        .unwrap_or_else(|_| PathBuf::from("."))
                        .to_string_lossy()
                        .into_owned();
                }
            }
            _ if !a.starts_with('-') => positional.push(a.to_string()),
            _ => return Err(format!("Unknown option: {a}")),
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
    if !project_dir.is_empty() && !target_raw.is_empty() {
        return Err(
            "Cannot combine --project with --target or --dir; specify one or the other.".into(),
        );
    }
    opts.is_custom_target = !target_raw.is_empty();
    opts.is_project = !project_dir.is_empty();
    opts.target_dir = if !target_raw.is_empty() {
        PathBuf::from(target_raw)
    } else if !project_dir.is_empty() {
        PathBuf::from(project_dir)
            .join(".agents/plugins")
            .join(PLUGIN_NAME)
    } else {
        config::get_global_plugin_dir()
    };
    Ok(opts)
}

fn active_flags<'a>(pairs: &[(bool, &'a str)]) -> Vec<&'a str> {
    pairs
        .iter()
        .filter_map(|&(on, f)| on.then_some(f))
        .collect()
}

/// Validate cross-command flags and incompatible option combinations.
pub fn validate_command_options(opts: &InstallerOptions) -> Result<(), String> {
    let cmd = opts.command.as_str();
    if !KNOWN_COMMANDS.contains(&cmd) {
        return Err(format!(
            "Unknown command: {cmd}. Run with --help for usage."
        ));
    }
    let upd_only = active_flags(&[
        (opts.check_only, "--check"),
        (opts.prompt_update, "--prompt"),
        (!opts.skip_version.is_empty(), "--skip-version"),
        (opts.force && cmd != "install", "--force"),
    ]);
    if !upd_only.is_empty() && cmd != "update" {
        let verb = if upd_only.len() == 1 { "is" } else { "are" };
        return Err(format!(
            "{} {verb} only supported with the 'update' command.",
            upd_only.join(", ")
        ));
    }
    let cfg_flags = active_flags(&[
        (!opts.auto_update.is_empty(), "--auto-update"),
        (opts.interval_hours.is_some(), "--interval"),
        (!opts.channel.is_empty(), "--channel"),
        (!opts.repo_url.is_empty() || opts.clear_repo_url, "--repo"),
        (!opts.edits_format.is_empty(), "--edits-format"),
        (opts.spill.is_some(), "--spill"),
        (opts.swarm_rules.is_some(), "--swarm-rules"),
        (opts.telemetry.is_some(), "--telemetry"),
    ]);
    let is_cfg = matches!(cmd, "install" | "update" | "config");
    if !cfg_flags.is_empty() && !is_cfg {
        let verb = if cfg_flags.len() == 1 { "is" } else { "are" };
        return Err(format!(
            "{} {verb} only supported with 'install', 'update', or 'config'.",
            cfg_flags.join(", ")
        ));
    }
    let checks: &[(bool, &str)] = &[
        (
            opts.is_project && opts.is_custom_target,
            "Cannot combine --project with --target or --dir; specify one or the other.",
        ),
        (
            cmd == "update" && opts.prompt_update && opts.check_only,
            "--prompt cannot be combined with --check.",
        ),
        (
            cmd == "update"
                && !opts.skip_version.is_empty()
                && (opts.check_only || opts.prompt_update || opts.force),
            "--skip-version cannot be combined with --check, --prompt, or --force.",
        ),
        (
            opts.dry_run && !matches!(cmd, "install" | "update" | "uninstall"),
            "--dry-run is only supported with 'install', 'update', or 'uninstall'.",
        ),
        (
            opts.reset && cmd != "config",
            "--reset is only supported with the 'config' command.",
        ),
        (
            !opts.tool_loading.is_empty() && !is_cfg,
            "--tool-loading is only supported with 'install', 'update', or 'config'.",
        ),
        (
            !(opts.tool_profile.is_empty() || is_cfg || cmd == "swarm-brief"),
            "--profile is only supported with 'install', 'update', 'config', or 'swarm-brief'.",
        ),
        (
            !opts.rules_profile.is_empty() && !is_cfg,
            "--rules-profile is only supported with 'install', 'update', or 'config'.",
        ),
        (
            opts.reset
                && (!cfg_flags.is_empty()
                    || !opts.tool_loading.is_empty()
                    || !opts.tool_profile.is_empty()
                    || !opts.rules_profile.is_empty()),
            "--reset cannot be combined with config modification flags (--auto-update, --interval, --channel, --repo, --edits-format, --tool-loading, --profile, --rules-profile, --spill, --swarm-rules, --telemetry).",
        ),
        (
            opts.skip_enable && !matches!(cmd, "install" | "uninstall"),
            "--no-enable is only supported with the 'install' or 'uninstall' commands.",
        ),
        (
            opts.skip_acp
                && !matches!(
                    cmd,
                    "install" | "update" | "config" | "uninstall" | "status" | "doctor"
                ),
            "--no-acp is not supported with this command.",
        ),
        (
            opts.json && !matches!(cmd, "doctor" | "status" | "config"),
            "--json is only supported with the 'doctor', 'status', or 'config' commands.",
        ),
        (
            opts.tune && !matches!(cmd, "doctor" | "status"),
            "--tune is only supported with the 'doctor' or 'status' commands.",
        ),
        (
            (opts.bin_shim || !opts.bin_shim_dir.is_empty())
                && !matches!(
                    cmd,
                    "install" | "update" | "status" | "doctor" | "uninstall"
                ),
            "--bin-shim and --bin-shim-dir are only supported with install, update, status, doctor, and uninstall.",
        ),
    ];
    for &(bad, msg) in checks {
        if bad {
            return Err(msg.into());
        }
    }
    Ok(())
}

pub fn print_help() {
    println!(
        "agy-fast installer (v{INSTALLER_VERSION})\n\n\
         Usage:\n  agy-fast [command] [options]\n  agy-fast-mcp [server-options]   Start standalone MCP stdio server\n\n\
         Commands:\n  install | update | config | swarm-brief | uninstall | status | doctor\n\n\
         Options (value flags accept '--flag value' and '--flag=value'):\n\
           --project [dir]               Install/update <dir>/.agents/plugins/agy-fast\n\
           --target, --dir <dir>         Use a custom plugin directory\n\
           --dry-run                     (install, update, uninstall) Preview without modifying files\n\
           --bin-shim [--bin-shim-dir D] Expose agy-fast & agy-fast-mcp shims on PATH\n\
           --no-enable                   (install, uninstall) Skip agy plugin enable/disable\n\
           --no-acp                      Skip isolated T3 Code ACP / GEMINI_HOME profiles\n\
           --check | --prompt (-i)       (update) Check only, or prompt before applying\n\
           --skip-version <ver|none>     (update) Skip a release version ('none' clears)\n\
           --force                       (install, update) Re-apply even if already installed\n\
           --auto-update notify|auto|off Background update mode (default notify)\n\
           --interval <hours>            Check interval in hours (1-720, default 4)\n\
           --channel release|main        Update channel (default release)\n\
           --repo <url|default>          Override update repository URL\n\
           --edits-format auto|array|string\n\
           --tool-loading eager|lazy     MCP tool loading mode (default eager)\n\
           --profile full|readonly|minimal\n\
           --rules-profile default|compact\n\
           --spill on|off | --swarm-rules on|off | --telemetry on|off\n\
           --reset                       (config) Reset persisted config.json preferences\n\
           --json | --tune               (doctor, status, config) JSON output / tuning advice\n\
           -v, --version | -h, --help    Show version or help"
    );
}

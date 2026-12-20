use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::utils::fs_utils::resolve_path;

use super::apply::run_plugin_update;
use super::remote::validate_repo_url;
use super::state::{clear_skipped_version, skip_update_version};
use super::types::{EnvMap, UpdateChannel, UpdateRunOptions, UpdateRunStatus};
use super::{current_env, has_control_chars};

#[must_use]
pub fn spawn_background_update_check(plugin_dir: &Path, env: &EnvMap) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut cmd = Command::new(exe);
    cmd.arg("updater")
        .arg("--background")
        .arg("--plugin-dir")
        .arg(plugin_dir)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }

    cmd.spawn().is_ok()
}

// ---------------------------------------------------------------------------
// CLI entrypoint (port of src/updater.ts)
// ---------------------------------------------------------------------------

struct CliOptions {
    plugin_dir: PathBuf,
    background: bool,
    check_only: bool,
    force: bool,
    json: bool,
    help: bool,
    skip_version: Option<String>,
    clear_skip: bool,
    channel: Option<UpdateChannel>,
    repo_url: Option<String>,
}

fn match_flag(arg: &str, flag: &str) -> bool {
    arg == flag
        || arg
            .strip_prefix(flag)
            .is_some_and(|rest| rest.starts_with('='))
}

fn consume_flag_value(args: &[String], idx: usize, flag: &str) -> Result<(String, usize), String> {
    let arg = args.get(idx).map_or("", String::as_str);
    let eq_prefix = format!("{flag}=");
    let (is_equals, value, next_idx) = if let Some(rest) = arg.strip_prefix(&eq_prefix) {
        (true, Some(rest), idx)
    } else {
        (false, args.get(idx + 1).map(String::as_str), idx + 1)
    };
    let Some(val) = value else {
        return Err(format!("Missing value after {flag}"));
    };
    if val.trim().is_empty() || (!is_equals && val.starts_with('-')) {
        return Err(format!("Missing value after {flag}"));
    }
    if has_control_chars(val) {
        return Err(format!("Invalid control character in value for {flag}"));
    }
    Ok((val.to_string(), next_idx))
}

fn default_plugin_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        if parent.join("plugin.json").exists() {
            return parent.to_path_buf();
        }
        if let Some(grand) = parent.parent() {
            return grand.to_path_buf();
        }
        return parent.to_path_buf();
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn parse_cli_args(args: &[String]) -> Result<CliOptions, String> {
    let mut opts = CliOptions {
        plugin_dir: default_plugin_dir(),
        background: false,
        check_only: false,
        force: false,
        json: false,
        help: false,
        skip_version: None,
        clear_skip: false,
        channel: None,
        repo_url: None,
    };

    let mut i = 0usize;
    while i < args.len() {
        let a = args.get(i).map_or("", String::as_str);
        if a == "--help" || a == "-h" {
            opts.help = true;
        } else if a == "--background" {
            opts.background = true;
        } else if a == "--check" {
            opts.check_only = true;
        } else if a == "--force" {
            opts.force = true;
        } else if a == "--json" {
            opts.json = true;
        } else if a == "--clear-skip" {
            opts.clear_skip = true;
        } else if match_flag(a, "--skip-version") {
            let (value, next_idx) = consume_flag_value(args, i, "--skip-version")?;
            let trimmed = value.trim();
            if trimmed.starts_with('-') {
                return Err("Missing value after --skip-version".to_string());
            }
            opts.skip_version = Some(trimmed.to_string());
            i = next_idx;
        } else if match_flag(a, "--plugin-dir") {
            let (value, next_idx) = consume_flag_value(args, i, "--plugin-dir")?;
            opts.plugin_dir = resolve_path(&value, None);
            i = next_idx;
        } else if match_flag(a, "--channel") {
            let (value, next_idx) = consume_flag_value(args, i, "--channel")?;
            let Some(parsed) = UpdateChannel::from_str_opt(&value) else {
                return Err("Invalid --channel value (expected 'release' or 'main')".to_string());
            };
            opts.channel = Some(parsed);
            i = next_idx;
        } else if match_flag(a, "--repo") {
            let (value, next_idx) = consume_flag_value(args, i, "--repo")?;
            opts.repo_url = Some(validate_repo_url(&value)?);
            i = next_idx;
        } else {
            return Err(format!("Unknown updater option: {a}"));
        }
        i += 1;
    }

    Ok(opts)
}

fn print_updater_help() {
    let text = [
        "Usage: agy-fast updater [options]",
        "",
        "Options:",
        "  --check                    Check for available updates without installing",
        "  --force                    Bypass check interval / skipped version checks",
        "  --background               Run silently in background mode",
        "  --json                     Emit structured JSON result on stdout",
        "  --plugin-dir <dir>         Target installed plugin directory",
        "  --channel <release|main>   Override update channel for this run",
        "  --repo <url>               Override git repository URL for this run",
        "  --skip-version <semver>    Skip notifications for a specific release version",
        "  --clear-skip               Clear skipped version preference",
        "  -h, --help                 Show this help message",
        "",
    ]
    .join("\n");
    print!("{text}");
}

fn emit_cli_error(err_msg: &str, args: &[String]) -> u8 {
    if args.iter().any(|a| a == "--background") {
        return 0;
    }
    if args.iter().any(|a| a == "--json") {
        let payload = serde_json::json!({
            "status": "error",
            "message": err_msg,
            "error": err_msg,
        });
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            println!("{text}");
        }
    } else {
        eprintln!("Error: {err_msg}");
    }
    1
}

#[must_use]
pub fn run_updater_cli(args: &[String]) -> u8 {
    let opts = match parse_cli_args(args) {
        Ok(o) => o,
        Err(err) => return emit_cli_error(&err, args),
    };

    if opts.help {
        print_updater_help();
        return 0;
    }

    let env = current_env();

    if opts.clear_skip {
        if let Err(err) = clear_skipped_version(&env, Some(&opts.plugin_dir)) {
            return emit_cli_error(&err, args);
        }
        let message = "Cleared skipped agy-fast version preference.";
        if opts.json {
            let payload = serde_json::json!({
                "status": "cleared-skip",
                "message": message,
            });
            if let Ok(text) = serde_json::to_string_pretty(&payload) {
                println!("{text}");
            }
        } else {
            println!("{message}");
        }
        return 0;
    }

    if let Some(skip_ver) = &opts.skip_version {
        let skipped = match skip_update_version(skip_ver, &env, Some(&opts.plugin_dir)) {
            Ok(res) => res,
            Err(err) => return emit_cli_error(&err, args),
        };
        let message = format!(
            "Skipped agy-fast v{}. You will be notified again when a newer release is published.",
            skipped.version
        );
        if opts.json {
            let payload = serde_json::json!({
                "status": "skipped-version",
                "skippedVersion": skipped.version,
                "message": message,
            });
            if let Ok(text) = serde_json::to_string_pretty(&payload) {
                println!("{text}");
            }
        } else {
            println!("{message}");
        }
        return 0;
    }

    let result = run_plugin_update(&UpdateRunOptions {
        plugin_dir: opts.plugin_dir,
        background: opts.background,
        check_only: opts.check_only,
        force: opts.force,
        channel: opts.channel,
        repo_url: opts.repo_url,
        timeout_ms: None,
        env: Some(&env),
        http_client: None,
        checksums_text: None,
    });

    if opts.background {
        return 0;
    }

    if opts.json {
        if let Ok(text) = serde_json::to_string_pretty(&result) {
            println!("{text}");
        }
    } else {
        println!("{}", result.message);
    }

    u8::from(result.status == UpdateRunStatus::Error)
}

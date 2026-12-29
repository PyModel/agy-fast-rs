//! `status` and `doctor` subcommands: plugin layout, manifest, config, `agy` CLI,
//! bin shims, workspace shadow detection, telemetry health, and live MCP / `SessionStart` probes.

pub(crate) mod host_files;
mod trust;
mod versions;

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::super::updater;
pub use super::agy_cli::{
    IsolatedProfile, discover_isolated_plugin_dirs, inspect_isolated_plugin_dir,
};
pub use super::doctor_report::inspect_spill_cache;
use super::{
    DEFAULT_REPO_URL, EXPECTED_MCP_TOOLS, MAX_CONFIG_FILE_BYTES, PLUGIN_NAME, agy_cli,
    canonicalize_entry_compare_path, config, doctor_report, extract_semver_from_label,
    find_executable_on_path, has_command, hygiene, is_executable_file, lstat_safe, mcp_config,
    native_binary_path, now_epoch_ms, read_file_nofollow_bounded_string, rules, shims,
    tool_profile_tools_or_default,
};
use crate::phase2::telemetry::{
    SourceSummary, TelemetryFilter, TelemetrySummary, aggregate_events, merge_source_events,
    read_all_sources, summarize_sources,
};
use crate::utils::fs_utils::resolve_path;
use crate::utils::rules_profile::detect_installed_rules_profile;
use crate::utils::telemetry::{is_telemetry_enabled, resolve_telemetry_paths};

pub(crate) use host_files::{quoted_path, repair_command, scope_flag};
pub(crate) use trust::{
    compute_regular_file_sha256_hex, is_trusted_program, matches_running_exe,
    project_workspace_from_target, regular_file_len,
};
use trust::{
    is_safe_mcp_server_args, is_trusted_native_mcp_executable_with_allow,
    resolve_trusted_hook_executable,
};
use versions::VersionStatus;

const TELEMETRY_WINDOW_MS: u64 = 24 * 60 * 60 * 1_000;

#[derive(Debug, Clone, Default)]
pub struct DoctorOptions {
    pub check_isolated: bool,
    pub check_storage: bool,
    pub check_hygiene: bool,
    pub workspace_dir: PathBuf,
    pub project_dir: Option<PathBuf>,
    /// The user selected the plugin directory with `--target`.
    pub is_custom_target: bool,
    pub trusted_target_bin: Option<PathBuf>,
    pub trusted_target_sha256: Option<String>,
    pub bin_shim_dir: String,
    pub check_bin_shims: bool,
    pub skip_bin_shims: bool,
    pub json: bool,
    pub tune: bool,
    /// Counts a plugin or a server that is disabled on purpose as a problem. Without it, an
    /// install or update succeeds for a person who does not want to enable the plugin now.
    pub require_enabled: bool,
}

#[derive(Debug, Clone)]
pub struct DoctorOutcome {
    pub ok: bool,
    pub report: Map<String, Value>,
    /// The option that selects the checked install again.
    pub(crate) scope: String,
}

impl DoctorOutcome {
    /// The cause of a failed check in one line, for callers that print no report.
    #[must_use]
    pub fn failure_cause(&self) -> String {
        if let Some(error) = self.report.get("error").and_then(Value::as_str) {
            return error.to_owned();
        }
        let version = |key: &str| self.report.get("versions")?.get(key)?.as_str();
        if version("status") == Some(VersionStatus::StaleBinary.as_str()) {
            return format!(
                "the installed binary is older than this one; {}",
                version("remedy").unwrap_or_default()
            );
        }
        format!(
            "run 'agy-fast doctor{}' to see the failed check",
            self.scope
        )
    }
}

#[must_use]
pub fn inspect_telemetry_status(now_ms: u64) -> Value {
    inspect_telemetry_status_and_summary(now_ms, false).0
}

fn inspect_telemetry_status_and_summary(
    now_ms: u64,
    include_summary: bool,
) -> (Value, Option<TelemetrySummary>) {
    let enabled = is_telemetry_enabled(None);
    let paths = resolve_telemetry_paths(None);
    let window = TelemetryFilter {
        since_ms: Some(now_ms.saturating_sub(TELEMETRY_WINDOW_MS)),
        ..TelemetryFilter::default()
    };
    let stores = if enabled {
        read_all_sources()
    } else {
        Vec::new()
    };
    let sources = summarize_sources(&stores, &window);
    let mut merged = merge_source_events(&stores);
    merged.read_errors += usize::from(enabled && paths.is_none());
    let health = crate::phase2::telemetry::ReadHealth::new(&merged, &window);
    let summary = if include_summary && health.coverage.is_complete() && !merged.events.is_empty() {
        let agg = aggregate_events(&merged, &window);
        (agg.calls > 0 || !agg.by_tool.is_empty()).then_some(agg)
    } else {
        None
    };
    let sum = |f: fn(&SourceSummary) -> usize| {
        u64::try_from(sources.iter().map(f).sum::<usize>()).unwrap_or(u64::MAX)
    };
    let (calls, errs) = (sum(|s| s.calls), sum(|s| s.errors));
    #[expect(clippy::cast_precision_loss, reason = "bounded 24h error-rate ratio")]
    let rate = if calls == 0 {
        0.0
    } else {
        ((errs as f64 / calls as f64) * 10_000.0).round() / 10_000.0
    };
    let status = json!({
        "enabled": enabled, "dir": paths.as_ref().map(|p| p.telemetry_dir.to_string_lossy().into_owned()),
        "windowHours": 24, "readErrors": merged.read_errors,
        "coverage": if enabled { health.coverage.as_str() } else { "disabled" },
        "unsupportedLines": merged.unsupported_lines,
        "storageBytes": merged.total_bytes, "calls": calls, "recentErrors": errs, "errorRate": rate,
        "droppedEvents": health.dropped_events, "corruptLines": merged.corrupt_lines, "sources": sources,
    });
    (status, summary)
}

fn is_valid_host_override(raw: &str) -> bool {
    let lo = raw.to_ascii_lowercase();
    [
        "cli",
        "desktop",
        "app",
        "antigravity",
        "ide",
        "acp",
        "unknown",
    ]
    .iter()
    .any(|p| {
        lo == *p
            || lo
                .strip_prefix(p)
                .is_some_and(|r| r.starts_with(['@', '-', '/', ' ']))
    })
}

fn add_env_ov(mut val: Value, env_ov: &Map<String, Value>, pairs: &[(&str, &str)]) -> Value {
    if let Some(m) = val.as_object_mut() {
        for &(dst, src) in pairs {
            if let Some(v) = env_ov.get(src) {
                m.insert(dst.into(), v.clone());
            }
        }
    }
    val
}

/// A probe failure and the command that restores the files it ran.
fn with_repair(error: &str, repair: &str) -> String {
    format!(
        "{}; run '{repair}' to restore the installed files",
        error.trim_end_matches([':', ' '])
    )
}

fn emit_json(rep: &Map<String, Value>) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(&Value::Object(rep.clone()))
            .map_err(|e| format!("Failed to serialize doctor JSON: {e}"))?
    );
    Ok(())
}

pub fn run_doctor(
    target_dir: &Path,
    quiet: bool,
    opts: &DoctorOptions,
) -> Result<DoctorOutcome, String> {
    run_doctor_with_agy_probe(target_dir, quiet, opts, None)
}

pub(crate) fn run_doctor_with_agy_probe(
    target_dir: &Path,
    quiet: bool,
    opts: &DoctorOptions,
    pre_agy: Option<agy_cli::AgyProbe>,
) -> Result<DoctorOutcome, String> {
    let ws_dir = if opts.workspace_dir.as_os_str().is_empty() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        opts.workspace_dir.clone()
    };
    let (emit_j, print_t) = (opts.json, !quiet && !opts.json);
    let empty_path = std::env::var("PATH").unwrap_or_default().trim().is_empty();
    let rg_raw = config::env_trimmed("AGY_FAST_RG_PATH").unwrap_or_default();
    let explicit_rg = (!rg_raw.is_empty() && is_executable_file(Path::new(&rg_raw)))
        .then(|| resolve_path(&rg_raw, None));
    let need_rg = rg_raw.is_empty() && !empty_path;
    let target_str = target_dir.to_string_lossy().into_owned();
    let now_ms = u64::try_from(now_epoch_ms()).unwrap_or(u64::MAX);
    let probe_agy = |pre: Option<agy_cli::AgyProbe>| {
        pre.unwrap_or_else(|| {
            if empty_path {
                agy_cli::AgyProbe {
                    available: false,
                    version: None,
                }
            } else {
                agy_cli::probe_agy_cli()
            }
        })
    };

    let scope = host_files::scope_flag(target_dir, opts);
    let repair = host_files::repair_command(&scope);
    let finish_early = |installed: bool,
                        broken_link: bool,
                        not_dir: bool,
                        err: Option<String>,
                        text: String| {
        let agy = probe_agy(pre_agy.clone());
        let rep = json!({
            "ok": false, "runtime": Value::Null, "versions": versions::versions_json(VersionStatus::Unverified, None, None, &repair), "ripgrep": explicit_rg.is_some() || (need_rg && has_command("rg", &["--version"])),
            "agyCli": agy.available, "agyCliVersion": agy.version, "targetDir": target_str,
            "installed": installed, "brokenSymlink": broken_link, "notDirectory": not_dir,
            "error": err, "telemetry": inspect_telemetry_status(now_ms),
        }).as_object().cloned().unwrap_or_default();
        if emit_j {
            emit_json(&rep)?;
        } else if print_t {
            println!("{text}");
        }
        Ok(DoctorOutcome {
            ok: false,
            report: rep,
            scope: scope.clone(),
        })
    };

    let Some(lstat) = lstat_safe(target_dir) else {
        return finish_early(
            false,
            false,
            false,
            None,
            format!("agy-fast is not installed at: {target_str}"),
        );
    };
    let dst_meta = match fs::metadata(target_dir) {
        Ok(m) => m,
        Err(err) => {
            let is_link = lstat.file_type().is_symlink();
            let msg = if is_link {
                fs::read_link(target_dir).map_or_else(
                    |_| format!("Broken symlink at {target_str} ({err})"),
                    |l| format!("Broken symlink at {target_str} -> {} ({err})", l.display()),
                )
            } else {
                format!("Cannot access {target_str}: {err}")
            };
            return finish_early(
                true,
                is_link,
                false,
                Some(msg.clone()),
                format!(
                    "agy-fast installation is broken at: {target_str}\n  - Error       : {msg}"
                ),
            );
        }
    };
    if !dst_meta.is_dir() {
        let msg = format!("Plugin path is not a directory: {target_str}");
        return finish_early(
            true,
            false,
            true,
            Some(msg.clone()),
            format!("agy-fast installation is invalid at: {target_str}\n  - Error       : {msg}"),
        );
    }

    let files = host_files::HostFiles::read(target_dir, &repair);
    let (mcp_cfg, hooks_cfg, manifest) = (
        files.mcp.as_ref().ok(),
        files.hooks.as_ref().ok(),
        files.manifest.as_ref().ok(),
    );
    let mut problems: Vec<String> = files.manifest.as_ref().err().cloned().into_iter().collect();
    let mut warnings: Vec<String> = Vec::new();
    let upd_cfg = config::load_updater_config_map();
    let upd_state = config::read_json_safe(&config::get_updater_state_path(Some(target_dir)))
        .unwrap_or_default();

    let native_bin = native_binary_path(target_dir);
    let mcp_cmd = mcp_cfg
        .and_then(host_files::mcp_command)
        .unwrap_or_default()
        .to_string();
    let unexpanded = (mcp_cmd.contains("${PLUGIN_ROOT}") || mcp_cmd.contains("${PLUGIN_DATA}"))
        && !is_executable_file(Path::new(&mcp_cmd));
    let extracted = mcp_config::extract_configured_mcp_tools(mcp_cfg);
    let mut live_args: Vec<String> = extracted
        .mcp_raw_args
        .iter()
        .map(|a| a.replace("${PLUGIN_ROOT}", &target_str))
        .collect();
    if !extracted
        .mcp_raw_args
        .iter()
        .any(|a| a == "--tools" || a.starts_with("--tools="))
    {
        live_args.extend(extracted.mcp_server_args.iter().cloned());
    }
    let cfg_tools: Vec<String> = extracted
        .configured_tools
        .clone()
        .unwrap_or_else(|| EXPECTED_MCP_TOOLS.iter().map(|s| (*s).into()).collect());
    let inst_prof = mcp_config::infer_tool_profile_from_list(extracted.configured_tools.as_deref());
    let is_trusted = |c: &Path| {
        is_trusted_native_mcp_executable_with_allow(
            c,
            target_dir,
            opts.project_dir.as_deref(),
            opts.trusted_target_bin.as_deref(),
            opts.trusted_target_sha256.as_deref(),
        )
    };

    let mcp_plan: Result<PathBuf, String> = if let Err(problem) = &files.mcp {
        Err(problem.clone())
    } else if unexpanded {
        Err(format!(
            "mcp_config.json command '{mcp_cmd}' uses unexpanded ${{PLUGIN_ROOT}}/${{PLUGIN_DATA}} (not expanded by Antigravity in 'command'); run '{repair}' to heal."
        ))
    } else {
        // The host looks up a bare command on PATH only, never in the plugin directory.
        let bare = !mcp_cmd.contains(['/', '\\']);
        let cand = if bare {
            find_executable_on_path(&mcp_cmd).unwrap_or_else(|| PathBuf::from(&mcp_cmd))
        } else {
            PathBuf::from(&mcp_cmd)
        };
        if !is_executable_file(&cand) {
            Err(if bare {
                format!(
                    "mcp_config.json starts '{mcp_cmd}', which is not on PATH; run '{repair}' to pin the installed binary."
                )
            } else {
                format!(
                    "Configured MCP executable not found or not executable: {}; run '{repair}' to restore it.",
                    cand.display()
                )
            })
        } else if !is_trusted(&cand) {
            Err(format!(
                "Refusing to execute untrusted MCP command '{}' in read-only doctor; run '{repair}' to restore the managed native binary.",
                cand.display()
            ))
        } else if !is_safe_mcp_server_args(&live_args) {
            Err(format!(
                "Refusing to execute MCP server with untrusted args in read-only doctor; run '{repair}' to restore mcp_config.json."
            ))
        } else {
            Ok(cand)
        }
    };
    let hook_plan: Result<PathBuf, String> = match &files.hooks {
        Ok(hooks) => resolve_trusted_hook_executable(
            host_files::session_start_command(hooks).unwrap_or_default(),
            target_dir,
            &native_bin,
            &is_trusted,
            &repair,
        ),
        Err(problem) => Err(problem.clone()),
    };

    let (has_rg, agy_probe, agy_val_res, agy_query, mcp_res, hook_res) = std::thread::scope(|s| {
        let rg_h = need_rg.then(|| s.spawn(|| has_command("rg", &["--version"])));
        let agy_h = s.spawn(|| {
            let p = probe_agy(pre_agy);
            if !p.available {
                return (p, None, None);
            }
            (
                p,
                Some(agy_cli::validate_plugin_with_agy(target_dir)),
                Some(agy_cli::query_agy_plugin_status(PLUGIN_NAME)),
            )
        });
        let mcp_h = mcp_plan.as_ref().ok().map(|c| {
            let args = live_args.as_slice();
            s.spawn(move || agy_cli::verify_mcp_binary_live(c, args, Some(target_dir)))
        });
        let hook_r = hook_plan
            .as_ref()
            .ok()
            .map(|exe| agy_cli::verify_session_start_hook_live(exe, target_dir, &ws_dir));
        let mcp_r = mcp_h.map(|h| h.join().unwrap_or(Err("MCP probe thread panicked".into())));
        let (ap, av, aq) = agy_h.join().unwrap_or((
            agy_cli::AgyProbe {
                available: false,
                version: None,
            },
            None,
            None,
        ));
        (
            rg_h.and_then(|h| h.join().ok()).unwrap_or(false),
            ap,
            av,
            aq,
            mcp_r,
            hook_r,
        )
    });

    let (mut mcp_err, mut mcp_tools, mut edits_schema) = (None, Vec::new(), "unknown".to_string());
    let mut live_version = None;
    match (mcp_plan, mcp_res) {
        (Ok(_), Some(Ok(r))) => {
            (mcp_tools, edits_schema) = (r.tools, r.apply_edits_schema_type);
            live_version = r.server_version;
        }
        (Ok(_), Some(Err(e))) => mcp_err = Some(with_repair(&e, &repair)),
        (Err(e), _) => mcp_err = Some(e),
        _ => {}
    }
    let (mut hook_err, mut hook_bytes, mut hook_ms, mut hook_mode) = (None, 0usize, None, None);
    match (hook_plan, hook_res) {
        (Ok(_), Some(Ok((ms, b)))) => {
            hook_mode = Some("executable");
            hook_ms = Some(ms);
            hook_bytes = b;
        }
        (Ok(_), Some(Err(e))) => {
            hook_mode = Some("executable");
            hook_err = Some(with_repair(&e, &repair));
        }
        (Err(e), _) => hook_err = Some(e),
        _ => {}
    }

    let hook_limit = host_files::session_start_limit_ms(hooks_cfg);
    if let Some(ms) = hook_ms.filter(|&ms| ms > hook_limit) {
        warnings.push(format!(
            "The SessionStart hook took {ms} ms and Antigravity stops it after {hook_limit} ms, so a session that starts under this load gets no snapshot."
        ));
    }

    let agy_val = agy_val_res.as_ref().and_then(|r| r.verdict);
    if let Some(res) = agy_val_res.as_ref().filter(|r| r.verdict == Some(false))
        && problems.is_empty()
        && mcp_err.is_none()
        && hook_err.is_none()
    {
        problems.push(format!(
            "'agy plugin validate' rejected the plugin ({}); run '{repair}' to restore it.",
            res.cause
                .as_deref()
                .map_or("no reason given", |cause| cause.trim_matches([':', ' ']))
        ));
    }
    let agy_val_out = agy_val_res.map_or_else(String::new, |r| r.output);
    if agy_probe.available && agy_val.is_none() {
        warnings.push(
            "'agy plugin validate' gave no result, so that check was skipped; update agy if this repeats."
                .into(),
        );
    }
    let agy_entry = agy_query
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .and_then(Option::as_ref);
    if opts.require_enabled && mcp_cfg.is_some_and(host_files::is_server_disabled) {
        problems.push(format!(
            "mcp_config.json has the '{PLUGIN_NAME}' server disabled, so no session gets its tools; run '{repair}' to enable it."
        ));
    }
    let hidden = mcp_cfg.map_or_else(Vec::new, host_files::disabled_tools);
    if !hidden.is_empty() {
        warnings.push(format!(
            "mcp_config.json disables {}, so agents cannot use them; run '{repair}' to enable all tools.",
            hidden.join(", ")
        ));
    }
    // Antigravity registers the global plugin only.
    let is_global = opts.project_dir.is_none() && !opts.is_custom_target;
    if opts.require_enabled && is_global && agy_entry.is_some_and(|e| !e.enabled) {
        problems.push(format!(
            "Antigravity has the plugin disabled, so no session gets its tools; run 'agy plugin enable {PLUGIN_NAME}'."
        ));
    }
    let ver = manifest
        .and_then(|m| m.get("version")?.as_str())
        .unwrap_or("unknown");
    let manifest_ver = updater::parse_semver(ver).is_some().then_some(ver);
    let ver_status = VersionStatus::evaluate(live_version.as_deref(), manifest_ver);

    let cfg_res = config::resolve_effective_config(&upd_cfg);
    let (eff, saved, env_ov) = (&cfg_res.effective, &cfg_res.saved, &cfg_res.env_overrides);
    let es = |k: &str, d: &'static str| eff.get(k).and_then(Value::as_str).unwrap_or(d);
    let (eff_auto, eff_chan, eff_repo, eff_edits, eff_load, eff_prof, eff_rules) = (
        es("autoUpdate", "auto"),
        es("channel", "release"),
        es("repoUrl", DEFAULT_REPO_URL),
        es("editsFormat", "auto"),
        es("toolLoading", "eager"),
        es("toolProfile", "full"),
        es("rulesProfile", "default"),
    );

    let rules_txt = read_file_nofollow_bounded_string(
        &target_dir.join("rules/AGENTS.md"),
        MAX_CONFIG_FILE_BYTES,
        false,
    )
    .ok();
    if rules_txt.as_deref().is_none_or(|t| t.trim().is_empty()) {
        warnings.push(format!(
            "rules/AGENTS.md is missing or empty, so agents get no {PLUGIN_NAME} instructions; run '{repair}' to restore it."
        ));
    }
    warnings.extend(host_files::settings_warning(
        &config::get_updater_cache_dir().join("config.json"),
    ));
    let inst_rules = detect_installed_rules_profile(rules_txt.as_deref()).as_str();
    let (rules_bytes, rules_tok) = (
        rules_txt.as_ref().map_or(0u64, |s| s.len() as u64),
        rules_txt.as_deref().map_or(0, rules::estimate_rule_tokens),
    );

    let eff_tools = tool_profile_tools_or_default(eff_prof);
    let tools_map =
        mcp_cfg.and_then(|c| c.get("mcpServers")?.get("fast")?.get("tools")?.as_object());
    let is_eager =
        |n: &str| tools_map.and_then(|m| m.get(n)?.get("eager")?.as_bool()) == Some(true);
    let eager_cnt = cfg_tools.iter().filter(|t| is_eager(t)).count();
    let total_eager = eager_cnt
        + EXPECTED_MCP_TOOLS
            .iter()
            .filter(|t| !cfg_tools.iter().any(|c| c == *t) && is_eager(t))
            .count();
    let load_mismatch = (eff_load == "lazy" && total_eager > 0)
        || (eff_load == "eager" && eager_cnt < cfg_tools.len());
    let prof_mismatch = !mcp_config::same_tool_set(&cfg_tools, eff_tools)
        || (mcp_err.is_none() && !mcp_config::same_tool_set(&mcp_tools, eff_tools));

    let raw_host = config::env_trimmed("AGY_FAST_HOST").unwrap_or_default();
    let valid_host = if is_valid_host_override(&raw_host) {
        raw_host.as_str()
    } else {
        ""
    };
    let raw_ls = config::env_trimmed("ANTIGRAVITY_LS_VERSION").unwrap_or_default();
    let host_label = if !valid_host.is_empty() {
        valid_host
    } else if !raw_ls.is_empty() {
        &raw_ls
    } else {
        "auto"
    };

    let discovered = if opts.check_isolated {
        discover_isolated_plugin_dirs(target_dir)
    } else {
        Vec::new()
    };
    let iso_profiles: Vec<Value> = discovered
        .iter()
        .map(|iso| {
            versions::inspect_isolated_profile(iso, target_dir, live_version.as_deref(), opts)
        })
        .collect();
    let bin_shims = if opts.check_bin_shims && !opts.skip_bin_shims {
        shims::inspect_bin_shims(target_dir, &opts.bin_shim_dir)
    } else {
        Vec::new()
    };
    let home = config::get_home_dir();
    let surfaces =
        agy_cli::detect_antigravity_surfaces(&home, &agy_probe, agy_query.as_ref(), &discovered);
    let proj_p = ws_dir.join(".agents/plugins").join(PLUGIN_NAME);
    let proj_exists = lstat_safe(&proj_p).is_some();
    let ws_shadow = json!({
        "shadowsGlobal": proj_exists && canonicalize_entry_compare_path(&proj_p) != canonicalize_entry_compare_path(target_dir),
        "projectPluginPath": proj_exists.then(|| proj_p.to_string_lossy().into_owned()),
        "repoRootUnloaded": !proj_exists && config::read_json_safe(&ws_dir.join("plugin.json")).and_then(|m| m.get("name")?.as_str().map(str::to_string)).as_deref() == Some(PLUGIN_NAME),
    });

    let (gh_env, app_env) = (
        std::env::var("GEMINI_HOME").ok(),
        std::env::var("ANTIGRAVITY_APP_DATA_DIR").ok(),
    );
    let g_root = gh_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| home.join(".gemini"), |g| resolve_path(g, None));
    if is_global {
        let global_mcp = host_files::inspect_global_mcp_config(&g_root, opts.require_enabled);
        problems.extend(global_mcp.problems);
        warnings.extend(global_mcp.warnings);
    }
    let is_symlink = lstat.file_type().is_symlink();
    let install_kind = if is_symlink {
        updater::InstallKind::Symlink
    } else {
        updater::detect_install_kind(target_dir, &updater::current_env())
    };
    warnings.extend(install_kind_warning(
        install_kind,
        &scope,
        opts.is_custom_target,
    ));
    let has_acp = agy_cli::acp_host_present(
        &discovered,
        host_label,
        opts.check_isolated.then_some(g_root.as_path()),
    );
    let cli_ver = if valid_host.is_empty() {
        agy_probe.version.clone()
    } else {
        let lo = valid_host.to_ascii_lowercase();
        (lo.starts_with("cli") || lo.starts_with("acp"))
            .then(|| extract_semver_from_label(valid_host))
            .flatten()
    };
    let acp_eager_unsafe = agy_cli::acp_rejects_eager_tools(has_acp, cli_ver.as_deref());
    let acp_risk = total_eager > 0 && acp_eager_unsafe;

    let (av_ver, sk_ver, av_sha) = (
        upd_state.get("availableVersion").and_then(Value::as_str),
        upd_state.get("skippedVersion").and_then(Value::as_str),
        upd_state.get("availableCommit").and_then(Value::as_str),
    );
    let gt_cur = |v: &str| {
        updater::parse_semver(ver).is_none() || updater::compare_semver(v, ver) == Ordering::Greater
    };
    let (fresh_v, act_sk) = (av_ver.is_some_and(gt_cur), sk_ver.is_some_and(gt_cur));
    let main_upd = av_ver.is_none()
        && av_sha.is_some()
        && av_sha != upd_state.get("lastAppliedCommit").and_then(Value::as_str);
    let unsk_v = fresh_v && (!act_sk || av_ver != sk_ver);

    let missing: Vec<String> = cfg_tools
        .iter()
        .filter(|t| !mcp_tools.iter().any(|f| f == *t))
        .cloned()
        .collect();
    let unexpected: Vec<String> = mcp_tools
        .iter()
        .filter(|t| !cfg_tools.iter().any(|c| c == *t))
        .cloned()
        .collect();
    let broken_iso = iso_profiles.iter().any(|i| {
        matches!(
            i.get("status").and_then(Value::as_str),
            Some("broken" | "unsupported-link" | "stale")
        )
    });
    let probe_errs: Vec<&str> = problems
        .iter()
        .map(String::as_str)
        .chain(
            [mcp_err.as_deref(), hook_err.as_deref()]
                .into_iter()
                .flatten(),
        )
        .collect();
    let ok = problems.is_empty()
        && mcp_err.is_none()
        && hook_err.is_none()
        && missing.is_empty()
        && unexpected.is_empty()
        && hook_bytes > 0
        && ver_status != VersionStatus::StaleBinary
        && !broken_iso
        && agy_val.is_none_or(|v| v);

    let upd_env: Map<String, Value> = ["autoUpdate", "checkIntervalHours", "channel", "repoUrl"]
        .into_iter()
        .filter_map(|k| env_ov.get(k).map(|v| (k.into(), v.clone())))
        .collect();
    let mut upd_obj = json!({
        "mode": eff_auto, "intervalHours": eff.get("checkIntervalHours").cloned().unwrap_or_else(|| json!(4)),
        "channel": eff_chan, "repoUrl": eff_repo, "isCustomRepo": eff_repo != DEFAULT_REPO_URL, "envOverrides": upd_env,
        "lastCheckAt": upd_state.get("lastCheckAt"), "availableVersion": unsk_v.then_some(av_ver).flatten(),
        "availableRef": main_upd.then(|| upd_state.get("availableRef").cloned().unwrap_or_else(|| json!("main"))),
        "availableCommit": main_upd.then_some(av_sha).flatten(),
        "availableReleaseUrl": (unsk_v || main_upd).then(|| upd_state.get("availableReleaseUrl")).flatten(),
        "skippedVersion": act_sk.then_some(sk_ver).flatten(), "lastError": upd_state.get("lastError"),
    });
    if let (Some(m), Some(bad)) = (
        upd_obj.as_object_mut(),
        cfg_res
            .invalid_env_overrides
            .get("repoUrl")
            .and_then(|v| v.get("value")),
    ) {
        m.insert("invalidRepoEnv".into(), bad.clone());
    }

    let (telemetry, telemetry_summary) = inspect_telemetry_status_and_summary(now_ms, opts.tune);
    if matches!(
        telemetry["coverage"].as_str(),
        Some("partial" | "unavailable")
    ) {
        warnings.push(format!(
            "Telemetry is incomplete. {} unsupported schema records, {} malformed records, {} read errors, {} dropped events. Check the installed version and store access.",
            telemetry["unsupportedLines"], telemetry["corruptLines"], telemetry["readErrors"], telemetry["droppedEvents"]
        ));
    }
    let mut report = json!({
        "ok": ok, "runtime": live_version.as_deref().map(|v| format!("rust-{v}")),
        "versions": versions::versions_json(ver_status, live_version.as_deref(), manifest_ver, &repair), "ripgrep": explicit_rg.is_some() || has_rg,
        "agyCli": agy_probe.available, "agyCliVersion": agy_probe.version,
        "targetDir": target_str, "installKind": install_kind.as_str(), "installed": true, "brokenSymlink": false, "notDirectory": false,
        "error": (!probe_errs.is_empty()).then(|| probe_errs.join("; ")), "mcpError": mcp_err, "hookError": hook_err, "problems": problems, "warnings": warnings, "version": ver,
        "mcpCommand": (!mcp_cmd.is_empty()).then_some(mcp_cmd.as_str()), "mcpCommandUnexpandedVar": unexpanded,
        "mcpTools": mcp_tools, "hookLatencyMs": hook_ms, "hookBytes": hook_err.is_none().then_some(hook_bytes), "hookProbeMode": hook_mode,
        "toolLoading": add_env_ov(json!({ "effective": eff_load, "saved": saved.get("toolLoading"), "eagerCount": eager_cnt, "expectedCount": cfg_tools.len(), "mismatch": load_mismatch, "acpEagerRisk": acp_risk, "acpEagerUnsafe": acp_eager_unsafe, "profile": eff_prof, "installedProfile": inst_prof, "profileMismatch": prof_mismatch }), env_ov, &[("envOverride", "toolLoading"), ("profileEnvOverride", "toolProfile")]),
        "toolProfile": add_env_ov(json!({ "effective": eff_prof, "saved": saved.get("toolProfile"), "installed": inst_prof, "expectedTools": eff_tools, "configuredTools": cfg_tools, "mismatch": prof_mismatch }), env_ov, &[("envOverride", "toolProfile")]),
        "rulesProfile": add_env_ov(json!({ "effective": eff_rules, "saved": saved.get("rulesProfile"), "installed": inst_rules, "bytes": rules_bytes, "estimatedTokens": rules_tok, "mismatch": rules_txt.is_some() && inst_rules != eff_rules }), env_ov, &[("envOverride", "rulesProfile")]),
        "hostCompat": add_env_ov(json!({ "editsFormat": eff_edits, "activeEditsSchemaType": edits_schema, "host": host_label }), env_ov, &[("envOverride", "editsFormat")]),
        "updater": upd_obj, "agyValidated": agy_val, "agyPluginEnabled": agy_entry.map(|e| e.enabled),
        "agyPluginSource": agy_entry.and_then(|e| e.source.as_deref()), "surfaces": surfaces, "workspaceShadow": ws_shadow,
        "isolatedProfiles": iso_profiles, "binShims": bin_shims, "spillCache": doctor_report::inspect_spill_cache(),
        "swarmRules": rules::inspect_swarm_rules_status(), "telemetry": telemetry,
        "routingReminders": { "enabled": crate::runtime::routing_hook::reminders_enabled(), "hookInstalled": hooks_cfg.is_some_and(super::bundle::has_routing_hook) },
        "localStorage": opts.check_storage.then(|| hygiene::inspect_local_antigravity_storage(&home, gh_env.as_deref(), app_env.as_deref(), now_ms)),
        "hostHygiene": opts.check_hygiene.then(|| hygiene::inspect_host_context_hygiene_with_agy_version(Some(&ws_dir), &home, gh_env.as_deref(), agy_probe.version.as_deref())),
    }).as_object().cloned().unwrap_or_default();
    if agy_probe.available {
        report.insert("agyValidateOutput".into(), Value::String(agy_val_out));
    }

    let tuning = opts.tune.then(|| {
        let recs =
            crate::phase2::benchmark::suggest::generate_tuning_recommendations_with_telemetry(
                None,
                Some(&Value::Object(report.clone())),
                telemetry_summary.as_ref(),
            );
        report.insert(
            "tuningRecommendations".into(),
            serde_json::to_value(&recs).unwrap_or_else(|_| json!([])),
        );
        recs
    });
    if emit_j {
        emit_json(&report)?;
    } else if print_t {
        doctor_report::print_doctor_text_report(
            &report,
            &scope,
            (install_kind, is_symlink),
            explicit_rg.as_deref(),
            (&missing, &unexpected),
            opts.check_storage,
            tuning.as_deref(),
        );
    }
    Ok(DoctorOutcome { ok, report, scope })
}

fn install_kind_warning(
    kind: updater::InstallKind,
    scope: &str,
    is_custom_target: bool,
) -> Option<String> {
    match kind {
        updater::InstallKind::GitClone if is_custom_target => Some(
            "Plugin directory is a git clone at a custom target, so automatic conversion is disabled; update it with git or reinstall into that path with a native bundle."
                .to_string(),
        ),
        updater::InstallKind::GitClone => Some(format!(
            "Plugin directory is a git clone (e.g. from 'agy plugin install <url>') and has no bundled auto-updating copy yet; run 'agy-fast update{scope}' (or wait for background auto-update) to convert it into a native bundle."
        )),
        updater::InstallKind::GitDirty => Some(if scope.is_empty() {
            format!(
                "Plugin directory is a git repository with local changes, so automatic updates cannot run; move it away or run 'agy plugin uninstall {PLUGIN_NAME}' and reinstall via scripts/install.sh (or scripts/install.ps1 on Windows)."
            )
        } else {
            format!(
                "Plugin directory is a git repository with local changes, so automatic updates cannot run; move it away, then run 'agy-fast install{scope} --force'."
            )
        }),
        updater::InstallKind::Copied
        | updater::InstallKind::Symlink
        | updater::InstallKind::DevSource => None,
    }
}

#[cfg(test)]
mod tests {
    use super::install_kind_warning;
    use crate::phase2::updater::InstallKind;

    #[test]
    fn install_kind_warning_handles_git_clone_and_git_dirty() {
        assert_eq!(install_kind_warning(InstallKind::Copied, "", false), None);
        assert_eq!(install_kind_warning(InstallKind::Symlink, "", false), None);
        assert_eq!(
            install_kind_warning(InstallKind::DevSource, "", false),
            None
        );

        let clone_global = install_kind_warning(InstallKind::GitClone, "", false);
        assert!(clone_global.is_some());
        let clone_msg = clone_global.unwrap_or_default();
        assert!(clone_msg.contains("git clone"), "{clone_msg}");
        assert!(
            clone_msg.contains("agy plugin install <url>"),
            "{clone_msg}"
        );
        assert!(clone_msg.contains("'agy-fast update'"), "{clone_msg}");
        assert!(clone_msg.contains("native bundle"), "{clone_msg}");

        let clone_project =
            install_kind_warning(InstallKind::GitClone, " --project \"/tmp/ws\"", false);
        let clone_project_msg = clone_project.unwrap_or_default();
        assert!(
            clone_project_msg.contains("'agy-fast update --project \"/tmp/ws\"'"),
            "{clone_project_msg}"
        );

        let clone_custom =
            install_kind_warning(InstallKind::GitClone, " --target \"/tmp/custom\"", true);
        let clone_custom_msg = clone_custom.unwrap_or_default();
        assert!(
            clone_custom_msg.contains("custom target")
                && !clone_custom_msg.contains("agy-fast update"),
            "custom target git clone must not recommend agy-fast update conversion: {clone_custom_msg}"
        );

        let dirty = install_kind_warning(InstallKind::GitDirty, "", false);
        assert!(dirty.is_some());
        let dirty_msg = dirty.unwrap_or_default();
        assert!(dirty_msg.contains("local changes"), "{dirty_msg}");
        assert!(
            dirty_msg.contains("automatic updates cannot run"),
            "{dirty_msg}"
        );
        assert!(
            dirty_msg.contains("'agy plugin uninstall agy-fast'"),
            "{dirty_msg}"
        );
        assert!(dirty_msg.contains("scripts/install.sh"), "{dirty_msg}");
        assert!(dirty_msg.contains("scripts/install.ps1"), "{dirty_msg}");

        let dirty_project =
            install_kind_warning(InstallKind::GitDirty, " --project \"/tmp/ws\"", false);
        let dirty_project_msg = dirty_project.unwrap_or_default();
        assert!(
            !dirty_project_msg.contains("agy plugin uninstall"),
            "non-global scope must not suggest global agy plugin uninstall: {dirty_project_msg}"
        );
        assert!(
            dirty_project_msg.contains("'agy-fast install --project \"/tmp/ws\" --force'"),
            "{dirty_project_msg}"
        );
    }
}

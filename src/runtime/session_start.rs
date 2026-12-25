//! Port of `src/session-start.ts` — `SessionStart` hook entrypoint.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::time::Instant;

use crate::phase2::updater::{
    AutoUpdateMode, claim_background_check, consume_snapshot_update_notice, current_env,
    read_installed_version, resolve_updater_settings, spawn_background_update_check,
};

use crate::runtime::mcp_server_core::{default_plugin_root, edits_format_mode_str};
use crate::utils::host_compat::{
    HostSignals, format_session_start_compat_notice, read_saved_edits_format_sync,
    resolve_host_compat,
};
use crate::utils::output_filter::truncate_with_byte_notice;
use crate::utils::plan_mode;
use crate::utils::session_workspace::{is_subagent_session, resolve_session_workspace_dir};
use crate::utils::snapshot::{
    SessionSnapshot, SnapshotOptions, build_session_snapshot,
    detect_oversized_workspace_rule_files, format_rule_limit_notice,
};
use crate::utils::swarm_rules::{SwarmRulesSyncOptions, sync_workspace_swarm_rules};
use crate::utils::utf16::js_trim;

const MAX_STDIN_BYTES: usize = 256 * 1024;
/// Limit for the whole message, notices included.
const MAX_MESSAGE_BYTES: usize = 1500;
/// Limit for the snapshot alone. Every later turn of the session pays for it.
pub const MAX_SNAPSHOT_BYTES: usize = 840;
const DEFAULT_STDIN_TIMEOUT_MS: u64 = 1500;

static STDIN_READ_TIMED_OUT: AtomicBool = AtomicBool::new(false);

pub(crate) fn take_stdin_read_timed_out() -> bool {
    STDIN_READ_TIMED_OUT.swap(false, Ordering::AcqRel)
}

fn ends_with_close_brace(buf: &[u8]) -> bool {
    for &b in buf.iter().rev() {
        if matches!(b, 0x20 | 0x09 | 0x0a | 0x0d) {
            continue;
        }
        return b == 0x7d;
    }
    false
}

fn parse_complete_json_object(buf: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(buf);
    let trimmed = js_trim(&text);
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(val @ Value::Object(_)) => Some(val),
        _ => None,
    }
}

pub(crate) async fn read_stdin_payload_with_timeout(timeout_ms: u64) -> Option<Value> {
    STDIN_READ_TIMED_OUT.store(false, Ordering::Release);
    let mut stdin = tokio::io::stdin();
    let mut collected = Vec::new();
    let mut chunk = [0u8; 8192];
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    loop {
        let remaining_bytes = MAX_STDIN_BYTES.saturating_sub(collected.len());
        if remaining_bytes == 0 {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            STDIN_READ_TIMED_OUT.store(true, Ordering::Release);
            break;
        }
        let wait = deadline.saturating_duration_since(now);
        let read_len = remaining_bytes.min(chunk.len());
        let Some(slice) = chunk.get_mut(..read_len) else {
            break;
        };
        match tokio::time::timeout(wait, stdin.read(slice)).await {
            Ok(Ok(0) | Err(_)) => break,
            Err(_) => {
                STDIN_READ_TIMED_OUT.store(true, Ordering::Release);
                break;
            }
            Ok(Ok(n)) => {
                let Some(got) = slice.get(..n) else {
                    break;
                };
                collected.extend_from_slice(got);
                if collected.len() >= MAX_STDIN_BYTES {
                    break;
                }
                // Return immediately once a complete JSON object arrives instead of waiting
                // the full timeout when a host keeps stdin open without EOF.
                if ends_with_close_brace(got)
                    && let Some(parsed) = parse_complete_json_object(&collected)
                {
                    return Some(parsed);
                }
            }
        }
    }

    let raw_full = String::from_utf8_lossy(&collected);
    let raw = js_trim(&raw_full);
    if raw.is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(raw).ok()
}

fn write_payload(payload: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(payload.as_bytes());
    let _ = stdout.flush();
}

fn pick_str_field(payload: &Value, primary: &str, alias: &str) -> Option<String> {
    payload
        .get(primary)
        .and_then(Value::as_str)
        .or_else(|| payload.get(alias).and_then(Value::as_str))
        .map(ToOwned::to_owned)
}

/// Run the `SessionStart` hook, printing a single JSON line to stdout and failing
/// open with `{}` on any missing/invalid input or internal error.
pub async fn run_session_start() -> u8 {
    let started = std::time::Instant::now();
    let payload = read_stdin_payload_with_timeout(DEFAULT_STDIN_TIMEOUT_MS).await;
    run_session_start_with_payload(payload.as_ref(), started).await
}

/// Records the run. Every `session-start` run leaves exactly one event, so a session that got no
/// snapshot shows why: `error_code` names a run that could not inject anything.
fn emit_session_start_telemetry(
    workspace_dir: &std::path::Path,
    started: std::time::Instant,
    emitted_bytes: usize,
    truncated: bool,
    error_code: Option<&'static str>,
    attribution: Option<&crate::utils::telemetry::EventAttribution>,
) {
    if !crate::utils::telemetry::is_telemetry_enabled(None) {
        return;
    }
    let Some(paths) = crate::utils::telemetry::resolve_telemetry_paths(None) else {
        return;
    };
    let stats = crate::utils::telemetry::CallStats::default();
    if truncated {
        stats
            .wire_clamped
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let total_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let emitted = u64::try_from(emitted_bytes).unwrap_or(u64::MAX);
    let mut ev = crate::utils::telemetry::build_event(
        crate::utils::telemetry::TelemetrySurface::Hook,
        "session_start",
        workspace_dir,
        total_us,
        1,
        0,
        emitted,
        "",
        false,
        &stats,
    );
    if let Some(attr) = attribution {
        ev.apply_attribution(attr);
    }
    if let Some(code) = error_code {
        ev.ok = false;
        ev.error_code = Some(code.to_owned());
    }
    crate::utils::telemetry::write_oneshot_event(&ev, &paths);
}

fn emit_session_start_skip(
    started: std::time::Instant,
    error_code: &'static str,
    attribution: Option<&crate::utils::telemetry::EventAttribution>,
) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    emit_session_start_telemetry(&cwd, started, 0, false, Some(error_code), attribution);
}

/// Joins the stable sections, the notices and then the Git state, which changes the most. The second
/// value reports that the message leaves something out.
fn assemble_message(snapshot: Option<SessionSnapshot>, notices: &[String]) -> (String, bool) {
    let (stable, git, mut is_cut) = snapshot.map_or_else(Default::default, |snapshot| {
        (snapshot.stable, snapshot.git, snapshot.is_cut)
    });
    let git_budget = MAX_SNAPSHOT_BYTES.saturating_sub(stable.len() + 1);
    let mut message = stable;
    for notice in notices {
        let separator = usize::from(!message.is_empty());
        let room = MAX_MESSAGE_BYTES.saturating_sub(message.len() + separator);
        let shown = truncate_with_byte_notice(notice, room);
        is_cut |= shown != *notice;
        if separator > 0 && !shown.is_empty() {
            message.push('\n');
        }
        message.push_str(&shown);
    }
    if let Some(git) = git {
        let separator = usize::from(!message.is_empty());
        let room = MAX_MESSAGE_BYTES.saturating_sub(message.len() + separator);
        match git.fit(git_budget.min(room)) {
            Some(text) => {
                if separator > 0 {
                    message.push('\n');
                }
                message.push_str(&text);
            }
            None => is_cut = true,
        }
    }
    (message, is_cut)
}

async fn run_session_start_with_payload(
    payload_opt: Option<&Value>,
    started: std::time::Instant,
) -> u8 {
    let Some(payload) = payload_opt else {
        write_payload("{}\n");
        let code = if STDIN_READ_TIMED_OUT.load(Ordering::Acquire) {
            "stdin_timeout"
        } else {
            "no_payload"
        };
        emit_session_start_skip(started, code, None);
        return 0;
    };

    let attribution = crate::utils::telemetry::EventAttribution::from_hook_payload(payload, None);

    let plugin_dir = default_plugin_root();
    let Some(workspace_dir) = resolve_session_workspace_dir(payload, &plugin_dir, None) else {
        write_payload("{}\n");
        emit_session_start_skip(started, "no_workspace", Some(&attribution));
        return 0;
    };

    let is_subagent = is_subagent_session(payload);
    let stable_prefix_only =
        is_subagent || crate::utils::env_flags::env_var_is_truthy("AGY_FAST_STABLE_PREFIX_ONLY");
    let snapshot_opts = SnapshotOptions {
        max_chars: Some(MAX_SNAPSHOT_BYTES),
        max_bytes: Some(MAX_SNAPSHOT_BYTES),
        git_timeout_ms: Some(500),
        ..SnapshotOptions::default()
    };
    let rules_dir = workspace_dir.clone();
    let updater_prep_fut = async {
        if is_subagent {
            return None;
        }
        let updater_plugin_dir = plugin_dir.clone();
        tokio::task::spawn_blocking(move || {
            let _ = crate::utils::spill::prune_expired_spill_files(
                None,
                None,
                crate::utils::spill::SPILL_TTL_MS,
            );
            let env = current_env();
            let settings = resolve_updater_settings(&env);
            if settings.mode == AutoUpdateMode::Off {
                return None;
            }
            let current_version = read_installed_version(&updater_plugin_dir);
            if claim_background_check(&settings, &updater_plugin_dir, &current_version, &env) {
                let _ = spawn_background_update_check(&updater_plugin_dir, &env);
            }
            Some((updater_plugin_dir, env, current_version))
        })
        .await
        .ok()
        .flatten()
    };

    let transcript_path = pick_str_field(payload, "transcriptPath", "transcript_path");
    let artifact_directory_path =
        pick_str_field(payload, "artifactDirectoryPath", "artifact_directory_path");
    let model_name = pick_str_field(payload, "modelName", "model_name");
    let compat_notice_fut = async move {
        tokio::task::spawn_blocking(move || {
            let config_edits_format = read_saved_edits_format_sync(None);
            let host_compat = resolve_host_compat(&HostSignals {
                client_name: None,
                client_version: None,
                transcript_path,
                artifact_directory_path,
                model_name,
                env: None,
                config_edits_format: config_edits_format
                    .map(|m| edits_format_mode_str(m).to_owned()),
            });
            format_session_start_compat_notice(&host_compat)
        })
        .await
        .ok()
        .flatten()
    };

    let swarm_ws = workspace_dir.clone();
    let swarm_plugin = plugin_dir.clone();
    // A plan-mode session must not change the workspace.
    let sync_swarm_rules = !is_subagent && !plan_mode::is_plan_prompt(payload);
    let swarm_fut = async move {
        if sync_swarm_rules {
            let _ = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
                workspace_dir: swarm_ws,
                plugin_dir: swarm_plugin,
                env: None,
                force_enable: false,
            })
            .await;
        }
    };

    let (snapshot_opt, oversized_rule_res, updater_prep, compat_notice, ()) = tokio::join!(
        build_session_snapshot(&workspace_dir, &snapshot_opts, stable_prefix_only),
        tokio::task::spawn_blocking(move || detect_oversized_workspace_rule_files(&rules_dir)),
        updater_prep_fut,
        compat_notice_fut,
        swarm_fut,
    );
    let oversized_rule_files = oversized_rule_res.unwrap_or_default();
    let rule_limit_notice = format_rule_limit_notice(&oversized_rule_files);

    // Mutate update-notice state only after concurrent work completes, right before writing the
    // response, so cancelled/aborted joins never drop a one-shot update notice.
    let update_notice = if !stable_prefix_only
        && let Some((updater_plugin_dir, env, current_version)) = updater_prep
    {
        tokio::task::spawn_blocking(move || {
            consume_snapshot_update_notice(&updater_plugin_dir, &current_version, &env)
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };

    let plan_notice = plan_mode::plan_notice(payload).map(str::to_owned);

    let notices: Vec<String> = [plan_notice, rule_limit_notice, compat_notice, update_notice]
        .into_iter()
        .flatten()
        .filter(|notice| !notice.is_empty())
        .collect();
    let (message_text, truncated) = assemble_message(snapshot_opt, &notices);
    if message_text.is_empty() {
        write_payload("{}\n");
        emit_session_start_telemetry(&workspace_dir, started, 0, false, None, Some(&attribution));
        return 0;
    }

    let response = json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": message_text,
                }
            }
        ]
    });
    let serialized_len = if let Ok(serialized) = serde_json::to_string(&response) {
        let line = format!("{serialized}\n");
        write_payload(&line);
        line.len()
    } else {
        write_payload("{}\n");
        3
    };
    emit_session_start_telemetry(
        &workspace_dir,
        started,
        serialized_len,
        truncated,
        None,
        Some(&attribution),
    );
    0
}

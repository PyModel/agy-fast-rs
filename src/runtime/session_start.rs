//! Port of `src/session-start.ts` — `SessionStart` hook entrypoint.

use std::io::Write;
use std::time::Duration;

use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::time::Instant;

use crate::phase2::updater::{
    AutoUpdateMode, UpdateStatePatch, consume_snapshot_update_notice, current_env,
    read_installed_version, read_update_state, resolve_updater_settings,
    should_trigger_background_check, spawn_background_update_check, write_update_state,
};

use crate::runtime::mcp_server_core::{default_plugin_root, edits_format_mode_str};
use crate::utils::host_compat::{
    HostSignals, format_session_start_compat_notice, read_saved_edits_format_sync,
    resolve_host_compat,
};
use crate::utils::output_filter::truncate_with_byte_notice;
use crate::utils::session_workspace::{is_subagent_session, resolve_session_workspace_dir};
use crate::utils::snapshot::{
    SnapshotOptions, build_workspace_snapshot_with_options, detect_oversized_workspace_rule_files,
    format_rule_limit_notice,
};
use crate::utils::swarm_rules::{SwarmRulesSyncOptions, sync_workspace_swarm_rules};
use crate::utils::utf16::js_trim;

const MAX_STDIN_BYTES: usize = 256 * 1024;
const MAX_SNAPSHOT_BYTES: usize = 1500;
const DEFAULT_STDIN_TIMEOUT_MS: u64 = 1500;

fn ends_with_close_brace(buf: &[u8]) -> bool {
    for &b in buf.iter().rev() {
        if matches!(b, 0x20 | 0x09 | 0x0a | 0x0d) {
            continue;
        }
        return b == 0x7d;
    }
    false
}

fn has_complete_json_object(buf: &[u8]) -> bool {
    let text = String::from_utf8_lossy(buf);
    let trimmed = js_trim(&text);
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return false;
    }
    matches!(serde_json::from_str::<Value>(trimmed), Ok(Value::Object(_)))
}

async fn read_stdin_with_timeout(timeout_ms: u64) -> String {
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
            break;
        }
        let wait = deadline.saturating_duration_since(now);
        let read_len = remaining_bytes.min(chunk.len());
        let Some(slice) = chunk.get_mut(..read_len) else {
            break;
        };
        match tokio::time::timeout(wait, stdin.read(slice)).await {
            Ok(Ok(0) | Err(_)) | Err(_) => break,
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
                if ends_with_close_brace(got) && has_complete_json_object(&collected) {
                    break;
                }
            }
        }
    }

    String::from_utf8_lossy(&collected).into_owned()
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
    let raw_full = read_stdin_with_timeout(DEFAULT_STDIN_TIMEOUT_MS).await;
    let raw = js_trim(&raw_full);
    if raw.is_empty() {
        write_payload("{}\n");
        return 0;
    }

    let Ok(payload) = serde_json::from_str::<Value>(raw) else {
        write_payload("{}\n");
        return 0;
    };

    let plugin_dir = default_plugin_root();
    let Some(workspace_dir) = resolve_session_workspace_dir(&payload, &plugin_dir, None) else {
        write_payload("{}\n");
        return 0;
    };

    let snapshot_opts = SnapshotOptions {
        max_chars: Some(MAX_SNAPSHOT_BYTES),
        max_bytes: Some(MAX_SNAPSHOT_BYTES),
        git_timeout_ms: Some(800),
        ..SnapshotOptions::default()
    };
    let rules_dir = workspace_dir.clone();
    let (snapshot_opt, oversized_rule_res) = tokio::join!(
        build_workspace_snapshot_with_options(&workspace_dir, &snapshot_opts),
        tokio::task::spawn_blocking(move || detect_oversized_workspace_rule_files(&rules_dir)),
    );
    let oversized_rule_files = oversized_rule_res.unwrap_or_default();

    let Some(snapshot) = snapshot_opt.filter(|s| !s.is_empty()) else {
        write_payload("{}\n");
        return 0;
    };

    let is_subagent = is_subagent_session(&payload);
    if !is_subagent {
        let _ = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
            workspace_dir: workspace_dir.clone(),
            plugin_dir: plugin_dir.clone(),
            env: None,
            force_enable: false,
        })
        .await;
    }

    let rule_limit_notice = format_rule_limit_notice(&oversized_rule_files);

    let update_notice: Option<String> = if is_subagent {
        None
    } else {
        let updater_plugin_dir = plugin_dir.clone();
        tokio::task::spawn_blocking(move || {
            let env = current_env();
            let settings = resolve_updater_settings(&env);
            if settings.mode == AutoUpdateMode::Off {
                return None;
            }
            let current_version = read_installed_version(&updater_plugin_dir);
            let state = read_update_state(&env, Some(&updater_plugin_dir));
            let notice =
                consume_snapshot_update_notice(&updater_plugin_dir, &current_version, &env);
            let now = Timestamp::now();
            let now_ms = now.as_millisecond();
            let interval_ms = i64::try_from(settings.check_interval_ms).unwrap_or(i64::MAX);
            if should_trigger_background_check(&state, now_ms, interval_ms) {
                let ts = Timestamp::from_millisecond(now_ms).unwrap_or(now);
                let _ = write_update_state(
                    UpdateStatePatch {
                        last_check_attempt_at: Some(Some(format!("{ts:.3}"))),
                        ..UpdateStatePatch::default()
                    },
                    &env,
                    Some(&updater_plugin_dir),
                );
                let _ = spawn_background_update_check(&updater_plugin_dir, &env);
            }
            notice
        })
        .await
        .ok()
        .flatten()
    };

    let config_edits_format = read_saved_edits_format_sync(None);
    let host_compat = resolve_host_compat(&HostSignals {
        client_name: None,
        client_version: None,
        transcript_path: pick_str_field(&payload, "transcriptPath", "transcript_path"),
        artifact_directory_path: pick_str_field(
            &payload,
            "artifactDirectoryPath",
            "artifact_directory_path",
        ),
        model_name: pick_str_field(&payload, "modelName", "model_name"),
        env: None,
        config_edits_format: config_edits_format.map(|m| edits_format_mode_str(m).to_owned()),
    });
    let compat_notice = format_session_start_compat_notice(&host_compat);

    let trailing_notices: Vec<String> = [rule_limit_notice, compat_notice, update_notice]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();

    let message_text = if trailing_notices.is_empty() {
        snapshot
    } else {
        let suffix = trailing_notices.join("\n");
        let combined = format!("{snapshot}\n{suffix}");
        if combined.len() <= MAX_SNAPSHOT_BYTES {
            combined
        } else {
            let notice_bytes = suffix.len().saturating_add(1);
            let snapshot_budget = MAX_SNAPSHOT_BYTES.saturating_sub(notice_bytes);
            if snapshot_budget >= 64 {
                format!(
                    "{}\n{suffix}",
                    truncate_with_byte_notice(&snapshot, snapshot_budget)
                )
            } else {
                truncate_with_byte_notice(&combined, MAX_SNAPSHOT_BYTES)
            }
        }
    };

    let response = json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": message_text,
                }
            }
        ]
    });
    match serde_json::to_string(&response) {
        Ok(serialized) => write_payload(&format!("{serialized}\n")),
        Err(_) => write_payload("{}\n"),
    }
    0
}

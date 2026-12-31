//! Port of `src/session-start.ts` — `SessionStart` hook entrypoint.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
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
use crate::utils::plan_mode::PlanAccess;
use crate::utils::session_workspace::{is_subagent_session, resolve_session_workspace_dir};
use crate::utils::snapshot::{
    SessionSnapshot, SnapshotOptions, build_session_snapshot,
    detect_oversized_workspace_rule_files, format_rule_limit_notice,
};
use crate::utils::swarm_rules::{SwarmRulesSyncOptions, sync_workspace_swarm_rules};
use crate::utils::utf16::js_trim;

/// Cap for hook JSON payloads read from stdin (4 MiB accommodates large Turn-0 prompts).
const MAX_STDIN_BYTES: usize = 4 * 1024 * 1024;
const STDIN_READ_CHUNK_BYTES: usize = 64 * 1024;
/// Limit for the whole message, notices included.
const MAX_MESSAGE_BYTES: usize = 1500;
/// Limit for the snapshot alone. Every later turn of the session pays for it.
pub const MAX_SNAPSHOT_BYTES: usize = 840;
const DEFAULT_STDIN_TIMEOUT_MS: u64 = 1500;

static STDIN_READ_TIMED_OUT: AtomicBool = AtomicBool::new(false);

pub(crate) fn take_stdin_read_timed_out() -> bool {
    STDIN_READ_TIMED_OUT.swap(false, Ordering::AcqRel)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HookFailure {
    pub(crate) code: &'static str,
    pub(crate) summary: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StdinPayloadRead {
    Ok(Value),
    Empty { bytes: usize },
    TimedOut { bytes: usize },
    Truncated { bytes: usize },
    InvalidJson { bytes: usize },
}

impl StdinPayloadRead {
    pub(crate) fn payload(&self) -> Result<&Value, HookFailure> {
        match self {
            Self::Ok(val) => Ok(val),
            Self::Empty { bytes } => Err(HookFailure {
                code: "no_payload",
                summary: format!("stdin empty ({bytes} bytes)"),
            }),
            Self::TimedOut { bytes } => Err(HookFailure {
                code: "stdin_timeout",
                summary: format!("stdin timed out after {bytes} bytes"),
            }),
            Self::Truncated { bytes } => Err(HookFailure {
                code: "stdin_truncated",
                summary: format!(
                    "stdin exceeded {MAX_STDIN_BYTES} byte limit ({bytes} bytes read)"
                ),
            }),
            Self::InvalidJson { bytes } => Err(HookFailure {
                code: "invalid_json",
                summary: format!("stdin payload was not valid JSON ({bytes} bytes)"),
            }),
        }
    }
}

/// Incremental byte-level tracker for a top-level JSON object (`{ ... }`).
///
/// Skips to the first `{`, then tracks brace nesting depth, string quoting, and backslash escapes
/// across arbitrary chunk boundaries so `serde_json` only parses once when the outer `{...}` closes
/// (avoiding O(N^2) re-parses on chunked input). That parse decides whether the skipped bytes were
/// only whitespace, so this tracker does not repeat the rules of `js_trim`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObjectScanState {
    Leading,
    InObject {
        depth: usize,
        in_string: bool,
        escaped: bool,
    },
    Complete,
    DeferToEof,
}

#[derive(Debug, Clone, Copy)]
struct JsonObjectTracker {
    state: ObjectScanState,
}

impl Default for JsonObjectTracker {
    fn default() -> Self {
        Self {
            state: ObjectScanState::Leading,
        }
    }
}

impl JsonObjectTracker {
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            match self.state {
                ObjectScanState::Leading => {
                    if b == b'{' {
                        self.state = ObjectScanState::InObject {
                            depth: 1,
                            in_string: false,
                            escaped: false,
                        };
                    }
                }
                ObjectScanState::InObject {
                    mut depth,
                    mut in_string,
                    mut escaped,
                } => {
                    if in_string {
                        if escaped {
                            escaped = false;
                        } else if b == b'\\' {
                            escaped = true;
                        } else if b == b'"' {
                            in_string = false;
                        }
                        self.state = ObjectScanState::InObject {
                            depth,
                            in_string,
                            escaped,
                        };
                    } else {
                        match b {
                            b'"' => {
                                self.state = ObjectScanState::InObject {
                                    depth,
                                    in_string: true,
                                    escaped: false,
                                };
                            }
                            b'{' => {
                                depth = depth.saturating_add(1);
                                self.state = ObjectScanState::InObject {
                                    depth,
                                    in_string: false,
                                    escaped: false,
                                };
                            }
                            b'}' => {
                                depth -= 1;
                                if depth == 0 {
                                    self.state = ObjectScanState::Complete;
                                } else {
                                    self.state = ObjectScanState::InObject {
                                        depth,
                                        in_string: false,
                                        escaped: false,
                                    };
                                }
                            }
                            _ => {}
                        }
                    }
                }
                ObjectScanState::Complete => {
                    if !matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                        self.state = ObjectScanState::DeferToEof;
                        break;
                    }
                }
                ObjectScanState::DeferToEof => break,
            }
        }
    }

    const fn is_complete(&self) -> bool {
        matches!(self.state, ObjectScanState::Complete)
    }

    fn defer_to_eof(&mut self) {
        self.state = ObjectScanState::DeferToEof;
    }
}

fn parse_complete_json_object(buf: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(buf).ok()?;
    let trimmed = js_trim(text);
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(val @ Value::Object(_)) => Some(val),
        _ => None,
    }
}

async fn read_stdin_payload_from_with_status<R: AsyncRead + Unpin>(
    mut reader: R,
    timeout_ms: u64,
    max_bytes: usize,
) -> (StdinPayloadRead, bool) {
    let read_cap = max_bytes.saturating_add(1);
    let mut collected = Vec::new();
    let mut chunk = vec![0u8; STDIN_READ_CHUNK_BYTES.min(read_cap.max(1))];
    let mut tracker = JsonObjectTracker::default();
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    let mut truncated = false;

    loop {
        let remaining_bytes = read_cap.saturating_sub(collected.len());
        if remaining_bytes == 0 {
            truncated = true;
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            timed_out = true;
            break;
        }
        let wait = deadline.saturating_duration_since(now);
        let read_len = remaining_bytes.min(chunk.len());
        let Some(slice) = chunk.get_mut(..read_len) else {
            break;
        };
        match tokio::time::timeout(wait, reader.read(slice)).await {
            Ok(Ok(0) | Err(_)) => break,
            Err(_) => {
                timed_out = true;
                break;
            }
            Ok(Ok(n)) => {
                let Some(got) = slice.get(..n) else {
                    break;
                };
                collected.extend_from_slice(got);
                if collected.len() > max_bytes {
                    truncated = true;
                    break;
                }
                tracker.feed(got);
                // Return immediately once a complete JSON object arrives instead of waiting
                // the full timeout when a host keeps stdin open without EOF.
                if tracker.is_complete() {
                    if let Some(parsed) = parse_complete_json_object(&collected) {
                        return (StdinPayloadRead::Ok(parsed), false);
                    }
                    // Balanced braces with invalid UTF-8/JSON syntax cannot become valid by
                    // appending trailing whitespace; defer final classification to EOF/timeout.
                    tracker.defer_to_eof();
                }
            }
        }
    }

    if truncated {
        return (
            StdinPayloadRead::Truncated {
                bytes: collected.len(),
            },
            false,
        );
    }

    let bytes = collected.len();
    let raw = std::str::from_utf8(&collected).ok().map(js_trim);
    // A deadline can split a UTF-8 code point as well as a JSON token.
    let read = match raw.and_then(|text| serde_json::from_str::<Value>(text).ok()) {
        Some(val) => StdinPayloadRead::Ok(val),
        None if timed_out => StdinPayloadRead::TimedOut { bytes },
        None if raw == Some("") => StdinPayloadRead::Empty { bytes },
        None => StdinPayloadRead::InvalidJson { bytes },
    };
    (read, timed_out)
}

#[cfg(test)]
async fn read_stdin_payload_from<R: AsyncRead + Unpin>(
    reader: R,
    timeout_ms: u64,
    max_bytes: usize,
) -> StdinPayloadRead {
    read_stdin_payload_from_with_status(reader, timeout_ms, max_bytes)
        .await
        .0
}

pub(crate) async fn read_stdin_payload_with_timeout(timeout_ms: u64) -> StdinPayloadRead {
    STDIN_READ_TIMED_OUT.store(false, Ordering::Release);
    let (read, timed_out) =
        read_stdin_payload_from_with_status(tokio::io::stdin(), timeout_ms, MAX_STDIN_BYTES).await;
    if timed_out {
        STDIN_READ_TIMED_OUT.store(true, Ordering::Release);
    }
    read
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
    run_session_start_with_read(&payload, started).await
}

/// Records the run. Every `session-start` run leaves exactly one event, so a session that got no
/// snapshot shows why: `error` names a run that could not inject anything.
fn emit_session_start_telemetry(
    workspace_dir: &std::path::Path,
    started: std::time::Instant,
    emitted_bytes: usize,
    truncated: bool,
    failure: Option<&HookFailure>,
    attribution: Option<&crate::utils::telemetry::EventAttribution>,
) {
    let Some(paths) = crate::utils::telemetry::writer::oneshot_paths() else {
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
    if let Some(failure) = failure {
        ev.ok = false;
        ev.error_code = Some(failure.code.to_owned());
        ev.error_summary = Some(failure.summary.clone());
    }
    crate::utils::telemetry::write_oneshot_event(&ev, &paths);
}

fn emit_session_start_skip(
    started: std::time::Instant,
    failure: &HookFailure,
    attribution: Option<&crate::utils::telemetry::EventAttribution>,
) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    emit_session_start_telemetry(&cwd, started, 0, false, Some(failure), attribution);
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

async fn run_session_start_with_read(
    payload_read: &StdinPayloadRead,
    started: std::time::Instant,
) -> u8 {
    let payload = match payload_read.payload() {
        Ok(payload) => payload,
        Err(failure) => {
            write_payload("{}\n");
            emit_session_start_skip(started, &failure, None);
            return 0;
        }
    };

    let attribution = crate::utils::telemetry::EventAttribution::from_hook_payload(payload, None);

    let plugin_dir = default_plugin_root();
    let Some(workspace_dir) = resolve_session_workspace_dir(payload, &plugin_dir, None) else {
        write_payload("{}\n");
        emit_session_start_skip(
            started,
            &HookFailure {
                code: "no_workspace",
                summary: "no existing workspace path".to_owned(),
            },
            Some(&attribution),
        );
        return 0;
    };

    let is_subagent = is_subagent_session(payload);
    // Keep live Git state for `/plan` sessions: `is_plan_prompt` matches both interactive and
    // headless `/plan` runs (which review/plan against the current branch and dirty files, and may
    // later exit plan mode in the same session without another `SessionStart`). Tail latency is
    // bounded by `DEFAULT_GIT_TIMEOUT_MS` + tracked `-uno` fallback in `utils::snapshot::git`.
    let stable_prefix_only =
        is_subagent || crate::utils::env_flags::env_var_is_truthy("AGY_FAST_STABLE_PREFIX_ONLY");
    let snapshot_opts = SnapshotOptions {
        max_chars: Some(MAX_SNAPSHOT_BYTES),
        max_bytes: Some(MAX_SNAPSHOT_BYTES),
        ..SnapshotOptions::default()
    };
    let rules_dir = workspace_dir.clone();
    let transcript_path = pick_str_field(payload, "transcriptPath", "transcript_path");
    let artifact_directory_path =
        pick_str_field(payload, "artifactDirectoryPath", "artifact_directory_path");
    let model_name = pick_str_field(payload, "modelName", "model_name");
    let access = PlanAccess::detect(payload);
    let plan = access != PlanAccess::Normal;
    let updater_plugin_dir = plugin_dir.clone();
    let blocking_prep_fut = tokio::task::spawn_blocking(move || {
        let oversized_rule_files = detect_oversized_workspace_rule_files(&rules_dir);
        let (lazy_tools, updater_prep) = if is_subagent {
            (false, None)
        } else {
            let _ = crate::utils::spill::prune_expired_spill_files(
                None,
                None,
                crate::utils::spill::SPILL_TTL_MS,
            );
            let env = current_env();
            let settings = resolve_updater_settings(&env);
            let lazy = settings.tool_loading == crate::phase2::updater::ToolLoadingMode::Lazy;
            if settings.mode == AutoUpdateMode::Off {
                (lazy, None)
            } else {
                let current_version = read_installed_version(&updater_plugin_dir);
                if claim_background_check(&settings, &updater_plugin_dir, &current_version, &env) {
                    let _ = spawn_background_update_check(&updater_plugin_dir, &env);
                }
                (lazy, Some((updater_plugin_dir, env, current_version)))
            }
        };
        let compat_notice = if plan {
            None
        } else {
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
        };
        (
            oversized_rule_files,
            lazy_tools,
            updater_prep,
            compat_notice,
        )
    });

    let swarm_ws = workspace_dir.clone();
    let swarm_plugin = plugin_dir.clone();
    // A plan-mode session must not change the workspace.
    let sync_swarm_rules = !is_subagent && !plan;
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

    let (snapshot_opt, blocking_prep_res, ()) = tokio::join!(
        build_session_snapshot(&workspace_dir, &snapshot_opts, stable_prefix_only),
        blocking_prep_fut,
        swarm_fut,
    );
    let (oversized_rule_files, lazy_tools, updater_prep, compat_notice) =
        blocking_prep_res.unwrap_or_default();
    let rule_limit_notice = format_rule_limit_notice(&oversized_rule_files);

    // Mutate update-notice state only after concurrent work completes, right before writing the
    // response, so cancelled/aborted joins never drop a one-shot update notice. Isolate the
    // synchronous disk I/O and bounded lock backoff wait on the blocking pool.
    let update_notice = if !stable_prefix_only
        && let Some((updater_plugin_dir, env, current_version)) = updater_prep
    {
        tokio::task::spawn_blocking(move || {
            consume_snapshot_update_notice(&updater_plugin_dir, &current_version, &env)
        })
        .await
        .unwrap_or(None)
    } else {
        None
    };

    let plan_notice = access.notice().map(str::to_owned);
    let discovery = (access.suggest_reads() && lazy_tools)
        .then(|| crate::utils::mcp_identity::LAZY_CALL.to_owned());

    let notices: Vec<String> = [
        plan_notice,
        rule_limit_notice,
        discovery,
        compat_notice,
        update_notice,
    ]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn incomplete_utf8_distinguishes_timeout_from_eof() {
        let partial = b"{\"x\":\"\xc3";
        let bytes = partial.len();
        let (_writer, reader) = tokio::io::duplex(64);
        let pending = tokio::io::AsyncReadExt::chain(&partial[..], reader);
        let timed = read_stdin_payload_from(pending, 25, MAX_STDIN_BYTES).await;
        assert_eq!(timed, StdinPayloadRead::TimedOut { bytes });
        assert_eq!(timed.payload().err().map(|f| f.code), Some("stdin_timeout"));
        let eof = read_stdin_payload_from(&partial[..], 100, MAX_STDIN_BYTES).await;
        assert_eq!(eof, StdinPayloadRead::InvalidJson { bytes });
    }

    #[tokio::test]
    async fn deadline_sets_timeout_flag_even_when_payload_parses() {
        let with_trailing_bom = b"{\"ok\":1}\xef\xbb\xbf";
        let (_writer, reader) = tokio::io::duplex(64);
        let pending = tokio::io::AsyncReadExt::chain(&with_trailing_bom[..], reader);
        let (read, timed_out) =
            read_stdin_payload_from_with_status(pending, 25, MAX_STDIN_BYTES).await;
        assert_eq!(read, StdinPayloadRead::Ok(json!({ "ok": 1 })));
        assert!(timed_out, "deadline hit must flag a stranded stdin read");

        let (eof_read, eof_timed_out) =
            read_stdin_payload_from_with_status(&with_trailing_bom[..], 100, MAX_STDIN_BYTES).await;
        assert_eq!(eof_read, StdinPayloadRead::Ok(json!({ "ok": 1 })));
        assert!(!eof_timed_out, "clean EOF must not flag a timeout");
    }

    #[tokio::test]
    async fn s4_read_stdin_payload_handles_large_payloads_and_typed_errors() {
        assert_eq!(
            read_stdin_payload_from(std::io::Cursor::new(b""), 100, MAX_STDIN_BYTES).await,
            StdinPayloadRead::Empty { bytes: 0 }
        );

        let malformed = b"{\"key\":\"\xff\"}";
        let invalid = read_stdin_payload_from(&malformed[..], 100, MAX_STDIN_BYTES).await;
        assert_eq!(
            invalid,
            StdinPayloadRead::InvalidJson {
                bytes: malformed.len()
            }
        );
        let blank = read_stdin_payload_from(&b"  "[..], 100, MAX_STDIN_BYTES).await;
        assert!(
            blank
                .payload()
                .is_err_and(|failure| failure.summary.contains("2 bytes"))
        );
        let bad =
            read_stdin_payload_from(std::io::Cursor::new(b"{bad"), 100, MAX_STDIN_BYTES).await;
        assert_eq!(bad, StdinPayloadRead::InvalidJson { bytes: 4 });
        assert_eq!(bad.payload().err().map(|f| f.code), Some("invalid_json"));

        // 350 KiB JSON payload exceeds the old 256 KiB cap and must parse cleanly now.
        let large_prompt = "x".repeat(350 * 1024);
        let large_json = json!({ "cwd": "/tmp", "prompt": large_prompt }).to_string();
        assert!(large_json.len() > 256 * 1024);
        let parsed = read_stdin_payload_from(
            std::io::Cursor::new(large_json.as_bytes()),
            500,
            MAX_STDIN_BYTES,
        )
        .await;
        assert!(matches!(parsed, StdinPayloadRead::Ok(_)), "{parsed:?}");

        // Exceeding the configured cap classifies explicitly as Truncated.
        let over =
            read_stdin_payload_from(std::io::Cursor::new(b"{\"a\":\"123456\"}"), 100, 8).await;
        assert_eq!(over, StdinPayloadRead::Truncated { bytes: 9 });
        assert_eq!(
            over.payload().err().map(|f| f.code),
            Some("stdin_truncated")
        );

        // Exact cap boundary must still succeed without false truncation.
        let exact = b"{\"ok\":1}";
        let at_cap = read_stdin_payload_from(std::io::Cursor::new(exact), 100, exact.len()).await;
        assert!(matches!(at_cap, StdinPayloadRead::Ok(_)), "{at_cap:?}");

        // Hung stdin classifies as TimedOut.
        let (_writer, reader) = tokio::io::duplex(64);
        let timed = read_stdin_payload_from(reader, 25, MAX_STDIN_BYTES).await;
        assert_eq!(timed, StdinPayloadRead::TimedOut { bytes: 0 });
        assert_eq!(timed.payload().err().map(|f| f.code), Some("stdin_timeout"));
    }

    #[test]
    fn json_object_tracker_handles_braces_in_strings_escapes_and_splits() {
        let mut tracker = JsonObjectTracker::default();
        // Leading whitespace + nested braces + escaped quotes/backslashes + UTF-8 split across chunks.
        let chunks: &[&[u8]] = &[
            b"  \n\t",
            b"{\"code\":\"fn a() { } \\\"}\\\"",
            b" \\\\",
            b"\",\"emoji\":\"\xf0\x9f",
            b"\x98\x80\",\"nested\":{\"arr\":[{\"k\":1}]",
            b"}}  \n",
        ];
        for (idx, chunk) in chunks.iter().enumerate() {
            tracker.feed(chunk);
            assert_eq!(
                tracker.is_complete(),
                idx + 1 == chunks.len(),
                "chunk {idx} state={:?}",
                tracker.state
            );
        }
    }

    #[tokio::test]
    async fn chunked_stdin_returns_early_on_balanced_object_with_braces_in_strings() {
        use std::collections::VecDeque;
        use std::pin::Pin;
        use std::task::{Context, Poll};
        use tokio::io::ReadBuf;

        struct StalledChunkReader {
            chunks: VecDeque<Vec<u8>>,
        }

        impl AsyncRead for StalledChunkReader {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                let this = self.get_mut();
                if let Some(chunk) = this.chunks.pop_front() {
                    let take = chunk.len().min(buf.remaining());
                    buf.put_slice(&chunk[..take]);
                    if take < chunk.len() {
                        this.chunks.push_front(chunk[take..].to_vec());
                    }
                    return Poll::Ready(Ok(()));
                }
                // Keep pipe open without EOF to prove early completion without waiting for timeout.
                Poll::Pending
            }
        }

        let payload = json!({
            "cwd": "/tmp",
            "prompt": "fn main() { let s = \"\\\"}\\\\\"; println!(\"😀\"); }",
            "nested": [{"a": 1}, {"b": {"c": "}"}}]
        })
        .to_string();
        // Split right after every `}` as well as inside multi-byte UTF-8 and escapes.
        let raw = format!(" \t\n{payload}\n");
        let bytes = raw.as_bytes();
        let chunks: VecDeque<Vec<u8>> = bytes.chunks(3).map(<[u8]>::to_vec).collect();
        let (read, timed_out) = read_stdin_payload_from_with_status(
            StalledChunkReader { chunks },
            2_000,
            MAX_STDIN_BYTES,
        )
        .await;
        assert!(
            !timed_out,
            "balanced object must complete without timing out"
        );
        assert_eq!(
            read,
            StdinPayloadRead::Ok(serde_json::from_str(&payload).unwrap_or(Value::Null))
        );

        // Non-object JSON still parses cleanly on EOF.
        let arr =
            read_stdin_payload_from(std::io::Cursor::new(b"[1, 2, 3]"), 100, MAX_STDIN_BYTES).await;
        assert_eq!(arr, StdinPayloadRead::Ok(json!([1, 2, 3])));
    }

    /// The final parse trims these characters, so they must not make the hook wait for the end of
    /// a stdin that the host keeps open.
    #[tokio::test]
    async fn an_object_after_unicode_whitespace_does_not_wait_for_eof() -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;

        for lead in ["\u{a0}", "\u{feff}", " \u{2003}\n", "\u{b}\u{c}"] {
            let (mut writer, reader) = tokio::io::duplex(256);
            writer
                .write_all(format!("{lead}{{\"a\":\"}}\"}}").as_bytes())
                .await?;
            let (read, timed_out) =
                read_stdin_payload_from_with_status(reader, 200, MAX_STDIN_BYTES).await;
            assert!(!timed_out, "{lead:?}");
            assert_eq!(read, StdinPayloadRead::Ok(json!({"a": "}"})), "{lead:?}");
        }
        // An object inside other JSON is not the payload.
        for text in ["[{\"a\":1}]", "[{\"a\":1}, 2]"] {
            // A pipe of one byte, so that the reader sees the inner object end before the rest.
            let (mut writer, reader) = tokio::io::duplex(1);
            let write = async move { writer.write_all(text.as_bytes()).await };
            let (written, read) = tokio::join!(
                write,
                read_stdin_payload_from(reader, 2_000, MAX_STDIN_BYTES)
            );
            written?;
            assert_eq!(
                read,
                StdinPayloadRead::Ok(serde_json::from_str(text).unwrap_or(Value::Null))
            );
        }
        Ok(())
    }
}

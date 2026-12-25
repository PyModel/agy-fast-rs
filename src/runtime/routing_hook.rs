//! `routing-hook`: keeps long sessions on agy-fast.
//!
//! Live sessions call agy-fast early and then drift back to shell searches. On `PostToolUse` the
//! hook records each lone read-only shell search (the `benchmark analyze` definition, one search per
//! pipeline) and each agy-fast call in a per-conversation marker file. A script with two or more
//! searches is batched already, so it does not count. On `PreInvocation` it injects one short system
//! message once the searches since the last agy-fast call or reminder cross a threshold that
//! doubles after every reminder. The same event carries one notice about a large context
//! (`context_notice`). Every path fails open with `{}`: a hint must never stop or slow a turn.

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::phase2::benchmark::core::{count_readonly_searches, is_agy_fast_cli_command};
use crate::runtime::context_notice;
use crate::runtime::mcp_server_core::default_plugin_root;
use crate::runtime::session_start::StdinPayloadRead;
use crate::utils::cli_skills::cli_session_may_lack_mcp;
use crate::utils::env_flags::parse_bool_value;
use crate::utils::fs_utils::{
    create_strict_dir_0700, open_append_nofollow, read_regular_file_nofollow_bounded,
    resolve_agy_fast_cache_dir, verify_real_dir_owned, write_private_file_atomic,
};
use crate::utils::plan_mode;
use crate::utils::saved_settings::saved_setting;
use crate::utils::session_workspace::is_subagent_session;
use crate::utils::swarm_rules::resolve_swarm_cli_command;

/// Overrides the saved `routingReminders` preference (`on`/`off`).
pub const ROUTING_REMINDERS_ENV: &str = "AGY_FAST_ROUTING_REMINDERS";
const CONFIG_KEY: &str = "routingReminders";

const SEARCH: u8 = b's';
const AGY_FAST: u8 = b'a';
const AGY_FAST_MCP: u8 = b'm';
const REMINDED: u8 = b'r';

/// Searches before the first reminder; each later reminder needs twice as many.
const FIRST_THRESHOLD: usize = 3;
const MAX_REMINDERS: usize = 3;
/// One byte per marker, so this bounds a conversation at 64 Ki tool calls.
const MAX_STATE_BYTES: u64 = 64 * 1024;
const STATE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
/// Marker file recording the state of stale-file pruning (`done`, short `in_progress` lease,
/// or `resume` position when a sweep hits its wall-clock budget).
const PRUNE_STAMP_FILE: &str = ".prune-stamp";
const PRUNE_INTERVAL_SECS: u64 = 24 * 3600;
/// Short lease preventing concurrent session stampedes without blocking recovery after a crash.
const PRUNE_IN_PROGRESS_LEASE_SECS: u64 = 5;
/// Only gate subsequent sweeps behind `.prune-stamp` once at least this many entries survive;
/// smaller directories scan in microseconds and preserve immediate pruning on each new session.
const PRUNE_STAMP_MIN_ENTRIES: usize = 64;
/// Cap per-sweep wall time so even a huge backlog never stalls a hook call.
const PRUNE_TIME_BUDGET: Duration = Duration::from_millis(50);
const MAX_CONVERSATION_ID_LEN: usize = 128;
/// Injected text persists in the trajectory, so every later turn pays for it.
const MAX_REMINDER_BYTES: usize = 400;
/// Time to look for skills that hide the MCP tools. The hook itself must end within 2 s.
const MCP_CHECK_BUDGET: Duration = Duration::from_millis(200);
const EMPTY: &str = "{}\n";

/// What a finished tool call means for routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Observed {
    Search,
    AgyFastCli,
    AgyFastMcp,
    Other,
}

/// Searches since the last agy-fast call or reminder, and the reminders given so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tally {
    since: usize,
    reminders: usize,
}

fn tally(markers: &[u8]) -> Tally {
    let mut t = Tally {
        since: 0,
        reminders: 0,
    };
    for &marker in markers {
        match marker {
            SEARCH => t.since += 1,
            AGY_FAST | AGY_FAST_MCP => t.since = 0,
            REMINDED => {
                t.since = 0;
                t.reminders += 1;
            }
            _ => {}
        }
    }
    t
}

fn is_due(t: Tally) -> bool {
    t.reminders < MAX_REMINDERS
        && t.since
            >= FIRST_THRESHOLD
                .checked_shl(u32::try_from(t.reminders).unwrap_or(u32::MAX))
                .unwrap_or(usize::MAX)
}

fn mentions_agy_fast(text: &str) -> bool {
    text.contains("agy-fast")
}

fn is_error_status(val: &Value) -> bool {
    val.get("isError").and_then(Value::as_bool) == Some(true)
        || val
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("error") || s.eq_ignore_ascii_case("denied"))
}

fn post_tool_failed(payload: &Value) -> bool {
    is_error_status(payload)
        || payload.get("toolCall").is_some_and(is_error_status)
        || payload.get("toolResponse").is_some_and(is_error_status)
        || payload.get("toolResult").is_some_and(is_error_status)
}

fn observe(tool_call: &Value) -> Observed {
    if is_error_status(tool_call) {
        return Observed::Other;
    }
    let args = tool_call.get("args");
    match tool_call.get("name").and_then(Value::as_str) {
        Some("run_command") => {
            let Some(cmd) = args
                .and_then(|a| a.get("CommandLine").or_else(|| a.get("commandLine")))
                .and_then(Value::as_str)
            else {
                return Observed::Other;
            };
            if is_agy_fast_cli_command(cmd) {
                Observed::AgyFastCli
            } else if count_readonly_searches(cmd) == 1 {
                Observed::Search
            } else {
                Observed::Other
            }
        }
        // The hook matcher names the step `mcp_tool`; transcripts call it `call_mcp_tool`. Match
        // explicit server/tool name keys only so arbitrary arguments (e.g. searching for "agy-fast"
        // or "fast" on another MCP server) never reset search tracking or mark MCP as available.
        Some("mcp_tool" | "call_mcp_tool") => {
            let calls_agy_fast = args.and_then(Value::as_object).is_some_and(|a| {
                let server_matches = [
                    "ServerName",
                    "serverName",
                    "server_name",
                    "server",
                    "mcpServer",
                    "mcp_server",
                ]
                .into_iter()
                .filter_map(|k| a.get(k).and_then(Value::as_str))
                .any(|s| mentions_agy_fast(s) || s == "fast");
                let tool_matches = ["ToolName", "toolName", "tool_name"]
                    .into_iter()
                    .filter_map(|k| a.get(k).and_then(Value::as_str))
                    .any(|s| s.starts_with("mcp_agy-fast_"));
                server_matches || tool_matches
            });
            if calls_agy_fast {
                Observed::AgyFastMcp
            } else {
                Observed::Other
            }
        }
        Some(name) if name.starts_with("mcp_agy-fast_") => Observed::AgyFastMcp,
        _ => Observed::Other,
    }
}

/// The conversation id names the state file, so it must be a plain identifier.
fn conversation_id(payload: &Value) -> Option<&str> {
    let id = payload.get("conversationId").and_then(Value::as_str)?;
    let valid = !id.is_empty()
        && id.len() <= MAX_CONVERSATION_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then_some(id)
}

/// Whether reminders are on: the env var first, then the saved setting, default on.
#[must_use]
pub fn reminders_enabled() -> bool {
    if let Ok(raw) = std::env::var(ROUTING_REMINDERS_ENV)
        && let Some(on) = parse_bool_value(&Value::String(raw))
    {
        return on;
    }
    saved_setting(None, CONFIG_KEY, parse_bool_value).unwrap_or(true)
}

/// The routing state directory, created `0o700` when `create` is set.
fn state_dir(create: bool) -> Option<PathBuf> {
    let resolved =
        resolve_agy_fast_cache_dir::<std::hash::RandomState>(None, Some("routing"), true)?;
    if create {
        return create_strict_dir_0700(&resolved.target_dir, &resolved.strict_dirs);
    }
    if !resolved
        .strict_dirs
        .iter()
        .all(|d| verify_real_dir_owned(d))
    {
        return None;
    }
    std::fs::canonicalize(&resolved.target_dir)
        .ok()
        .filter(|d| verify_real_dir_owned(d))
}

fn append_marker(path: &Path, marker: u8) -> bool {
    open_append_nofollow(path)
        .and_then(|mut file| file.write_all(&[marker]))
        .is_ok()
}

/// `checked` counts the files at the start of the directory listing that an unfinished sweep has
/// checked and kept. The listing order of the other files stays the same when files come and go, so
/// the count marks the place to go on. A shift by a few files only delays them to a later sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PruneStamp {
    Done(u64),
    InProgress { since: u64, checked: usize },
    Resume { checked: usize },
}

fn read_prune_stamp(dir: &Path) -> Option<PruneStamp> {
    let stamp_path = dir.join(PRUNE_STAMP_FILE);
    let bytes = read_regular_file_nofollow_bounded(&stamp_path, 512, true).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    let Some((state, rest)) = text.split_once(':') else {
        return text.parse().ok().map(PruneStamp::Done);
    };
    let (since, checked) = rest.split_once(':')?;
    let (since, checked) = (since.parse().ok()?, checked.parse().ok()?);
    match state {
        "in_progress" => Some(PruneStamp::InProgress { since, checked }),
        "resume" => Some(PruneStamp::Resume { checked }),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PruneOutcome {
    SkippedFreshStamp,
    Swept,
}

/// Removes state files untouched for a week. `has_time` is asked before each listed file, so it also
/// limits the listing. When it ends the sweep early, the stamp keeps the position for the next one,
/// also if this process is killed. A short `in_progress` lease stops concurrent sweeps, and a daily
/// stamp follows a finished one.
fn prune_stale_while(
    dir: &Path,
    keep: &Path,
    now: SystemTime,
    mut has_time: impl FnMut() -> bool,
) -> PruneOutcome {
    let now_secs = now
        .duration_since(UNIX_EPOCH)
        .ok()
        .map_or(0, |d| d.as_secs());
    let is_within = |since: u64, secs: u64| since <= now_secs && now_secs - since < secs;
    let stamp_path = dir.join(PRUNE_STAMP_FILE);
    let stamp = read_prune_stamp(dir);
    let had_stamp = stamp.is_some() || std::fs::symlink_metadata(&stamp_path).is_ok();
    let checked = match stamp {
        Some(PruneStamp::Done(at)) if is_within(at, PRUNE_INTERVAL_SECS) => {
            return PruneOutcome::SkippedFreshStamp;
        }
        Some(PruneStamp::InProgress { since, .. })
            if is_within(since, PRUNE_IN_PROGRESS_LEASE_SECS) =>
        {
            return PruneOutcome::SkippedFreshStamp;
        }
        Some(PruneStamp::InProgress { checked, .. } | PruneStamp::Resume { checked }) => checked,
        Some(PruneStamp::Done(_)) | None => 0,
    };
    let write_stamp = |text: String| {
        let _ = write_private_file_atomic(dir, PRUNE_STAMP_FILE, text.as_bytes());
    };
    // Claim a short in-progress lease when a prior stamp already marks a large directory so
    // concurrent sessions do not stampede-scan, while an interrupted hook recovers in seconds.
    if had_stamp {
        write_stamp(format!("in_progress:{now_secs}:{checked}\n"));
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return PruneOutcome::SkippedFreshStamp;
    };
    let mut surviving = 0usize;
    let mut passed_checked = false;
    let mut ended_early = false;
    for entry in entries.flatten() {
        if !has_time() {
            ended_early = true;
            break;
        }
        if entry.file_name() == OsStr::new(PRUNE_STAMP_FILE) {
            continue;
        }
        if surviving < checked && !passed_checked {
            surviving += 1;
            continue;
        }
        passed_checked = true;
        let path = entry.path();
        if path == keep {
            surviving += 1;
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let stale = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > STATE_TTL);
        if !(meta.is_file() && stale && std::fs::remove_file(&path).is_ok()) {
            surviving += 1;
        }
    }

    if ended_early {
        let checked = match (passed_checked, surviving) {
            (true, _) => surviving,
            // No time for even one file, for example on a busy disk.
            (false, 0) => checked,
            // The checked files alone used the time. Start over, or no file is ever checked again.
            (false, _) => 0,
        };
        write_stamp(format!("resume:{now_secs}:{checked}\n"));
    } else if surviving >= PRUNE_STAMP_MIN_ENTRIES {
        write_stamp(format!("{now_secs}\n"));
    } else if had_stamp {
        let _ = std::fs::remove_file(&stamp_path);
    }
    PruneOutcome::Swept
}

/// Removes state files untouched for a week. Runs only when a conversation starts its file.
fn prune_stale(dir: &Path, keep: &Path) {
    // The clock starts at the first listed file: writing the lease can take long on a busy disk.
    let mut started = None;
    let _ = prune_stale_while(dir, keep, SystemTime::now(), || {
        started.get_or_insert_with(Instant::now).elapsed() < PRUNE_TIME_BUDGET
    });
}

/// Adds a marker and says whether it was written.
fn record(conversation: &str, marker: u8) -> bool {
    let Some(dir) = state_dir(true) else {
        return false;
    };
    let path = dir.join(conversation);
    let meta = std::fs::symlink_metadata(&path);
    // A full file takes no more markers, so one long conversation stays within the read bound.
    if meta.as_ref().is_ok_and(|m| m.len() >= MAX_STATE_BYTES) || !append_marker(&path, marker) {
        return false;
    }
    if meta.is_err() {
        prune_stale(&dir, &path);
    }
    true
}

/// The reminder for a session that has no MCP tools: naming one would cost a failed call.
fn cli_reminder_text(searches: usize, cli: &str) -> String {
    let text = |cli: &str| {
        format!(
            "agy-fast: {searches} shell searches since its last use. Put the next searches and git reads in one command: `{cli} search --text foo --symbol Bar --git \"log -5\"`. Read files with `read_file`."
        )
    };
    let full = text(cli);
    if full.len() < MAX_REMINDER_BYTES {
        return full;
    }
    // Keep a long path if any text can hold it: it means that the bare name is not on `PATH`.
    let short = format!(
        "agy-fast: {searches} shell searches. Batch them: `{cli} search --text foo --git \"log -5\"`."
    );
    if short.len() < MAX_REMINDER_BYTES {
        return short;
    }
    text("agy-fast-mcp --cli")
}

fn reminder_text(searches: usize, cli: &str) -> String {
    let with_cli = format!(
        "agy-fast: {searches} shell searches since its last use. Put the next searches and git reads in one `batch_search` call (`queries`; `cwd` for another repo) and read files with `read_file`. No MCP tools? Run `{cli} search --text foo --git \"log -5\"`."
    );
    if with_cli.len() < MAX_REMINDER_BYTES {
        return with_cli;
    }
    let short_cli =
        format!("agy-fast: {searches} shell searches. Use `batch_search` or `{cli} search`.");
    if short_cli.len() < MAX_REMINDER_BYTES {
        return short_cli;
    }
    format!(
        "agy-fast: {searches} shell searches. Batch next searches and git reads in `batch_search`, and read files with `read_file`."
    )
}

fn workspace_of(payload: &Value) -> PathBuf {
    payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn emit_reminder_telemetry(tool: &str, payload: &Value, started: Instant, emitted: usize) {
    if !crate::utils::telemetry::is_telemetry_enabled(None) {
        return;
    }
    let Some(paths) = crate::utils::telemetry::resolve_telemetry_paths(None) else {
        return;
    };
    let stats = crate::utils::telemetry::CallStats::default();
    let ev = crate::utils::telemetry::build_event(
        crate::utils::telemetry::TelemetrySurface::Hook,
        tool,
        &workspace_of(payload),
        u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
        1,
        0,
        u64::try_from(emitted).unwrap_or(u64::MAX),
        "",
        false,
        &stats,
    );
    crate::utils::telemetry::write_oneshot_event(&ev, &paths);
}

/// Records non-empty stdin read failures (truncation, timeout, malformed JSON) so `routing-hook`
/// never silently goes blind without leaving a diagnostic event.
pub(crate) fn emit_stdin_failure_telemetry(read: &StdinPayloadRead, started: Instant) {
    if matches!(read, StdinPayloadRead::Ok(_) | StdinPayloadRead::Empty) {
        return;
    }
    let Some(failure) = read.failure_diagnostic() else {
        return;
    };
    if !crate::utils::telemetry::is_telemetry_enabled(None) {
        return;
    }
    let Some(paths) = crate::utils::telemetry::resolve_telemetry_paths(None) else {
        return;
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let stats = crate::utils::telemetry::CallStats::default();
    let mut ev = crate::utils::telemetry::build_event(
        crate::utils::telemetry::TelemetrySurface::Hook,
        "routing_hook",
        &cwd,
        u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
        1,
        0,
        0,
        "",
        false,
        &stats,
    );
    ev.ok = false;
    ev.error_code = Some(failure.code.to_owned());
    ev.error_summary = Some(failure.summary);
    crate::utils::telemetry::write_oneshot_event(&ev, &paths);
}

/// Prints one system message and records it as an event of `tool`.
fn inject(tool: &str, text: &str, payload: &Value, started: Instant) -> String {
    let response = json!({
        "injectSteps": [{ "systemMessage": { "systemMessage": text } }]
    });
    let line = format!("{response}\n");
    emit_reminder_telemetry(tool, payload, started, line.len());
    line
}

/// The notice about a large context, when it is due.
fn notify_large_context(
    payload: &Value,
    conversation: &str,
    state_dir: Option<&Path>,
    markers: &[u8],
    started: Instant,
) -> Option<String> {
    let step = context_notice::step(markers, context_notice::tokens(payload));
    match step {
        // Recorded before it is shown, so a failed write cannot repeat it every call.
        context_notice::Step::Notify(tokens) => {
            let cursor_path = state_dir.map(|dir| dir.join(format!("{conversation}.ctx")));
            // A subagent or a one-shot run has nobody who could act on it.
            if is_subagent_session(payload)
                || !context_notice::user_came_back(payload, cursor_path.as_deref())
            {
                return None;
            }
            record(conversation, context_notice::NOTICED).then(|| {
                let text = context_notice::text(tokens);
                inject("context_notice", &text, payload, started)
            })
        }
        context_notice::Step::Rearm => {
            record(conversation, context_notice::REARMED);
            None
        }
        context_notice::Step::Nothing => None,
    }
}

fn pre_invocation(payload: &Value, conversation: &str, started: Instant) -> String {
    // First, so that a user who turned the messages off does not pay for reading the transcript.
    if !reminders_enabled() {
        return EMPTY.into();
    }
    let dir = state_dir(false);
    let state = dir.as_ref().map(|d| d.join(conversation));
    let markers = match state
        .as_ref()
        .map(|path| read_regular_file_nofollow_bounded(path, MAX_STATE_BYTES, true))
    {
        Some(Ok(markers)) => markers,
        None => Vec::new(),
        Some(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        // Without the markers, a message could repeat on every turn.
        Some(Err(_)) => return EMPTY.into(),
    };
    if u64::try_from(markers.len()).map_or(true, |n| n >= MAX_STATE_BYTES) {
        return EMPTY.into();
    }
    if let Some(notice) =
        notify_large_context(payload, conversation, dir.as_deref(), &markers, started)
    {
        return notice;
    }
    let Some(path) = state else {
        return EMPTY.into();
    };
    let t = tally(&markers);
    if !is_due(t) {
        return EMPTY.into();
    }
    // A refused call ends a headless run, so a session that can get one gets no advice to try. An
    // earlier call proves nothing: outside plan mode, a headless run approves it without a rule.
    if plan_mode::may_refuse_calls(payload) {
        return EMPTY.into();
    }
    // Record the reminder before showing it, so a failed write cannot repeat it every call.
    if !append_marker(&path, REMINDED) {
        return EMPTY.into();
    }
    let cli = resolve_swarm_cli_command(&default_plugin_root(), None);
    let session_used_mcp = markers.contains(&AGY_FAST_MCP);
    let lacks_mcp = !session_used_mcp
        && payload
            .get("transcriptPath")
            .and_then(Value::as_str)
            .is_some_and(|p| {
                cli_session_may_lack_mcp(Path::new(p), Instant::now() + MCP_CHECK_BUDGET)
            });
    let text = if lacks_mcp {
        cli_reminder_text(t.since, &cli)
    } else {
        reminder_text(t.since, &cli)
    };
    inject("routing_reminder", &text, payload, started)
}

/// Handles one hook call and returns the single JSON line to print.
#[must_use]
pub fn routing_hook_response(payload: Option<&Value>, started: Instant) -> String {
    let Some(payload) = payload.filter(|p| p.is_object()) else {
        return EMPTY.into();
    };
    let Some(conversation) = conversation_id(payload) else {
        return EMPTY.into();
    };
    match payload.get("hookEventName").and_then(Value::as_str) {
        Some("PostToolUse") => {
            if post_tool_failed(payload) {
                return EMPTY.into();
            }
            let marker = match payload.get("toolCall").map_or(Observed::Other, observe) {
                Observed::Search => Some(SEARCH),
                Observed::AgyFastCli => Some(AGY_FAST),
                Observed::AgyFastMcp => Some(AGY_FAST_MCP),
                Observed::Other => None,
            };
            if let Some(marker) = marker
                && reminders_enabled()
            {
                record(conversation, marker);
            }
            EMPTY.into()
        }
        Some("PreInvocation") => pre_invocation(payload, conversation, started),
        _ => EMPTY.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn markers(s: &str) -> Tally {
        tally(s.as_bytes())
    }

    #[test]
    fn thresholds_double_and_stop_after_three_reminders() {
        assert!(!is_due(markers("ss")));
        assert!(is_due(markers("sss")));
        assert!(!is_due(markers("sssrsssss")));
        assert!(is_due(markers("sssrssssss")));
        assert!(!is_due(markers(&format!(
            "sssr{}r{}",
            "s".repeat(6),
            "s".repeat(11)
        ))));
        assert!(is_due(markers(&format!(
            "sssr{}r{}",
            "s".repeat(6),
            "s".repeat(12)
        ))));
        let capped = format!(
            "sssr{}r{}r{}",
            "s".repeat(6),
            "s".repeat(12),
            "s".repeat(500)
        );
        assert!(!is_due(markers(&capped)), "no fourth reminder");
    }

    #[test]
    fn agy_fast_use_resets_the_count_but_not_the_reminders() {
        assert_eq!(
            markers("ssas"),
            Tally {
                since: 1,
                reminders: 0
            }
        );
        assert_eq!(
            markers("sssrssa"),
            Tally {
                since: 0,
                reminders: 1
            }
        );
        assert_eq!(
            markers("s?x s"),
            Tally {
                since: 2,
                reminders: 0
            },
            "unknown bytes are ignored"
        );
    }

    #[test]
    fn observes_searches_agy_fast_calls_and_nothing_else() {
        let run =
            |cmd: &str| observe(&json!({"name": "run_command", "args": {"CommandLine": cmd}}));
        assert_eq!(run("rg -n foo src"), Observed::Search);
        assert_eq!(
            run("cd app && git grep -n -E 'pub fn' src"),
            Observed::Search
        );
        assert_eq!(run("git log --oneline -5"), Observed::Search);
        assert_eq!(run("rg -n foo src | head -20"), Observed::Search);
        assert_eq!(run("rg -n foo src; rg -n bar src"), Observed::Other);
        assert_eq!(run("cargo test --locked"), Observed::Other);
        assert_eq!(run("cargo fmt && grep -n x Cargo.toml"), Observed::Other);
        assert_eq!(run("rg 'agy-fast --cli' README.md"), Observed::Search);
        assert_eq!(run("rg 'agy-fast-mcp --cli search' src"), Observed::Search);
        assert_eq!(
            run("\"/opt/x/agy-fast-mcp\" --cli search --text a"),
            Observed::AgyFastCli
        );
        assert_eq!(
            run("agy-fast --cli outline src/lib.rs"),
            Observed::AgyFastCli
        );
        let mcp = |args: Value| observe(&json!({"name": "mcp_tool", "args": args}));
        assert_eq!(
            mcp(json!({"ServerName": "agy-fast_fast", "ToolName": "batch_search"})),
            Observed::AgyFastMcp
        );
        // Transcripts name the same step `call_mcp_tool`, with its arguments under `Arguments`.
        assert_eq!(
            observe(&json!({"name": "call_mcp_tool", "args": {
                "ServerName": "agy-fast_fast", "ToolName": "batch_search", "Arguments": {"queries": []}
            }})),
            Observed::AgyFastMcp
        );
        assert_eq!(
            observe(&json!({"name": "mcp_agy-fast_fast_batch_search", "args": {}})),
            Observed::AgyFastMcp
        );
        assert_eq!(
            mcp(json!({"ServerName": "github", "ToolName": "search"})),
            Observed::Other
        );
        // Arbitrary argument values containing "agy-fast" or "fast" on another MCP server must not
        // falsely match agy-fast or reset search reminders.
        assert_eq!(
            mcp(json!({"ServerName": "github", "ToolName": "search", "query": "agy-fast"})),
            Observed::Other
        );
        assert_eq!(
            mcp(json!({"ServerName": "context7", "ToolName": "query-docs", "mode": "fast"})),
            Observed::Other
        );
        assert_eq!(
            mcp(json!({"ServerName": "fast", "ToolName": "batch_search"})),
            Observed::AgyFastMcp
        );
        assert_eq!(
            observe(&json!({
                "name": "call_mcp_tool",
                "isError": true,
                "args": {"ServerName": "agy-fast_fast", "ToolName": "batch_search"}
            })),
            Observed::Other
        );
        assert_eq!(
            observe(&json!({
                "name": "mcp_agy-fast_fast_batch_search",
                "status": "ERROR",
                "args": {}
            })),
            Observed::Other
        );
        assert_eq!(
            observe(&json!({"name": "view_file", "args": {}})),
            Observed::Other
        );
        assert_eq!(observe(&json!({"name": "run_command"})), Observed::Other);
    }

    #[test]
    fn conversation_ids_must_be_plain_identifiers() {
        let id = |v: &str| conversation_id(&json!({"conversationId": v})).map(str::to_owned);
        assert_eq!(
            id("c0ffee00-0000-4000-8000-0000000000aa").as_deref(),
            Some("c0ffee00-0000-4000-8000-0000000000aa")
        );
        for bad in ["", "../x", "a/b", "a\\b", "a.b", "x y", &"x".repeat(129)] {
            assert_eq!(id(bad), None, "{bad:?}");
        }
        assert_eq!(conversation_id(&json!({"conversationId": 7})), None);
    }

    #[test]
    fn reminder_stays_short_even_with_a_long_cli_path() {
        let long = format!("\"/{}/agy-fast-mcp\" --cli", "d".repeat(300));
        let text = reminder_text(12, &long);
        assert!(text.len() < MAX_REMINDER_BYTES, "{}", text.len());
        assert!(text.contains("12 shell searches"));
        assert!(text.contains(&long));

        let ultra_long = format!("\"/{}/agy-fast-mcp\" --cli", "d".repeat(420));
        let fallback = reminder_text(12, &ultra_long);
        assert!(fallback.len() < MAX_REMINDER_BYTES, "{}", fallback.len());
        assert!(fallback.contains("batch_search"));
        assert!(!fallback.contains("agy-fast-mcp --cli"));

        // The CLI-only text also keeps a long path while it fits, because the bare name may not be
        // on `PATH`.
        for (cli, shown) in [
            ("agy-fast-mcp --cli", "agy-fast-mcp --cli"),
            (long.as_str(), long.as_str()),
            (ultra_long.as_str(), "agy-fast-mcp --cli"),
        ] {
            let text = cli_reminder_text(12, cli);
            assert!(text.len() < MAX_REMINDER_BYTES, "{}: {text}", text.len());
            assert!(text.contains(&format!("`{shown} search ")), "{text}");
            assert!(!text.contains("batch_search"), "{text}");
        }
    }

    #[test]
    fn non_object_payloads_and_unknown_events_are_no_ops() {
        let now = Instant::now();
        assert_eq!(routing_hook_response(None, now), EMPTY);
        assert_eq!(routing_hook_response(Some(&json!([1])), now), EMPTY);
        let unknown = json!({"hookEventName": "Stop", "conversationId": "abc"});
        assert_eq!(routing_hook_response(Some(&unknown), now), EMPTY);
    }

    #[test]
    fn s2_prune_stale_evicts_past_256_entries_and_gates_daily_stamp()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let now = SystemTime::now();
        let stale_mtime = now
            .checked_sub(STATE_TTL + Duration::from_secs(3600))
            .ok_or("failed to compute stale mtime")?;

        for i in 0..300u32 {
            std::fs::write(dir.join(format!("fresh_{i:03}")), b"s")?;
        }
        let stale_path = dir.join("zzz_stale");
        {
            let f = std::fs::File::create(&stale_path)?;
            f.set_times(std::fs::FileTimes::new().set_modified(stale_mtime))?;
        }
        let keep_path = dir.join("keep_stale");
        {
            let f = std::fs::File::create(&keep_path)?;
            f.set_times(std::fs::FileTimes::new().set_modified(stale_mtime))?;
        }

        assert_eq!(
            prune_stale_while(dir, &keep_path, now, || true),
            PruneOutcome::Swept
        );
        assert!(
            !stale_path.exists(),
            "stale file past entry 256 must be pruned"
        );
        assert!(keep_path.exists(), "keep path must not be deleted");
        assert!(dir.join(PRUNE_STAMP_FILE).exists());

        // Within 24 h the stamp short-circuits without scanning.
        let later_stale = dir.join("zzz_stale_2");
        {
            let f = std::fs::File::create(&later_stale)?;
            f.set_times(std::fs::FileTimes::new().set_modified(stale_mtime))?;
        }
        assert_eq!(
            prune_stale_while(dir, &keep_path, now + Duration::from_secs(60), || true,),
            PruneOutcome::SkippedFreshStamp
        );
        assert!(
            later_stale.exists(),
            "daily stamp should skip immediate rescan"
        );

        // After 24 h the next sweep runs and deletes the newly stale file.
        assert_eq!(
            prune_stale_while(
                dir,
                &keep_path,
                now + Duration::from_secs(PRUNE_INTERVAL_SECS + 60),
                || true,
            ),
            PruneOutcome::Swept
        );
        assert!(
            !later_stale.exists(),
            "stale file must be pruned after 24 h"
        );
        Ok(())
    }

    /// Writes `count` state files that are old enough to remove.
    fn write_stale(dir: &Path, count: usize, now: SystemTime) -> std::io::Result<()> {
        let modified = now - STATE_TTL - Duration::from_secs(3600);
        for i in 0..count {
            std::fs::File::create(dir.join(format!("stale_{i:04}")))?.set_modified(modified)?;
        }
        Ok(())
    }

    fn count_state_files(dir: &Path) -> std::io::Result<usize> {
        let names = std::fs::read_dir(dir)?.flatten().map(|e| e.file_name());
        Ok(names.filter(|n| n != PRUNE_STAMP_FILE).count())
    }

    #[test]
    fn s2_prune_goes_on_after_the_checked_files_even_if_a_sweep_was_killed()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = SystemTime::now();
        let secs = now.duration_since(UNIX_EPOCH)?.as_secs();
        let expired = secs - PRUNE_IN_PROGRESS_LEASE_SECS;
        // The sweep trusts the count, so files that it skips stay although they are stale.
        for (stamp, left) in [
            (format!("in_progress:{secs}:4"), 10),
            (format!("in_progress:{expired}:4"), 4),
            (format!("resume:{secs}:4"), 4),
            (format!("resume:{secs}:400"), 10),
            ("resume:not-a-number".to_owned(), 0),
        ] {
            let tmp = tempfile::tempdir()?;
            let dir = tmp.path();
            write_stale(dir, 10, now)?;
            std::fs::write(dir.join(PRUNE_STAMP_FILE), &stamp)?;
            prune_stale_while(dir, &dir.join("keep"), now, || true);
            assert_eq!(count_state_files(dir)?, left, "{stamp}");
            if left < 10 {
                assert_eq!(
                    read_prune_stamp(dir),
                    None,
                    "{stamp}: finished, small directory"
                );
            }
        }
        Ok(())
    }

    /// Runs one sweep that has time for `files` listed files.
    fn sweep(dir: &Path, now: SystemTime, files: usize) -> Option<PruneStamp> {
        let mut left = files;
        prune_stale_while(dir, &dir.join("fresh_000"), now, || {
            let has_time = left > 0;
            left = left.saturating_sub(1);
            has_time
        });
        read_prune_stamp(dir)
    }

    #[test]
    fn s2_prune_short_sweeps_go_on_and_finish_the_directory()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let now = SystemTime::now();
        for i in 0..150u32 {
            std::fs::write(dir.join(format!("fresh_{i:03}")), b"s")?;
        }
        write_stale(dir, 50, now)?;

        let Some(PruneStamp::Resume { checked }) = sweep(dir, now, 160) else {
            return Err("the first sweep must end early".into());
        };
        let removed = 200 - count_state_files(dir)?;
        assert_eq!(checked + removed, 160);
        let mut sweeps = 1;
        while !matches!(sweep(dir, now, 160), Some(PruneStamp::Done(_))) {
            sweeps += 1;
            assert!(sweeps < 20, "short sweeps must finish");
        }
        assert_eq!(count_state_files(dir)?, 150);
        Ok(())
    }

    #[test]
    fn s2_prune_keeps_its_position_in_a_stall_and_never_gets_stuck()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let now = SystemTime::now();
        write_stale(dir, 100, now)?;
        std::fs::write(dir.join(PRUNE_STAMP_FILE), "resume:1:70")?;

        assert_eq!(sweep(dir, now, 0), Some(PruneStamp::Resume { checked: 70 }));
        // 20 listed files never reach file 70, so the sweep after that begins with the first file.
        assert_eq!(sweep(dir, now, 20), Some(PruneStamp::Resume { checked: 0 }));
        assert_eq!(count_state_files(dir)?, 100);
        sweep(dir, now, 20);
        assert!(count_state_files(dir)? <= 81);
        Ok(())
    }
}

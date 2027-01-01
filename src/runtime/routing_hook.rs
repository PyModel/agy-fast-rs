//! `routing-hook`: keeps long sessions on agy-fast.
//!
//! Live sessions call agy-fast early and then drift back to shell searches or native file-tool
//! streaks. On `PostToolUse` the hook records each pure read-only shell search (single or chained,
//! with zero mutating/write segments) and each agy-fast call in a per-conversation marker file. On
//! `PreInvocation` it injects one short system message once the searches since the last agy-fast
//! call or reminder cross a threshold that doubles after every reminder, or when the bounded
//! recent transcript tail shows a consecutive native `read_file` (3+) or `edit_file` (2+) streak.
//! In a trial build, each compaction allows one more after three reminders, for shell searches only
//! (`rearm`, `trial`).
//! The same event carries one notice about a large context (`context_notice`). On `PreToolUse` it gives
//! new swarm workers the CLI commands (`swarm_brief`). Every path fails open with `{}`: a hint must
//! never stop or slow a turn.

mod anchor;
mod prune;
mod rearm;
mod streak;
mod swarm_brief;
mod trial;
mod workspace;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::phase2::benchmark::core::{count_readonly_searches, is_agy_fast_cli_command};
use crate::runtime::context_notice;
use crate::runtime::mcp_server_core::default_plugin_root;
use crate::runtime::session_start::StdinPayloadRead;
use crate::utils::cli_skills::cli_session_may_lack_mcp;
use crate::utils::env_flags::parse_bool_value;
use crate::utils::fs_utils::{
    create_strict_dir_0700, open_append_nofollow, read_regular_file_nofollow_bounded,
    resolve_agy_fast_cache_dir, verify_real_dir_owned,
};
use crate::utils::mcp_identity::LAZY_CALL;
use crate::utils::plan_mode::PlanAccess;
use crate::utils::saved_settings::saved_setting;
use crate::utils::session_workspace::is_subagent_session;
use crate::utils::swarm_rules::resolve_swarm_cli_command;
use crate::utils::telemetry::HookOutcome;

pub(super) use prune::finish_sweep;
use workspace::{ObservedAgyFastCall, observed_agy_fast_call, workspace_of};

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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Tally {
    since: usize,
    reminders: usize,
    /// The context was compacted after the last reminder.
    compacted: bool,
    /// Reminders after a compaction since the last agy-fast call.
    ignored: usize,
}

fn tally(markers: &[u8]) -> Tally {
    let mut t = Tally::default();
    for &marker in markers {
        match marker {
            SEARCH => t.since += 1,
            AGY_FAST | AGY_FAST_MCP => {
                t.since = 0;
                t.ignored = 0;
            }
            REMINDED | trial::WITHHELD => {
                t.since = 0;
                t.compacted = false;
                if t.reminders >= MAX_REMINDERS {
                    t.ignored += 1;
                }
                t.reminders += 1;
            }
            rearm::COMPACTED => t.compacted = true,
            rearm::RESTARTED => t.compacted = false,
            _ => {}
        }
    }
    t
}

fn is_due(t: Tally) -> bool {
    let (allowed, first, doublings) = if t.reminders < MAX_REMINDERS {
        (true, FIRST_THRESHOLD, t.reminders)
    } else {
        (t.compacted, rearm::REARM_THRESHOLD, t.ignored)
    };
    let threshold = u32::try_from(doublings)
        .ok()
        .and_then(|shift| 1_usize.checked_shl(shift))
        .map_or(usize::MAX, |factor| first.saturating_mul(factor));
    allowed && t.since >= threshold
}

fn is_error_status(val: &Value) -> bool {
    val.get("isError").and_then(Value::as_bool) == Some(true)
        || val
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("error") || s.eq_ignore_ascii_case("denied"))
}

fn post_tool_outcomes(payload: &Value) -> impl Iterator<Item = &Value> {
    std::iter::once(payload).chain(
        ["toolCall", "toolResponse", "toolResult"]
            .into_iter()
            .filter_map(|key| payload.get(key)),
    )
}

fn has_error_field(outcome: &Value, routing: Observed) -> bool {
    match outcome.get("error") {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::String(s)) => match s.trim() {
            "" => false,
            "exit status 1" if routing == Observed::Search => false,
            _ => true,
        },
        Some(Value::Bool(true)) => true,
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Array(arr)) => !arr.is_empty(),
        Some(Value::Number(n)) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
    }
}

// Inspect only host outcome wrappers. Tool arguments can contain error-like
// data. Antigravity CLI 1.6.5 `PostToolUse` stdin sends top-level `error` only
// on failure and omits tool results/status, so missing outcome fields remain
// `HookOutcome::Unknown` rather than guessing `Success`.
fn observed_outcome(payload: &Value, routing: Observed) -> HookOutcome {
    let mut success = false;
    let mut malformed = false;
    for result in post_tool_outcomes(payload)
        .flat_map(|outer| std::iter::once(outer).chain(outer.get("result")))
    {
        if has_error_field(result, routing) {
            return HookOutcome::Failed;
        }
        if let Some(status) = result.get("status").and_then(Value::as_str).map(str::trim) {
            if [
                "failed",
                "error",
                "denied",
                "blocked",
                "cancelled",
                "canceled",
                "timeout",
                "timed_out",
            ]
            .iter()
            .any(|s| status.eq_ignore_ascii_case(s))
            {
                return HookOutcome::Failed;
            }
            success |= ["success", "succeeded", "ok"]
                .iter()
                .any(|s| status.eq_ignore_ascii_case(s));
        }
        for (key, positive) in [
            ("success", true),
            ("ok", true),
            ("isError", false),
            ("is_error", false),
        ] {
            match result.get(key) {
                None | Some(Value::Null) => {}
                Some(Value::Bool(value)) if *value == positive => success = true,
                Some(Value::Bool(_)) => return HookOutcome::Failed,
                Some(_) => malformed = true,
            }
        }
        for code in ["exitCode", "exit_code"]
            .iter()
            .filter_map(|k| result.get(k))
        {
            match code {
                Value::Null => {}
                Value::Number(n) => match n.as_f64() {
                    Some(0.0) => success = true,
                    Some(1.0) if routing == Observed::Search => {}
                    Some(value) if value.fract() == 0.0 => return HookOutcome::Failed,
                    _ => malformed = true,
                },
                Value::String(s) => match s.trim().parse::<i64>() {
                    Ok(0) => success = true,
                    Ok(1) if routing == Observed::Search => {}
                    Ok(_) => return HookOutcome::Failed,
                    Err(_) => malformed = true,
                },
                _ => malformed = true,
            }
        }
    }
    if success && !malformed {
        HookOutcome::Success
    } else {
        HookOutcome::Unknown
    }
}

fn observe(tool_call: &Value, workspace: &Path) -> (Observed, Option<ObservedAgyFastCall>) {
    let attribution = observed_agy_fast_call(tool_call, workspace);
    if is_error_status(tool_call) {
        return (Observed::Other, attribution);
    }
    let args = tool_call.get("args");
    let marker = match tool_call.get("name").and_then(Value::as_str) {
        Some("run_command") => {
            let Some(cmd) = args
                .and_then(|a| a.get("CommandLine").or_else(|| a.get("commandLine")))
                .and_then(Value::as_str)
            else {
                return (Observed::Other, attribution);
            };
            if is_agy_fast_cli_command(cmd) {
                Observed::AgyFastCli
            } else if count_readonly_searches(cmd) >= 1 {
                Observed::Search
            } else {
                Observed::Other
            }
        }
        _ if attribution.is_some() => Observed::AgyFastMcp,
        _ => Observed::Other,
    };
    (marker, attribution)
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

fn record_in_dir(dir: &Path, conversation: &str, marker: u8) -> bool {
    let path = dir.join(conversation);
    let meta = std::fs::symlink_metadata(&path);
    // A full file takes no more markers, so one long conversation stays within the read bound.
    if meta.as_ref().is_ok_and(|m| m.len() >= MAX_STATE_BYTES) || !append_marker(&path, marker) {
        return false;
    }
    if meta.is_err() {
        prune::prune_stale(dir, &path);
    }
    true
}

/// Adds a marker and says whether it was written.
fn record(conversation: &str, marker: u8) -> bool {
    let Some(dir) = state_dir(true) else {
        return false;
    };
    record_in_dir(&dir, conversation, marker)
}

/// The reminder for a session that has no MCP tools: naming one would cost a failed call.
fn cli_reminder_text(searches: usize, cli: &str) -> String {
    let text = |cli: &str| {
        format!(
            "agy-fast: {searches} shell searches since its last use. If allowed, batch searches and git reads: `{cli} search --text foo --symbol Bar --git \"log -5\"`. Read files with `read_file`."
        )
    };
    let full = text(cli);
    if full.len() < MAX_REMINDER_BYTES {
        return full;
    }
    // Keep a long path if any text can hold it: it means that the bare name is not on `PATH`.
    let short = format!(
        "agy-fast: {searches} shell searches. If allowed: `{cli} search --text foo --git \"log -5\"`."
    );
    if short.len() < MAX_REMINDER_BYTES {
        return short;
    }
    text("agy-fast-mcp --cli")
}

fn reminder_text(searches: usize, cli: &str) -> String {
    let with_cli = format!(
        "agy-fast: {searches} shell searches since its last use. Batch independent searches and git reads in one `batch_search` call (queries, cwd). {LAZY_CALL} If MCP is absent and shell allowed: `{cli} search --text foo --git \"log -5\"`."
    );
    if with_cli.len() < MAX_REMINDER_BYTES {
        return with_cli;
    }
    let prefix = format!("agy-fast: {searches} shell searches. Use `batch_search`.");
    let fallback = format!("No MCP, shell allowed? `{cli} search`.");
    let short = format!("{prefix} {LAZY_CALL} {fallback}");
    if short.len() < MAX_REMINDER_BYTES {
        return short;
    }
    let minimal = format!("agy-fast: {searches} shell searches. batch_search. {fallback}");
    if minimal.len() < MAX_REMINDER_BYTES {
        return minimal;
    }
    format!(
        "agy-fast: {searches} shell searches. Batch independent searches and git reads in one `batch_search` call. {LAZY_CALL}"
    )
}

fn emit_hook_tool_attribution(
    payload: &Value,
    observed: &ObservedAgyFastCall,
    outcome: HookOutcome,
) {
    let Some(paths) = crate::utils::telemetry::writer::oneshot_paths() else {
        return;
    };
    let attr = crate::utils::telemetry::EventAttribution::from_hook_payload(payload, None);
    let mut ev = crate::utils::telemetry::TelemetryEvent::hook_attribution(
        &observed.workspace,
        observed.tool,
        observed.surface,
        &attr,
    );
    ev.observed_outcome = Some(outcome);
    ev.ok = outcome != HookOutcome::Failed;
    crate::utils::telemetry::write_oneshot_event(&ev, &paths);
}

fn emit_reminder_telemetry(tool: &str, payload: &Value, started: Instant, emitted: usize) {
    let Some(paths) = crate::utils::telemetry::writer::oneshot_paths() else {
        return;
    };
    let stats = crate::utils::telemetry::CallStats::default();
    let mut ev = crate::utils::telemetry::build_event(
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
    let attr = crate::utils::telemetry::EventAttribution::from_hook_payload(payload, None);
    ev.apply_attribution(&attr);
    crate::utils::telemetry::write_oneshot_event(&ev, &paths);
}

/// Records non-empty stdin read failures (truncation, timeout, malformed JSON) so `routing-hook`
/// never silently goes blind without leaving a diagnostic event.
pub(crate) fn emit_stdin_failure_telemetry(read: &StdinPayloadRead, started: Instant) {
    if matches!(
        read,
        StdinPayloadRead::Ok(_) | StdinPayloadRead::Empty { .. }
    ) {
        return;
    }
    let Err(failure) = read.payload() else {
        return;
    };
    let Some(paths) = crate::utils::telemetry::writer::oneshot_paths() else {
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

fn session_lacks_mcp(payload: &Value, markers: &[u8]) -> bool {
    let session_used_mcp = markers.contains(&AGY_FAST_MCP);
    !session_used_mcp
        && streak::transcript_path(payload)
            .is_some_and(|p| cli_session_may_lack_mcp(p, Instant::now() + MCP_CHECK_BUDGET))
}

/// Whether a compaction of this transcript still allows a reminder. `recorded` says that the
/// markers have one.
fn compaction_is_unused(dir: &Path, conversation: &str, payload: &Value, recorded: bool) -> bool {
    match rearm::change_since_baseline(dir, conversation, payload) {
        rearm::Change::None => recorded,
        rearm::Change::Compacted => recorded || record_in_dir(dir, conversation, rearm::COMPACTED),
        rearm::Change::Restarted => {
            // The marker goes first: with a new baseline, the old compaction would look valid.
            if !recorded || record_in_dir(dir, conversation, rearm::RESTARTED) {
                rearm::set_baseline(dir, conversation, payload);
            }
            false
        }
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
    let mut t = tally(&markers);
    if t.reminders >= MAX_REMINDERS {
        // A release build also ignores the marker that an earlier trial build recorded.
        t.compacted = trial::ENABLED
            && dir
                .as_deref()
                .is_some_and(|dir| compaction_is_unused(dir, conversation, payload, t.compacted));
    }
    if is_due(t) {
        let Some(dir) = dir.as_deref() else {
            return EMPTY.into();
        };
        // A refused call ends a headless run, so a session that can get one gets no advice to try.
        // An earlier call proves nothing: outside plan mode, a headless run approves it without a
        // rule.
        if !PlanAccess::detect(payload).suggest_reads() {
            return EMPTY.into();
        }
        let arm = (trial::ENABLED && t.reminders >= MAX_REMINDERS).then(trial::Arm::draw);
        let withheld = arm == Some(trial::Arm::Withheld);
        let marker = if withheld { trial::WITHHELD } else { REMINDED };
        // Use the compaction up first. If that fails, the same one could allow another reminder.
        let position = trial::ENABLED
            .then(|| rearm::set_baseline(dir, conversation, payload))
            .flatten();
        if t.reminders >= MAX_REMINDERS && position.is_none() {
            return EMPTY.into();
        }
        // Record the reminder before showing it, so a failed write cannot repeat it every call.
        if !record_in_dir(dir, conversation, marker) {
            return EMPTY.into();
        }
        if let Some(arm) = arm {
            trial::log(dir, conversation, payload, arm, t.since, position, started);
        }
        if withheld {
            return EMPTY.into();
        }
        let cli = resolve_swarm_cli_command(&default_plugin_root(), None);
        let text = if session_lacks_mcp(payload, &markers) {
            cli_reminder_text(t.since, &cli)
        } else {
            reminder_text(t.since, &cli)
        };
        return inject("routing_reminder", &text, payload, started);
    }

    if t.reminders >= MAX_REMINDERS {
        return EMPTY.into();
    }

    let Some(due) = streak::detect_due_streak(payload, dir.as_deref(), conversation, t.reminders)
    else {
        return EMPTY.into();
    };
    let access = PlanAccess::detect(payload);
    if !access.suggest_reads()
        || (due.kind == streak::StreakKind::Edit && access != PlanAccess::Normal)
    {
        return EMPTY.into();
    }
    // Record the reminder before showing it, so a failed write cannot repeat it every call.
    // Call `state_dir(true)` once before writing so existing Unix `0500` routing dirs still get
    // repaired to `0700`, then reuse that single resolved directory for both marker and anchor.
    let Some(anchor_dir) = state_dir(true) else {
        return EMPTY.into();
    };
    if !record_in_dir(&anchor_dir, conversation, REMINDED) {
        return EMPTY.into();
    }
    streak::save_anchor(&anchor_dir, conversation, due.next_anchor);
    if trial::ENABLED {
        rearm::set_baseline(&anchor_dir, conversation, payload);
    }
    let cli = resolve_swarm_cli_command(&default_plugin_root(), None);
    let text = streak::reminder_text(due, &cli, session_lacks_mcp(payload, &markers));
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
            let Some(call) = payload.get("toolCall") else {
                return EMPTY.into();
            };
            let (routing, attribution) = observe(call, &workspace_of(payload));
            // Search exit 1 can mean no matches. Explicit errors still take precedence.
            let outcome = observed_outcome(payload, routing);
            if let Some(observed) = attribution {
                emit_hook_tool_attribution(payload, &observed, outcome);
            }
            if outcome == HookOutcome::Failed {
                return EMPTY.into();
            }
            let marker = match routing {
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
        Some("PreToolUse") => swarm_brief::pre_tool_use(payload, started),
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
    fn a_compaction_allows_one_more_reminder_and_the_gap_doubles_while_ignored() {
        let used = "sssrssssssrssssssssssssr";
        let after = |tail: &str| is_due(markers(&format!("{used}{tail}")));
        let s = |n: usize| "s".repeat(n);
        assert!(!after(&s(500)), "no compaction");
        assert!(!after(&format!("p{}", s(11))));
        assert!(after(&format!("p{}", s(12))));
        assert!(after(&format!("{}p", s(12))), "searches before it count");
        let one = format!("p{}r", s(12));
        assert!(!after(&format!("{one}{}", s(500))), "one per compaction");
        let two_unused = format!("pp{}r{}", s(12), s(500));
        assert!(!after(&two_unused), "unused ones do not add up");
        assert!(!after(&format!("{one}p{}", s(23))), "ignored once");
        assert!(after(&format!("{one}p{}", s(24))));
        assert!(after(&format!("{one}sap{}", s(12))), "used again");
        assert!(!after(&format!("{one}p{}a{}", s(24), s(11))));
        let withheld = one.replace('r', "w");
        assert!(!after(&format!("{withheld}p{}", s(23))));
        assert!(after(&format!("{withheld}p{}", s(24))));
        let many = format!("{}p{}", "r".repeat(200), s(500));
        assert!(!after(&many), "no overflow");
        assert!(!after(&format!("p{}q", s(12))), "its transcript is gone");
        assert!(after(&format!("p{}qp", s(12))));
        assert!(
            !is_due(markers("sspp")),
            "the first reminders keep their rule"
        );
    }

    #[test]
    fn agy_fast_use_resets_the_count_but_not_the_reminders() {
        assert_eq!(
            markers("ssas"),
            Tally {
                since: 1,
                reminders: 0,
                ..Tally::default()
            }
        );
        assert_eq!(
            markers("sssrssa"),
            Tally {
                since: 0,
                reminders: 1,
                ..Tally::default()
            }
        );
        assert_eq!(
            markers("s?x s"),
            Tally {
                since: 2,
                reminders: 0,
                ..Tally::default()
            },
            "unknown bytes are ignored"
        );
    }

    #[test]
    fn observes_searches_agy_fast_calls_and_nothing_else() {
        let observe = |call: &Value| observe(call, Path::new(".")).0;
        let run =
            |cmd: &str| observe(&json!({"name": "run_command", "args": {"CommandLine": cmd}}));
        assert_eq!(run("rg -n foo src"), Observed::Search);
        assert_eq!(
            run("cd app && git grep -n -E 'pub fn' src"),
            Observed::Search
        );
        assert_eq!(run("git log --oneline -5"), Observed::Search);
        assert_eq!(run("rg -n foo src | head -20"), Observed::Search);
        assert_eq!(run("rg -n foo src; rg -n bar src"), Observed::Search);
        assert_eq!(run("rg -n foo src && rg -n bar src"), Observed::Search);
        assert_eq!(run("git status --short && rg -n foo src"), Observed::Search);
        assert_eq!(run("rg -n foo src > out.txt"), Observed::Other);
        assert_eq!(run("rg -n foo src | tee out.txt"), Observed::Other);
        assert_eq!(run("rg -n foo src && rm -f tmp"), Observed::Other);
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
    fn shortened_search_hint_preserves_permission_and_discovery() {
        let cli = format!("/{} --cli", "d".repeat(114));
        let text = reminder_text(3, &cli);
        assert!(text.contains(&cli) && text.contains(LAZY_CALL), "{text}");
        assert!(text.contains("MCP") && text.contains("allowed"), "{text}");
        assert!(text.len() < MAX_REMINDER_BYTES);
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
    fn observed_outcome_matches_agy_1_6_5_post_tool_use_contract() {
        // Antigravity CLI 1.6.5 PostToolUse omits tool results and sends top-level `error` only
        // when the tool fails.
        let omitted = json!({
            "hookEventName": "PostToolUse",
            "conversationId": "c0ffee00-0000-4000-8000-000000000001",
            "stepIdx": 5,
            "toolCall": {
                "id": "toolu_01",
                "name": "mcp_agy-fast_fast_batch_search",
                "args": {}
            }
        });
        assert_eq!(
            observed_outcome(&omitted, Observed::AgyFastMcp),
            HookOutcome::Unknown
        );

        let failed = json!({
            "hookEventName": "PostToolUse",
            "conversationId": "c0ffee00-0000-4000-8000-000000000001",
            "stepIdx": 5,
            "error": "exit status 1",
            "toolCall": {
                "id": "toolu_01",
                "name": "run_command",
                "args": {"CommandLine": "agy-fast-mcp --cli search --text x"}
            }
        });
        assert_eq!(
            observed_outcome(&failed, Observed::AgyFastMcp),
            HookOutcome::Failed
        );
    }
}

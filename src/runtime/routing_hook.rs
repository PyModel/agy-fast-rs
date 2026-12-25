//! `routing-hook`: keeps long sessions on agy-fast.
//!
//! Live sessions call agy-fast early and then drift back to shell searches. On `PostToolUse` the
//! hook records each lone read-only shell search (the `benchmark analyze` definition, one search per
//! pipeline) and each agy-fast call in a per-conversation marker file. A script with two or more
//! searches is batched already, so it does not count. On `PreInvocation` it injects one short system
//! message once the searches since the last agy-fast call or reminder cross a threshold that
//! doubles after every reminder. The same event carries one notice about a large context
//! (`context_notice`). Every path fails open with `{}`: a hint must never stop or slow a turn.

mod prune;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::phase2::benchmark::core::{
    EnvHomeOverride, EnvVarState, count_readonly_searches,
    extract_guaranteed_agy_fast_cli_invocation, is_agy_fast_cli_command,
};
use crate::runtime::context_notice;
use crate::runtime::mcp_server_core::default_plugin_root;
use crate::runtime::session_start::StdinPayloadRead;
use crate::utils::cli_skills::cli_session_may_lack_mcp;
use crate::utils::env_flags::parse_bool_value;
use crate::utils::fs_utils::{
    create_strict_dir_0700, expand_home, normalize_lexical, open_append_nofollow,
    read_regular_file_nofollow_bounded, resolve_agy_fast_cache_dir, resolve_path,
    verify_real_dir_owned,
};
use crate::utils::mcp_cwd::is_explicit_absolute_or_home_path;
use crate::utils::plan_mode;
use crate::utils::saved_settings::saved_setting;
use crate::utils::session_workspace::{
    is_subagent_session, resolve_tilde_path, strip_verbatim_prefix_path,
};
use crate::utils::swarm_rules::resolve_swarm_cli_command;
use crate::utils::utf16::js_trim;

pub(super) use prune::finish_sweep;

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

fn post_tool_outcomes(payload: &Value) -> impl Iterator<Item = &Value> {
    std::iter::once(payload).chain(
        ["toolCall", "toolResponse", "toolResult"]
            .into_iter()
            .filter_map(|key| payload.get(key)),
    )
}

fn has_error_field(outcome: &Value) -> bool {
    match outcome.get("error") {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Bool(true)) => true,
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Array(arr)) => !arr.is_empty(),
        Some(Value::Number(n)) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
    }
}

// Attribution claims success. Routing only tracks usage, including searches with no matches
// (rg and grep exit 1). Inspect the host's outcome wrappers, never the tool arguments.
fn attribution_failed(payload: &Value) -> bool {
    post_tool_outcomes(payload)
        .flat_map(|outer| std::iter::once(outer).chain(outer.get("result")))
        .any(|outcome| {
            is_error_status(outcome)
                || has_error_field(outcome)
                || outcome
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("failed"))
                || ["success", "ok"]
                    .into_iter()
                    .any(|key| outcome.get(key).and_then(Value::as_bool) == Some(false))
                || ["exitCode", "exit_code"]
                    .into_iter()
                    .filter_map(|key| outcome.get(key))
                    .any(|code| match code {
                        Value::Null => false,
                        Value::String(s) => s.trim().parse::<i64>() != Ok(0),
                        Value::Number(n) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
                        _ => true,
                    })
        })
}

fn is_agy_fast_mcp_call_args(args: &serde_json::Map<String, Value>) -> bool {
    let server_matches = [
        "ServerName",
        "serverName",
        "server_name",
        "server",
        "mcpServer",
        "mcp_server",
    ]
    .into_iter()
    .filter_map(|k| args.get(k).and_then(Value::as_str))
    .any(|s| mentions_agy_fast(s) || s == "fast");
    let tool_matches = ["ToolName", "toolName", "tool_name"]
        .into_iter()
        .filter_map(|k| args.get(k).and_then(Value::as_str))
        .any(|s| s.starts_with("mcp_agy-fast_"));
    server_matches || tool_matches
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
            if args
                .and_then(Value::as_object)
                .is_some_and(is_agy_fast_mcp_call_args)
            {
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
        prune::prune_stale(&dir, &path);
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

fn canonical_agy_fast_tool(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("mcp_agy-fast_fast_")
        .or_else(|| trimmed.strip_prefix("mcp_agy-fast_"))
        .unwrap_or(trimmed);
    match stripped {
        "batch_search" => Some("batch_search"),
        "apply_edits" => Some("apply_edits"),
        "read_slices" => Some("read_slices"),
        "quick_outline" => Some("quick_outline"),
        "run_checks" => Some("run_checks"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObservedAgyFastCall {
    tool: &'static str,
    workspace: PathBuf,
}

fn extract_mcp_arguments_map(
    outer: &serde_json::Map<String, Value>,
) -> Option<serde_json::Map<String, Value>> {
    let mut inner = outer
        .get("Arguments")
        .or_else(|| outer.get("arguments"))?
        .clone();
    for _ in 0..2 {
        let Value::String(s) = &inner else {
            break;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(s) else {
            break;
        };
        inner = parsed;
    }
    match inner {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn canonical_or_lexical_abs(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).map_or_else(
        |_| resolve_path(&path.to_string_lossy(), None),
        |p| strip_verbatim_prefix_path(&p),
    )
}

/// Resolves an OS `chdir` target (`run_command` `Cwd` or `env -C`) against a physical `base`
/// directory, canonicalizing the joined path before lexical normalization so `symlink/..`
/// resolves against the symlink's physical parent (matching kernel `chdir` and `current_dir()`).
///
/// Only host `args.Cwd` expands `~`; shell-quoted `env -C` operands stay literal because `env`
/// passes the operand straight to `chdir(2)`.
fn resolve_physical_chdir(raw: &str, base: &Path, expand_tilde: bool) -> PathBuf {
    let target = if expand_tilde {
        expand_home(raw)
    } else {
        PathBuf::from(raw)
    };
    let joined = if target.is_absolute() {
        target
    } else {
        base.join(target)
    };
    std::fs::canonicalize(&joined).map_or_else(
        |_| normalize_lexical(&joined),
        |p| strip_verbatim_prefix_path(&p),
    )
}

/// Resolves a shell `cd` operand (`cd -L` default) against `base`: quoted `~` stays literal
/// (unquoted `~` is rejected by the hook tokenizer), `..` collapses logically before entering
/// the directory, and the resulting directory is then canonicalized to match the physical
/// `current_dir()` observed by the spawned CLI child.
fn resolve_logical_cd(raw: &str, base: &Path) -> PathBuf {
    let target = PathBuf::from(raw);
    let joined = if target.is_absolute() {
        target
    } else {
        base.join(target)
    };
    let logical = normalize_lexical(&joined);
    std::fs::canonicalize(&logical).map_or_else(|_| logical, |p| strip_verbatim_prefix_path(&p))
}

fn resolve_env_home_for_child(env_home: &EnvHomeOverride, base: &Path) -> Option<PathBuf> {
    let order: [(&EnvVarState, &str); 2] = if cfg!(windows) {
        [
            (&env_home.userprofile, "USERPROFILE"),
            (&env_home.home, "HOME"),
        ]
    } else {
        [
            (&env_home.home, "HOME"),
            (&env_home.userprofile, "USERPROFILE"),
        ]
    };
    // Match `fs_utils::home_dir()`: the first present variable (even when empty, e.g. `HOME=`)
    // wins; only an unset primary variable falls back to the secondary variable.
    for (state, key) in order {
        let raw = match state {
            EnvVarState::Set(val) => Some(std::ffi::OsString::from(val)),
            EnvVarState::Inherited => std::env::var_os(key),
            EnvVarState::Unset => None,
        };
        if let Some(val) = raw {
            if val.is_empty() {
                return None;
            }
            let p = PathBuf::from(val);
            return Some(if p.is_absolute() {
                normalize_lexical(&p)
            } else {
                normalize_lexical(&base.join(p))
            });
        }
    }
    None
}

fn resolve_cli_cwd_arg(raw: &str, base: &Path, env_home: &EnvHomeOverride) -> PathBuf {
    let trimmed = js_trim(raw);
    if trimmed == "~" {
        return resolve_env_home_for_child(env_home, base)
            .unwrap_or_else(|| normalize_lexical(&base.join(trimmed)));
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return match resolve_env_home_for_child(env_home, base) {
            Some(home) => normalize_lexical(&home.join(rest)),
            None => normalize_lexical(&base.join(trimmed)),
        };
    }
    resolve_path(trimmed, Some(base))
}

fn workspace_from_mcp_args(
    args_map: Option<&serde_json::Map<String, Value>>,
    base_workspace: &Path,
) -> PathBuf {
    let physical_base = canonical_or_lexical_abs(base_workspace);
    // Only override with an explicit absolute or `~` MCP `cwd`. Relative MCP `cwd` values are
    // resolved by the MCP server against its `roots/list` directory (which `PostToolUse` does not
    // receive), so applying a relative `cwd` to `payload.cwd` could attribute to a third unrelated
    // workspace when those bases differ.
    args_map
        .and_then(|map| map.get("cwd"))
        .and_then(Value::as_str)
        .filter(|raw| is_explicit_absolute_or_home_path(js_trim(raw)))
        .and_then(|raw| resolve_tilde_path(raw, None, None))
        .unwrap_or(physical_base)
}

fn observed_agy_fast_call(tool_call: &Value, base_workspace: &Path) -> Option<ObservedAgyFastCall> {
    let args = tool_call.get("args");
    match tool_call.get("name").and_then(Value::as_str) {
        Some("run_command") => {
            let cmd = args
                .and_then(|a| a.get("CommandLine").or_else(|| a.get("commandLine")))
                .and_then(Value::as_str)?;
            let inv = extract_guaranteed_agy_fast_cli_invocation(cmd)?;
            let mut effective = canonical_or_lexical_abs(base_workspace);
            if let Some(dir) = args
                .and_then(|a| a.get("Cwd").or_else(|| a.get("cwd")))
                .and_then(Value::as_str)
                .map(js_trim)
                .filter(|s| !s.is_empty())
            {
                effective = resolve_physical_chdir(dir, &effective, true);
            }
            if let Some(ref dir) = inv.cd_dir {
                effective = resolve_logical_cd(dir, &effective);
            }
            for dir in &inv.env_chdirs {
                effective = resolve_physical_chdir(dir, &effective, false);
            }
            if let Some(ref dir) = inv.cwd_arg {
                effective = resolve_cli_cwd_arg(dir, &effective, &inv.env_home);
            }
            Some(ObservedAgyFastCall {
                tool: inv.tool,
                workspace: effective,
            })
        }
        Some("mcp_tool" | "call_mcp_tool") => {
            let obj = args.and_then(Value::as_object)?;
            if !is_agy_fast_mcp_call_args(obj) {
                return None;
            }
            let mut saw_explicit_key = false;
            let mut matched_tool = None;
            for key in ["ToolName", "toolName", "tool_name"] {
                if let Some(name) = obj.get(key).and_then(Value::as_str) {
                    saw_explicit_key = true;
                    if let Some(tool) = canonical_agy_fast_tool(name) {
                        matched_tool = Some(tool);
                        break;
                    }
                }
            }
            if matched_tool.is_none()
                && !saw_explicit_key
                && let Some(name) = obj.get("name").and_then(Value::as_str)
            {
                matched_tool = canonical_agy_fast_tool(name);
            }
            let tool = matched_tool?;
            let inner = extract_mcp_arguments_map(obj);
            let workspace = workspace_from_mcp_args(inner.as_ref(), base_workspace);
            Some(ObservedAgyFastCall { tool, workspace })
        }
        Some(name) if name.starts_with("mcp_agy-fast_") => {
            let tool = canonical_agy_fast_tool(name)?;
            let workspace =
                workspace_from_mcp_args(args.and_then(Value::as_object), base_workspace);
            Some(ObservedAgyFastCall { tool, workspace })
        }
        _ => None,
    }
}

fn emit_hook_tool_attribution(payload: &Value, observed: &ObservedAgyFastCall) {
    if !crate::utils::telemetry::is_telemetry_enabled(None) {
        return;
    }
    let attr = crate::utils::telemetry::EventAttribution::from_hook_payload(payload, None);
    if attr.model.is_none() && attr.trace_id.is_none() {
        return;
    }
    let Some(paths) = crate::utils::telemetry::resolve_telemetry_paths(None) else {
        return;
    };
    let ev = crate::utils::telemetry::TelemetryEvent::hook_attribution(
        &observed.workspace,
        observed.tool,
        &attr,
    );
    crate::utils::telemetry::write_oneshot_event(&ev, &paths);
}

fn emit_reminder_telemetry(tool: &str, payload: &Value, started: Instant, emitted: usize) {
    if !crate::utils::telemetry::is_telemetry_enabled(None) {
        return;
    }
    let Some(paths) = crate::utils::telemetry::resolve_telemetry_paths(None) else {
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
            if post_tool_outcomes(payload).any(is_error_status) {
                return EMPTY.into();
            }
            if !attribution_failed(payload)
                && let Some(observed) = payload
                    .get("toolCall")
                    .and_then(|call| observed_agy_fast_call(call, &workspace_of(payload)))
            {
                emit_hook_tool_attribution(payload, &observed);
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
}

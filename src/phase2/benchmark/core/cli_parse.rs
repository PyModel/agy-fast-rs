use serde_json::{Map, Value};

use super::types::{
    AGY_FAST_SERVER_RE, AGY_FAST_TOOL_RE, ANY_REDIRECT_TOKEN_RE, BARE_REDIRECT_OP_RE, BIN_EXT_RE,
    ENV_ASSIGN_TOKEN_RE, FAST_SERVER_RE, LoadedSession, SUBAGENT_MESSAGE_SENDER_RE,
    SessionIdentity, SessionKind, TranscriptStep, TranscriptToolCall, get_call_args,
    get_command_string, parse_time_ms, re_is_match, unwrap_json_string,
};

const STARTUP_SNAPSHOT_MARKER: &str = "[agy-fast startup snapshot]";

fn map_cli_alias(subcmd: &str) -> Option<&'static str> {
    match subcmd.to_ascii_lowercase().as_str() {
        "search" | "batch_search" => Some("batch_search"),
        "outline" | "quick_outline" => Some("quick_outline"),
        "slice" | "slices" | "read_slices" => Some("read_slices"),
        "edit" | "apply_edits" => Some("apply_edits"),
        "check" | "checks" | "run_checks" => Some("run_checks"),
        _ => None,
    }
}

struct CliSegmentToken {
    value: String,
    starts_quoted: bool,
}

pub(super) struct AgyFastCliInvocation {
    pub(super) tool: &'static str,
    pub(super) args: Vec<String>,
}

fn split_unquoted_shell_segments(cmd: &str) -> Vec<String> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<char> = None;
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars.get(i).copied().unwrap_or('\0');
        if quote == Some('\'') {
            if ch == '\'' {
                quote = None;
            }
            i += 1;
            continue;
        }
        if quote == Some('"') {
            if ch == '\\' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if ch == '"' {
                quote = None;
            }
            i += 1;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        if matches!(ch, ';' | '\n' | '|' | '&') {
            if ch == '&'
                && (chars.get(i + 1).copied() == Some('>')
                    || (i > 0 && matches!(chars.get(i - 1).copied(), Some('>' | '<'))))
            {
                i += 1;
                continue;
            }
            let seg: String = chars.get(start..i).into_iter().flatten().collect();
            out.push(seg);
            if (ch == '|' || ch == '&') && chars.get(i + 1).copied() == Some(ch) {
                i += 1;
            }
            start = i + 1;
        }
        i += 1;
    }
    let tail: String = chars.get(start..).into_iter().flatten().collect();
    out.push(tail);
    out
}

fn tokenize_cli_segment(seg: &str) -> Vec<CliSegmentToken> {
    let chars: Vec<char> = seg.chars().collect();
    let len = chars.len();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < len {
        while i < len && matches!(chars.get(i).copied(), Some(' ' | '\t' | '\r' | '\n')) {
            i += 1;
        }
        if i >= len {
            break;
        }
        let starts_quoted = matches!(chars.get(i).copied(), Some('\'' | '"'));
        let mut value = String::new();
        while i < len {
            let ch = chars.get(i).copied().unwrap_or('\0');
            if matches!(ch, ' ' | '\t' | '\r' | '\n') {
                break;
            }
            if ch == '\'' {
                i += 1;
                while i < len && chars.get(i).copied() != Some('\'') {
                    if let Some(&c) = chars.get(i) {
                        value.push(c);
                    }
                    i += 1;
                }
                if i < len && chars.get(i).copied() == Some('\'') {
                    i += 1;
                }
                continue;
            }
            if ch == '"' {
                i += 1;
                while i < len && chars.get(i).copied() != Some('"') {
                    if chars.get(i).copied() == Some('\\')
                        && let Some(&nxt) = chars.get(i + 1)
                        && (nxt == '"' || nxt == '\\')
                    {
                        value.push(nxt);
                        i += 2;
                        continue;
                    }
                    if let Some(&c) = chars.get(i) {
                        value.push(c);
                    }
                    i += 1;
                }
                if i < len && chars.get(i).copied() == Some('"') {
                    i += 1;
                }
                continue;
            }
            if ch == '\\'
                && let Some(&nxt) = chars.get(i + 1)
                && matches!(nxt, ' ' | '\t' | '"' | '\'' | '\\')
            {
                value.push(nxt);
                i += 2;
                continue;
            }
            value.push(ch);
            i += 1;
        }
        tokens.push(CliSegmentToken {
            value,
            starts_quoted,
        });
    }
    tokens
}

fn base_name_any_sep(p: &str) -> &str {
    match p.rfind(['/', '\\']) {
        Some(pos) => p.get(pos + 1..).unwrap_or(p),
        None => p,
    }
}

fn strip_bin_ext(name: &str) -> String {
    if let Some(re) = BIN_EXT_RE.as_ref() {
        re.replace(name, "").into_owned()
    } else {
        name.to_string()
    }
}

fn strip_shell_redirections(tokens: &[CliSegmentToken]) -> Vec<String> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0usize;
    while i < tokens.len() {
        if let Some(tok) = tokens.get(i) {
            if !tok.starts_quoted && re_is_match(&ANY_REDIRECT_TOKEN_RE, &tok.value) {
                if re_is_match(&BARE_REDIRECT_OP_RE, &tok.value) {
                    i += 1;
                }
                i += 1;
                continue;
            }
            out.push(tok.value.clone());
        }
        i += 1;
    }
    out
}

fn parse_agy_fast_cli_segment(seg: &str) -> Option<AgyFastCliInvocation> {
    if !seg.contains("--cli") {
        return None;
    }
    let tokens = tokenize_cli_segment(seg);
    if tokens.len() < 3 {
        return None;
    }
    let mut idx = 0usize;
    while let Some(t) = tokens.get(idx) {
        if !t.starts_quoted && re_is_match(&ENV_ASSIGN_TOKEN_RE, &t.value) {
            idx += 1;
            continue;
        }
        if !t.starts_quoted && t.value == "env" {
            idx += 1;
            while let Some(f) = tokens.get(idx)
                && !f.starts_quoted
                && f.value.starts_with('-')
            {
                if matches!(f.value.as_str(), "-u" | "--unset" | "-C" | "--chdir") {
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            continue;
        }
        break;
    }
    let first = tokens.get(idx)?;
    let mut bin_base = strip_bin_ext(base_name_any_sep(&first.value)).to_ascii_lowercase();
    if bin_base == "npx" {
        idx += 1;
        while let Some(f) = tokens.get(idx) {
            if f.value == "-p" || f.value == "--package" {
                idx += 2;
                continue;
            }
            if f.value.starts_with('-') {
                idx += 1;
                continue;
            }
            break;
        }
        let next = tokens.get(idx)?;
        bin_base = strip_bin_ext(base_name_any_sep(&next.value)).to_ascii_lowercase();
    }

    let cli_flag_idx = if bin_base == "node" {
        idx += 1;
        while tokens.get(idx).is_some_and(|t| t.value.starts_with("--")) {
            idx += 1;
        }
        let script = tokens.get(idx)?;
        let script_base = base_name_any_sep(&script.value).to_ascii_lowercase();
        if script_base == "mcp-server.mjs" {
            idx + 1
        } else if script_base == "install.mjs"
            && tokens.get(idx + 1).is_some_and(|t| t.value == "mcp")
        {
            idx + 2
        } else {
            return None;
        }
    } else if bin_base == "agy-fast-mcp" {
        idx + 1
    } else if bin_base == "agy-fast" {
        if tokens.get(idx + 1).is_some_and(|t| t.value == "mcp") {
            idx + 2
        } else {
            idx + 1
        }
    } else {
        return None;
    };

    if tokens.get(cli_flag_idx).map(|t| t.value.as_str()) != Some("--cli") {
        return None;
    }
    let subcmd = tokens.get(cli_flag_idx + 1)?.value.as_str();
    let canonical = map_cli_alias(subcmd)?;
    Some(AgyFastCliInvocation {
        tool: canonical,
        args: strip_shell_redirections(tokens.get(cli_flag_idx + 2..).unwrap_or(&[])),
    })
}

pub(super) fn extract_agy_fast_cli_invocation(cmd: &str) -> Option<AgyFastCliInvocation> {
    if cmd.is_empty() || !cmd.contains("--cli") {
        return None;
    }
    for seg in split_unquoted_shell_segments(cmd) {
        if let Some(inv) = parse_agy_fast_cli_segment(&seg) {
            return Some(inv);
        }
    }
    None
}

/// Extract an `agy-fast --cli` tool name ONLY when the command is a straight invocation or a
/// flat `&&`-only chain with no branching, short-circuit `||`, `;`, pipes, subshells, comments
/// before `&&`, early-terminating builtins (`exit`/`exec`/`return`), or shell control-flow
/// keywords — guaranteeing that exit code 0 proves the CLI actually executed.
pub(super) fn extract_guaranteed_agy_fast_cli_tool(cmd: &str) -> Option<&'static str> {
    const CONTROL_KEYWORDS: &[&str] = &[
        "if", "then", "elif", "else", "fi", "case", "esac", "for", "while", "until", "do", "done",
        "select", "function", "{", "}", "!", "exit", "return", "exec", "eval", "source", ".",
        "rem", "goto", "call",
    ];
    let cmd = cmd.trim();
    if cmd.is_empty() || !cmd.contains("--cli") {
        return None;
    }
    let chars: Vec<char> = cmd.chars().collect();
    let mut segments: Vec<String> = Vec::new();
    let mut quote: Option<char> = None;
    let mut start = 0usize;
    let mut i = 0usize;
    let mut end = chars.len();
    while i < chars.len() {
        let ch = chars.get(i).copied().unwrap_or('\0');
        if quote == Some('\'') {
            if ch == '\'' {
                quote = None;
            }
            i += 1;
            continue;
        }
        if quote == Some('"') {
            if ch == '\\' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if ch == '`' || (ch == '$' && chars.get(i + 1).copied() == Some('(')) {
                return None;
            }
            if ch == '"' {
                quote = None;
            }
            i += 1;
            continue;
        }
        if ch == '#'
            && (i == start
                || chars
                    .get(i.saturating_sub(1))
                    .copied()
                    .is_some_and(|p| matches!(p, ' ' | '\t' | '\r' | '\n')))
        {
            // POSIX and PowerShell comment: ignore `#` through end of line so commented-out
            // `&& agy-fast-mcp --cli ...` never registers as an executed segment.
            end = i;
            break;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        if matches!(ch, ';' | '\n' | '\r' | '|' | '(' | ')' | '`') {
            return None;
        }
        if ch == '&' {
            let is_redirect = chars.get(i + 1).copied() == Some('>')
                || (i > 0 && matches!(chars.get(i - 1).copied(), Some('>' | '<')));
            if is_redirect {
                i += 1;
                continue;
            }
            if chars.get(i + 1).copied() == Some('&') {
                let seg: String = chars.get(start..i).into_iter().flatten().collect();
                segments.push(seg);
                i += 2;
                start = i;
                continue;
            }
            // Standalone background `&` does not wait for CLI exit status.
            return None;
        }
        i += 1;
    }
    if quote.is_some() {
        return None;
    }
    let tail: String = chars.get(start..end).into_iter().flatten().collect();
    segments.push(tail);

    let mut matched: Option<&'static str> = None;
    for seg in &segments {
        let tokens = tokenize_cli_segment(seg);
        let cmd_tok = first_command_token(&tokens)?;
        if !cmd_tok.starts_quoted {
            let lower = cmd_tok.value.to_ascii_lowercase();
            let trimmed = lower.trim_start_matches('@');
            if CONTROL_KEYWORDS.contains(&trimmed) || trimmed.starts_with("::") {
                return None;
            }
        }
        if matched.is_none()
            && let Some(inv) = parse_agy_fast_cli_segment(seg)
        {
            matched = Some(inv.tool);
        }
    }
    matched
}

/// Resolve the first executable command token in a segment after stripping shell redirections,
/// leading `VAR=val` assignments, and `builtin` / `command` wrapper prefixes.
fn first_command_token(tokens: &[CliSegmentToken]) -> Option<&CliSegmentToken> {
    let mut i = 0usize;
    while let Some(tok) = tokens.get(i) {
        if !tok.starts_quoted && re_is_match(&ANY_REDIRECT_TOKEN_RE, &tok.value) {
            if re_is_match(&BARE_REDIRECT_OP_RE, &tok.value) {
                i += 1;
            }
            i += 1;
            continue;
        }
        if !tok.starts_quoted && re_is_match(&ENV_ASSIGN_TOKEN_RE, &tok.value) {
            i += 1;
            continue;
        }
        if !tok.starts_quoted
            && (tok.value.eq_ignore_ascii_case("builtin")
                || tok.value.eq_ignore_ascii_case("command"))
        {
            i += 1;
            while let Some(arg) = tokens.get(i) {
                if !arg.starts_quoted && arg.value.starts_with('-') {
                    i += 1;
                    if arg.value == "--" {
                        break;
                    }
                    continue;
                }
                break;
            }
            continue;
        }
        return Some(tok);
    }
    None
}

fn match_agy_fast_tool_name(name: &str) -> Option<&'static str> {
    let caps = AGY_FAST_TOOL_RE.as_ref()?.captures(name)?;
    match caps.get(1)?.as_str() {
        "batch_search" => Some("batch_search"),
        "apply_edits" => Some("apply_edits"),
        "read_slices" => Some("read_slices"),
        "quick_outline" => Some("quick_outline"),
        "run_checks" => Some("run_checks"),
        _ => None,
    }
}

pub(super) fn extract_agy_fast_tool_name(call: &TranscriptToolCall) -> Option<&'static str> {
    let args = get_call_args(call);
    resolve_agy_fast_tool_name(call.name.as_deref().unwrap_or(""), args.as_ref())
}

pub(super) fn extract_agy_fast_tool_name_with_args(
    call: &TranscriptToolCall,
    outer_args: Option<&Map<String, Value>>,
) -> Option<&'static str> {
    resolve_agy_fast_tool_name(call.name.as_deref().unwrap_or(""), outer_args)
}

fn resolve_agy_fast_tool_name(
    name: &str,
    call_args: Option<&Map<String, Value>>,
) -> Option<&'static str> {
    if name == "call_mcp_tool" {
        let server_name = unwrap_json_string(call_args.and_then(|m| {
            m.get("ServerName")
                .or_else(|| m.get("serverName"))
                .or_else(|| m.get("server_name"))
        }));
        let tool_name = unwrap_json_string(call_args.and_then(|m| {
            m.get("ToolName")
                .or_else(|| m.get("toolName"))
                .or_else(|| m.get("tool_name"))
        }));
        let is_fast_server = server_name.is_empty()
            || re_is_match(&FAST_SERVER_RE, &server_name)
            || re_is_match(&AGY_FAST_SERVER_RE, &server_name);
        return if is_fast_server {
            match_agy_fast_tool_name(&tool_name)
        } else {
            None
        };
    }
    if name == "run_command" {
        return extract_agy_fast_cli_invocation(&get_command_string(call_args)).map(|i| i.tool);
    }
    match_agy_fast_tool_name(name)
}

pub(super) fn extract_agy_fast_inner_args_with_outer(
    call: &TranscriptToolCall,
    outer: Option<&Map<String, Value>>,
) -> Option<Map<String, Value>> {
    extract_agy_fast_inner_args_from(call.name.as_deref(), outer?.clone())
}

fn extract_agy_fast_inner_args_from(
    name: Option<&str>,
    outer: Map<String, Value>,
) -> Option<Map<String, Value>> {
    if name.unwrap_or("") != "call_mcp_tool" {
        return Some(outer);
    }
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

pub(super) fn maybe_parse_json_value(val: &Value) -> Value {
    let mut cur = val.clone();
    for _ in 0..2 {
        let Value::String(s) = &cur else {
            break;
        };
        let trimmed = s.trim();
        let looks_json = trimmed.starts_with('[')
            || trimmed.starts_with('{')
            || (trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"'))
            || matches!(trimmed, "true" | "false" | "null");
        if !looks_json {
            break;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
            return cur;
        };
        if parsed == cur {
            break;
        }
        cur = parsed;
    }
    cur
}

/// Accumulates the facts that identify a session, one step at a time.
#[derive(Debug, Default)]
pub(super) struct IdentityScan {
    has_user_request: bool,
    has_swarm_worker_tool: bool,
    has_subagent_signal: bool,
    has_startup_snapshot: bool,
}

impl IdentityScan {
    /// Whether steps of this type can change the identity.
    pub(super) fn is_relevant(step_type: Option<&str>) -> bool {
        matches!(
            step_type,
            Some("USER_INPUT" | "SYSTEM_MESSAGE" | "PLANNER_RESPONSE")
        )
    }

    pub(super) fn observe(&mut self, step: &TranscriptStep) {
        let content = step.content.as_ref().and_then(Value::as_str);
        match step.step_type.as_deref() {
            Some("USER_INPUT") => {
                let text = content.unwrap_or("");
                let has_media = step.media.as_ref().is_some_and(|m| !m.is_empty());
                self.has_user_request |= has_media || !text.trim().is_empty();
                self.has_startup_snapshot |=
                    text.contains(STARTUP_SNAPSHOT_MARKER) && text.contains("SessionStart");
            }
            Some("SYSTEM_MESSAGE") => {
                let Some(text) = content else { return };
                self.has_startup_snapshot |= text.contains(STARTUP_SNAPSHOT_MARKER);
                self.has_subagent_signal |= SUBAGENT_MESSAGE_SENDER_RE
                    .as_ref()
                    .and_then(|re| re.captures(text))
                    .and_then(|caps| caps.get(1))
                    .is_some_and(|sender| !sender.as_str().contains("/task-"));
            }
            Some("PLANNER_RESPONSE") => {
                for call in step.tool_calls.iter().flatten() {
                    match call.name.as_deref() {
                        Some("read_board" | "post_message" | "swarm_wait") => {
                            self.has_swarm_worker_tool = true;
                        }
                        Some("send_message") => self.has_subagent_signal = true,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn finish(&self) -> SessionIdentity {
        let kind = if self.has_user_request {
            SessionKind::Main
        } else if self.has_swarm_worker_tool {
            SessionKind::Swarm
        } else if self.has_subagent_signal {
            SessionKind::Subagent
        } else {
            SessionKind::Main
        };
        SessionIdentity {
            kind,
            has_startup_snapshot: self.has_startup_snapshot,
        }
    }
}

#[must_use]
pub fn classify_session_kind(steps: &[TranscriptStep]) -> SessionKind {
    let mut scan = IdentityScan::default();
    for step in steps {
        scan.observe(step);
    }
    scan.finish().kind
}

#[must_use]
pub fn session_uses_agy_fast(steps: &[TranscriptStep]) -> bool {
    for step in steps {
        if step.step_type.as_deref() != Some("PLANNER_RESPONSE") {
            continue;
        }
        if let Some(calls) = &step.tool_calls
            && calls
                .iter()
                .any(|c| extract_agy_fast_tool_name(c).is_some())
        {
            return true;
        }
    }
    false
}

#[must_use]
pub fn filter_steps_by_time(
    steps: &[TranscriptStep],
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> LoadedSession {
    let mut session = LoadedSession::new(steps.to_vec());
    let window = TimeWindow { since_ms, until_ms };
    session
        .steps
        .retain(|step| window.contains(step.created_at.as_deref()));
    session
}

/// Inclusive step filter. An unbounded window also keeps steps without a timestamp.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct TimeWindow {
    pub(super) since_ms: Option<i64>,
    pub(super) until_ms: Option<i64>,
}

impl TimeWindow {
    pub(super) fn is_unbounded(self) -> bool {
        self.since_ms.is_none() && self.until_ms.is_none()
    }

    pub(super) fn contains(self, created_at: Option<&str>) -> bool {
        self.is_unbounded()
            || parse_time_ms(created_at).is_some_and(|ms| {
                self.since_ms.is_none_or(|since| ms >= since)
                    && self.until_ms.is_none_or(|until| ms <= until)
            })
    }
}

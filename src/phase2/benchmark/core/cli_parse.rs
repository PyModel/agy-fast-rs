use serde_json::{Map, Value};

use crate::runtime::cli_runner::{HookArgMeta, HookCliCwdSource, hook_args_could_skip_execution};

use super::cli_hook::{is_safe_hook_cd_segment, tokenize_guaranteed_hook_segments};
use super::types::{
    AGY_FAST_SERVER_RE, AGY_FAST_TOOL_RE, BIN_EXT_RE, ENV_ASSIGN_TOKEN_RE, FAST_SERVER_RE,
    TranscriptToolCall, get_call_args, get_command_string, re_is_match, unwrap_json_string,
};

pub(super) struct CliSegmentToken {
    pub(super) value: String,
    pub(super) starts_quoted: bool,
    pub(super) has_unquoted_glob: bool,
    pub(super) has_unquoted_backslash: bool,
    pub(super) has_outside_dquote_comma: bool,
    pub(super) outside_dquote_eq_count: usize,
    pub(super) split_piece_starts_with_dash: bool,
}

/// Directory operand extracted from a literal `cd` or `env -C` segment for `routing-hook`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HookDirOperand {
    /// Unambiguous literal path across the active platform's shell escaping rules.
    Literal(String),
    /// Unquoted backslash on Unix where POSIX shells unescape `\` instead of preserving it.
    Ambiguous,
}

fn hook_dir_operand(tok: &CliSegmentToken) -> HookDirOperand {
    if !cfg!(windows) && tok.has_unquoted_backslash {
        HookDirOperand::Ambiguous
    } else {
        HookDirOperand::Literal(tok.value.clone())
    }
}

pub(super) struct AgyFastCliInvocation {
    pub(super) tool: &'static str,
    pub(super) args: Vec<String>,
    pub(super) invoked_as_pack: bool,
    pub(super) env_chdirs: Vec<HookDirOperand>,
    pub(super) env_home: EnvHomeOverride,
    pub(super) cwd_source: HookCliCwdSource,
}

/// Effective `HOME` / `USERPROFILE` state produced by leading `env` wrapper options and assignments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum EnvVarState {
    #[default]
    Inherited,
    Unset,
    Set(String),
    /// Assignment contained an unquoted backslash on Unix, so POSIX unescaping alters its value.
    Ambiguous,
}

/// Tracks whether leading `env` wrappers modified the child process's home directory variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct EnvHomeOverride {
    pub(crate) home: EnvVarState,
    pub(crate) userprofile: EnvVarState,
}

impl EnvHomeOverride {
    fn clear_all(&mut self) {
        self.home = EnvVarState::Unset;
        self.userprofile = EnvVarState::Unset;
    }

    fn unset_key(&mut self, key: &str, ambiguous: bool) {
        if ambiguous {
            let unescaped: String = key.chars().filter(|&c| c != '\\').collect();
            match unescaped.as_str() {
                "HOME" => self.home = EnvVarState::Ambiguous,
                "USERPROFILE" => self.userprofile = EnvVarState::Ambiguous,
                _ => {}
            }
            return;
        }
        match key {
            "HOME" => self.home = EnvVarState::Unset,
            "USERPROFILE" => self.userprofile = EnvVarState::Unset,
            _ => {}
        }
    }

    fn assign_token(&mut self, token: &str, ambiguous: bool) {
        let Some((key, val)) = token.split_once('=') else {
            return;
        };
        // Preserve empty assignments (`HOME=`, `USERPROFILE=`) as `Set("")` rather than `Unset`:
        // `fs_utils::home_dir()` treats a present-but-empty primary variable as no home without
        // falling back to the secondary variable.
        let state = if ambiguous {
            EnvVarState::Ambiguous
        } else {
            EnvVarState::Set(val.to_owned())
        };
        match key {
            "HOME" => self.home = state,
            "USERPROFILE" => self.userprofile = state,
            _ => {}
        }
    }
}

/// Verified literal `agy-fast --cli` invocation parsed for `routing-hook` attribution,
/// including any directory changes (`cd <dir> &&`, `env -C/--chdir <dir>`, `--cwd` / JSON `"cwd"`)
/// and `env` wrapper `HOME` / `USERPROFILE` overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuaranteedCliInvocation {
    pub(crate) tool: &'static str,
    pub(crate) cd_dir: Option<HookDirOperand>,
    pub(crate) env_chdirs: Vec<HookDirOperand>,
    pub(crate) env_home: EnvHomeOverride,
    pub(crate) cwd_source: HookCliCwdSource,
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

fn redirect_width(chars: &[char]) -> usize {
    match chars {
        ['&', '>', '>', ..] | ['<', '<', '-' | '<', ..] => 3,
        ['>', '>' | '&', ..] | ['<', '<' | '>' | '&', ..] | ['&', '>', ..] => 2,
        ['>' | '<', ..] => 1,
        _ => 0,
    }
}

fn tokenize_cli_segment(seg: &str) -> Vec<CliSegmentToken> {
    let chars: Vec<char> = seg.chars().collect();
    let len = chars.len();
    let mut tokens = Vec::new();
    let mut redirect_target = false;
    let mut i = 0usize;
    while i < len {
        while i < len && matches!(chars.get(i).copied(), Some(' ' | '\t' | '\r' | '\n')) {
            i += 1;
        }
        if i >= len {
            break;
        }
        // The shell removes redirects even when attached to a word. Classify them
        // before unquoting so literal operators in queries stay part of the argument.
        let width = redirect_width(&chars[i..]);
        if width != 0 {
            if redirect_target {
                return Vec::new();
            }
            redirect_target = true;
            i += width;
            continue;
        }
        let start = i;
        let starts_quoted = matches!(chars.get(i).copied(), Some('\'' | '"'));
        let mut value = String::new();
        while i < len {
            let ch = chars.get(i).copied().unwrap_or('\0');
            if redirect_width(&chars[i..]) != 0 || matches!(ch, ' ' | '\t' | '\r' | '\n') {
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
                && matches!(nxt, ' ' | '\t' | '"' | '\'' | '\\' | '>' | '<' | '&')
            {
                value.push(nxt);
                i += 2;
                continue;
            }
            value.push(ch);
            i += 1;
        }
        if redirect_target {
            redirect_target = false;
        } else if !(matches!(chars.get(i), Some('<' | '>'))
            && chars[start..i].iter().all(char::is_ascii_digit))
        {
            tokens.push(CliSegmentToken {
                value,
                starts_quoted,
                has_unquoted_glob: false,
                has_unquoted_backslash: false,
                has_outside_dquote_comma: false,
                outside_dquote_eq_count: 0,
                split_piece_starts_with_dash: false,
            });
        }
    }
    if redirect_target { Vec::new() } else { tokens }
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

fn wrapper_exits(flag: &str) -> bool {
    matches!(flag, "--help" | "--version")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CliSource {
    Transcript,
    Hook,
}

fn parse_agy_fast_cli_tokens(
    tokens: &[CliSegmentToken],
    source: CliSource,
) -> Option<AgyFastCliInvocation> {
    if tokens.len() < 3 {
        return None;
    }
    let mut idx = 0usize;
    let mut saw_env_wrapper = false;
    let mut env_chdirs = Vec::new();
    let mut env_home = EnvHomeOverride::default();
    while let Some(t) = tokens.get(idx) {
        if !t.starts_quoted
            && (source == CliSource::Transcript || saw_env_wrapper)
            && re_is_match(&ENV_ASSIGN_TOKEN_RE, &t.value)
        {
            if source == CliSource::Hook {
                if t.has_outside_dquote_comma
                    || t.outside_dquote_eq_count != 1
                    || t.split_piece_starts_with_dash
                {
                    return None;
                }
                env_home.assign_token(&t.value, !cfg!(windows) && t.has_unquoted_backslash);
            }
            idx += 1;
            continue;
        }
        if !t.starts_quoted && t.value == "env" {
            saw_env_wrapper = true;
            idx += 1;
            let mut wrapper_chdir: Option<HookDirOperand> = None;
            while let Some(f) = tokens.get(idx)
                && !f.starts_quoted
                && f.value.starts_with('-')
            {
                if f.value == "--" {
                    idx += 1;
                    break;
                }
                if matches!(f.value.as_str(), "-u" | "--unset" | "-C" | "--chdir") {
                    if source == CliSource::Hook
                        && tokens.get(idx + 1).is_none_or(|arg| {
                            arg.value.starts_with('-')
                                || arg.has_outside_dquote_comma
                                || arg.outside_dquote_eq_count > 0
                                || arg.split_piece_starts_with_dash
                        })
                    {
                        return None;
                    }
                    if let Some(arg_tok) = tokens.get(idx + 1) {
                        if matches!(f.value.as_str(), "-C" | "--chdir") {
                            // One `env` wrapper applies only its last `-C`/`--chdir` flag; nested
                            // `env` wrappers compose their directory changes in order.
                            wrapper_chdir = Some(hook_dir_operand(arg_tok));
                        } else if source == CliSource::Hook {
                            env_home.unset_key(
                                &arg_tok.value,
                                !cfg!(windows) && arg_tok.has_unquoted_backslash,
                            );
                        }
                    }
                    idx += 2;
                } else if wrapper_exits(&f.value)
                    || (source == CliSource::Hook
                        && !matches!(f.value.as_str(), "-" | "-i" | "--ignore-environment"))
                {
                    // A wrapper may exit successfully without running its operand (e.g. --help).
                    return None;
                } else {
                    if source == CliSource::Hook
                        && matches!(f.value.as_str(), "-" | "-i" | "--ignore-environment")
                    {
                        env_home.clear_all();
                    }
                    idx += 1;
                }
            }
            if let Some(dir) = wrapper_chdir {
                env_chdirs.push(dir);
            }
            continue;
        }
        break;
    }
    let prefix_cmd_start = idx;
    let first = tokens.get(idx)?;
    let mut bin_base = strip_bin_ext(base_name_any_sep(&first.value)).to_ascii_lowercase();
    if bin_base == "npx" {
        idx += 1;
        while let Some(f) = tokens.get(idx) {
            if f.value == "--" {
                idx += 1;
                break;
            }
            if f.value == "-p" || f.value == "--package" {
                if source == CliSource::Hook
                    && tokens.get(idx + 1).is_none_or(|arg| {
                        arg.value.starts_with('-')
                            || arg.has_outside_dquote_comma
                            || arg.outside_dquote_eq_count > 0
                            || arg.split_piece_starts_with_dash
                    })
                {
                    return None;
                }
                idx += 2;
                continue;
            }
            if f.value.starts_with('-') {
                if wrapper_exits(&f.value)
                    || matches!(f.value.as_str(), "-h" | "-v")
                    || (source == CliSource::Hook && !matches!(f.value.as_str(), "-y" | "--yes"))
                {
                    return None;
                }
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
        while let Some(flag) = tokens.get(idx).filter(|t| t.value.starts_with("--")) {
            if flag.value == "--" {
                idx += 1;
                break;
            }
            if wrapper_exits(&flag.value) || source == CliSource::Hook {
                return None;
            }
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
    let tool = crate::runtime::resolve_cli_tool_alias(Some(subcmd))?;
    let invoked_as_pack = crate::runtime::cli_runner::is_pack_alias(subcmd);
    let arg_tokens = tokens.get(cli_flag_idx + 2..)?;
    let args: Vec<_> = arg_tokens.iter().map(|tok| tok.value.clone()).collect();
    let mut cwd_source = HookCliCwdSource::LaunchDir;
    if source == CliSource::Hook {
        if tokens.get(..=cli_flag_idx + 1).is_none_or(|prefix| {
            prefix.iter().enumerate().any(|(pos, tok)| {
                tok.has_unquoted_glob
                    || tok.has_outside_dquote_comma
                    || tok.split_piece_starts_with_dash
                    || (pos >= prefix_cmd_start && tok.outside_dquote_eq_count > 0)
            })
        }) {
            return None;
        }
        let arg_meta: Vec<HookArgMeta<'_>> = arg_tokens
            .iter()
            .map(|tok| HookArgMeta {
                value: tok.value.as_str(),
                starts_quoted: tok.starts_quoted,
                has_unquoted_glob: tok.has_unquoted_glob,
                has_unquoted_backslash: tok.has_unquoted_backslash,
                has_outside_dquote_comma: tok.has_outside_dquote_comma,
                outside_dquote_eq_count: tok.outside_dquote_eq_count,
                split_piece_starts_with_dash: tok.split_piece_starts_with_dash,
            })
            .collect();
        if hook_args_could_skip_execution(tool, &arg_meta) {
            return None;
        }
        let crate::runtime::cli_runner::HookCliExecCheck::Runs {
            cwd_source: resolved_source,
        } = crate::runtime::cli_runner::check_guaranteed_cli_exec(
            tool,
            invoked_as_pack,
            &args,
            &arg_meta,
        )
        else {
            return None;
        };
        cwd_source = resolved_source;
    } else if crate::runtime::cli_runner::requests_tool_help(tool, &args) {
        return None;
    }
    Some(AgyFastCliInvocation {
        tool: tool.as_str(),
        args,
        invoked_as_pack,
        env_chdirs,
        env_home,
        cwd_source,
    })
}

pub(super) fn extract_agy_fast_cli_invocation(cmd: &str) -> Option<AgyFastCliInvocation> {
    if cmd.is_empty() || !cmd.contains("--cli") {
        return None;
    }
    for seg in split_unquoted_shell_segments(cmd) {
        if seg.contains("--cli")
            && let Some(inv) =
                parse_agy_fast_cli_tokens(&tokenize_cli_segment(&seg), CliSource::Transcript)
        {
            return Some(inv);
        }
    }
    None
}

/// Extract an `agy-fast --cli` tool invocation (and any `cd` / `env -C` / `--cwd` overrides)
/// ONLY when the command is a printable-ASCII direct literal invocation — optionally preceded by
/// a single literal `cd <dir> &&` — with no shell expansions, redirections, control characters,
/// Unicode quote/separator ambiguity, arbitrary chained commands, or help/skip flags, guaranteeing
/// that exit code 0 proves the CLI executed across POSIX `sh`, `bash`, `zsh`, PowerShell, and
/// Windows `cmd.exe`.
#[must_use]
pub(crate) fn extract_guaranteed_agy_fast_cli_invocation(
    cmd: &str,
) -> Option<GuaranteedCliInvocation> {
    let segments = tokenize_guaranteed_hook_segments(cmd)?;
    let (cd_dir, cli_segment) = match segments.as_slice() {
        [only] => (None, only),
        [first, second] if is_safe_hook_cd_segment(first) => {
            (first.get(1).map(hook_dir_operand), second)
        }
        _ => return None,
    };
    let inv = parse_agy_fast_cli_tokens(cli_segment, CliSource::Hook)?;
    Some(GuaranteedCliInvocation {
        tool: inv.tool,
        cd_dir,
        env_chdirs: inv.env_chdirs,
        env_home: inv.env_home,
        cwd_source: inv.cwd_source,
    })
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

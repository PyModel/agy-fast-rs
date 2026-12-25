use serde_json::{Map, Value};

use crate::runtime::cli_runner::{HookArgMeta, hook_args_could_skip_execution};

use super::types::{
    AGY_FAST_SERVER_RE, AGY_FAST_TOOL_RE, BIN_EXT_RE, ENV_ASSIGN_TOKEN_RE, FAST_SERVER_RE,
    TranscriptToolCall, get_call_args, get_command_string, re_is_match, unwrap_json_string,
};

struct CliSegmentToken {
    value: String,
    starts_quoted: bool,
    has_unquoted_glob: bool,
    has_outside_dquote_comma: bool,
    outside_dquote_eq_count: usize,
    split_piece_starts_with_dash: bool,
}

pub(super) struct AgyFastCliInvocation {
    pub(super) tool: &'static str,
    pub(super) args: Vec<String>,
    pub(super) invoked_as_pack: bool,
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
    while let Some(t) = tokens.get(idx) {
        if !t.starts_quoted
            && (source == CliSource::Transcript || saw_env_wrapper)
            && re_is_match(&ENV_ASSIGN_TOKEN_RE, &t.value)
        {
            if source == CliSource::Hook
                && (t.has_outside_dquote_comma
                    || t.outside_dquote_eq_count != 1
                    || t.split_piece_starts_with_dash)
            {
                return None;
            }
            idx += 1;
            continue;
        }
        if !t.starts_quoted && t.value == "env" {
            saw_env_wrapper = true;
            idx += 1;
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
                    idx += 2;
                } else if wrapper_exits(&f.value)
                    || (source == CliSource::Hook
                        && !matches!(f.value.as_str(), "-" | "-i" | "--ignore-environment"))
                {
                    // A wrapper may exit successfully without running its operand (e.g. --help).
                    return None;
                } else {
                    idx += 1;
                }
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
    let arg_tokens = tokens.get(cli_flag_idx + 2..)?;
    let args: Vec<_> = arg_tokens.iter().map(|tok| tok.value.clone()).collect();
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
                has_outside_dquote_comma: tok.has_outside_dquote_comma,
                outside_dquote_eq_count: tok.outside_dquote_eq_count,
                split_piece_starts_with_dash: tok.split_piece_starts_with_dash,
            })
            .collect();
        if hook_args_could_skip_execution(tool, &arg_meta) {
            return None;
        }
    }
    if crate::runtime::cli_runner::requests_tool_help(tool, &args) {
        return None;
    }
    Some(AgyFastCliInvocation {
        tool: tool.as_str(),
        args,
        invoked_as_pack: crate::runtime::cli_runner::is_pack_alias(subcmd),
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

fn hook_quote_starts_cleanly(prefix: &str) -> bool {
    prefix.is_empty()
        || prefix.strip_suffix('=').is_some_and(|key| {
            !key.is_empty()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}

fn hook_quote_ends_cleanly(chars: &[char], idx: usize) -> bool {
    idx >= chars.len() || matches!(chars.get(idx).copied(), Some(' ' | '\t' | '&'))
}

fn scan_hook_double_quoted(
    chars: &[char],
    i: &mut usize,
    value: &mut String,
    has_comma: &mut bool,
    eq_count: &mut usize,
    after_delim: &mut bool,
    split_dash: &mut bool,
) -> Option<()> {
    let len = chars.len();
    *i += 1;
    let start_len = value.len();
    let mut closed = false;
    while *i < len {
        let ch = chars.get(*i).copied().unwrap_or('\0');
        if ch == '"' {
            closed = true;
            *i += 1;
            break;
        }
        // PowerShell Legacy and Windows-default `.cmd` passing strips `"` from space-free args
        // (`NeedQuotes` only re-quotes whitespace), so forbid `cmd.exe` operators/grouping inside
        // `"..."` and allow `^` only immediately before `[A-Za-z0-9_]`.
        if matches!(ch, '&' | '|' | ';' | '<' | '>' | '(' | ')') {
            return None;
        }
        if ch == '^' {
            let nxt = chars.get(*i + 1).copied()?;
            if !nxt.is_ascii_alphanumeric() && nxt != '_' {
                return None;
            }
        } else if ch == '\\' {
            // Only literal path backslashes before safe chars agree across POSIX, PowerShell,
            // and cmd.exe inside `"..."`; reject `\"`, `\\`, `\$`, etc.
            let nxt = chars.get(*i + 1).copied()?;
            if !nxt.is_ascii_alphanumeric() && !matches!(nxt, '_' | '.' | '-') {
                return None;
            }
        } else if ch == '$' && chars.get(*i + 1).copied() != Some('"') {
            // Allow trailing `"foo$"` (literal across sh/bash/zsh/PowerShell/cmd.exe); reject
            // any `$` that can expand a variable or subexpression.
            return None;
        }
        value.push(ch);
        *i += 1;
    }
    // Reject unclosed quotes, empty `""` (dropped under PowerShell Legacy / `.cmd` unquoting),
    // and any trailing text attached to the closing `"` (PowerShell splits `"foo"--help` into two
    // arguments and treats `""` as an escaped quote).
    if !closed || value.len() == start_len || !hook_quote_ends_cleanly(chars, *i) {
        return None;
    }
    let added = value.get(start_len..).unwrap_or("");
    if *after_delim && added.starts_with('-') {
        *split_dash = true;
    }
    *after_delim = false;
    // Space-free `"..."` tokens lose their outer `"` in PowerShell `Legacy`/`Windows` -> `.cmd`
    // dispatch, so any `,` or `=` inside them can split arguments in a `.cmd` shim just like
    // unquoted delimiters.
    if !added.bytes().any(|b| matches!(b, b' ' | b'\t')) {
        let mut inner_after_delim = false;
        for ch in added.chars() {
            if ch == ',' {
                *has_comma = true;
                inner_after_delim = true;
            } else if ch == '=' {
                *eq_count += 1;
                inner_after_delim = true;
            } else {
                if inner_after_delim && ch == '-' {
                    *split_dash = true;
                }
                inner_after_delim = false;
            }
        }
    }
    Some(())
}

fn scan_hook_single_quoted(
    chars: &[char],
    i: &mut usize,
    value: &mut String,
    has_comma: &mut bool,
    eq_count: &mut usize,
    after_delim: &mut bool,
    split_dash: &mut bool,
) -> Option<()> {
    let len = chars.len();
    *i += 1;
    let start_len = value.len();
    // Reject single-quoted strings starting with `"` (e.g. `'"--help"'`, `'""--help'`, `'"--text"'`):
    // PowerShell Legacy argument passing strips outer `'...'` and passes inner `"` to Windows
    // CommandLineToArgvW, which strips `"` and exposes `--help` / `--text` as a flag.
    if chars.get(*i).copied() == Some('"') {
        return None;
    }
    let mut closed = false;
    let mut dquote_count = 0usize;
    let mut prev_was_dquote = false;
    let mut piece_start_seen_non_quote = !*after_delim;
    while *i < len {
        let ch = chars.get(*i).copied().unwrap_or('\0');
        if ch == '\'' {
            closed = true;
            *i += 1;
            break;
        }
        // Windows cmd.exe does not treat `'` as a quote, so forbid characters that split words,
        // redirect, escape, or chain commands when unquoted in cmd.exe.
        if matches!(
            ch,
            ' ' | '\t' | '&' | '|' | ';' | '<' | '>' | '(' | ')' | '^' | '\\' | '%'
        ) {
            return None;
        }
        if ch == '"' {
            // Reject empty `""` pairs inside `'...'` and leave `piece_start_seen_non_quote`
            // unchanged because CommandLineToArgvW strips `"` before argv reaches the process.
            if prev_was_dquote {
                return None;
            }
            prev_was_dquote = true;
            dquote_count += 1;
        } else {
            prev_was_dquote = false;
            if dquote_count.is_multiple_of(2) && matches!(ch, ',' | '=') {
                if ch == ',' {
                    *has_comma = true;
                } else {
                    *eq_count += 1;
                }
                *after_delim = true;
                piece_start_seen_non_quote = false;
            } else if !piece_start_seen_non_quote {
                if ch == '-' {
                    *split_dash = true;
                }
                piece_start_seen_non_quote = true;
                *after_delim = false;
            }
        }
        value.push(ch);
        *i += 1;
    }
    // Reject unclosed quotes, empty `''` (dropped under PowerShell Legacy), unbalanced `"` (which
    // would stay open across `&&` in cmd.exe), and any trailing text attached to the closing `'`
    // (PowerShell splits `'foo'--help` and treats `''` as an escaped quote).
    if !closed
        || value.len() == start_len
        || !dquote_count.is_multiple_of(2)
        || !hook_quote_ends_cleanly(chars, *i)
    {
        return None;
    }
    Some(())
}

/// Strictly tokenize a printable-ASCII command line into `&&`-separated literal segments whose
/// word, quote, and operator boundaries cannot bypass execution across POSIX `sh`, `bash`, `zsh`,
/// PowerShell (`Standard`/`Windows`/`Legacy`), and Windows `cmd.exe`/`.cmd` shims. Returns `None`
/// on non-ASCII characters, control characters (except `\t`), backticks, `!`, two-or-more `%`,
/// expansions, redirections, `cmd.exe` operators inside quotes, empty quotes, mid-word quotes
/// (except `[A-Za-z0-9_-]+="val"`/`'val'`), or ambiguous cross-shell syntax, and tracks `,`/`=`
/// splits in unquoted, single-quoted, and space-free double-quoted tokens so Hook attribution
/// fails closed.
fn tokenize_guaranteed_hook_segments(cmd: &str) -> Option<Vec<Vec<CliSegmentToken>>> {
    let cmd = cmd.trim_matches([' ', '\t']);
    if cmd.is_empty() || !cmd.contains("--cli") {
        return None;
    }
    // Restrict Hook attribution to printable ASCII (plus `\t`) without `` ` `` or `!`: blocks
    // control chars, PowerShell Unicode curly quotes/spaces/line separators, backtick escapes and
    // substitutions, bash/zsh `!` negation/history expansion, and cmd.exe `!VAR!` delayed expansion.
    if !cmd
        .bytes()
        .all(|b| b == b'\t' || ((0x20..=0x7E).contains(&b) && !matches!(b, b'`' | b'!')))
    {
        return None;
    }
    // Any command line with two or more `%` characters can expand `%VAR%` in Windows cmd.exe
    // Phase 1 regardless of quoting; at most one `%` (e.g. `--format=%s`) cannot expand.
    if cmd.bytes().filter(|&b| b == b'%').count() >= 2 {
        return None;
    }

    let chars: Vec<char> = cmd.chars().collect();
    let len = chars.len();
    let mut segments: Vec<Vec<CliSegmentToken>> = Vec::new();
    let mut current: Vec<CliSegmentToken> = Vec::new();
    let mut i = 0usize;

    while i < len {
        while i < len && matches!(chars.get(i).copied(), Some(' ' | '\t')) {
            i += 1;
        }
        if i >= len {
            break;
        }
        if chars.get(i).copied() == Some('#') {
            // Trailing `#` prose comment: allow only plain prose with no `-` flags or shell
            // operators so Windows cmd.exe (which ignores `#`) cannot see `--help` or `&&`.
            if current.is_empty() {
                return None;
            }
            let comment = chars.get(i + 1..)?;
            if comment.iter().all(|&c| {
                c.is_ascii_alphanumeric() || matches!(c, ' ' | '\t' | '_' | '.' | ',' | ':')
            }) {
                break;
            }
            return None;
        }
        if chars.get(i).copied() == Some('&') {
            if chars.get(i + 1).copied() != Some('&') || current.is_empty() {
                return None;
            }
            segments.push(std::mem::take(&mut current));
            i += 2;
            while i < len && matches!(chars.get(i).copied(), Some(' ' | '\t')) {
                i += 1;
            }
            if i >= len {
                return None;
            }
            continue;
        }

        let starts_quoted = matches!(chars.get(i).copied(), Some('\'' | '"'));
        let mut value = String::new();
        let mut has_unquoted_glob = false;
        let mut has_literal_dot = false;
        let mut starts_with_safe_glob_anchor = false;
        let mut has_outside_dquote_comma = false;
        let mut outside_dquote_eq_count = 0usize;
        let mut after_delim = false;
        let mut split_piece_starts_with_dash = false;

        while i < len {
            let ch = chars.get(i).copied().unwrap_or('\0');
            if matches!(ch, ' ' | '\t' | '&') {
                break;
            }
            if ch == '"' {
                // Allow quotes only at token start (`"val"`) or immediately after `[A-Za-z0-9_-]+=`
                // (`--flag="val"`); mid-word quotes such as `."--help"` split into two tokens in
                // PowerShell (`[".", "--help"]`).
                if !hook_quote_starts_cleanly(&value) {
                    return None;
                }
                let before_len = value.len();
                scan_hook_double_quoted(
                    &chars,
                    &mut i,
                    &mut value,
                    &mut has_outside_dquote_comma,
                    &mut outside_dquote_eq_count,
                    &mut after_delim,
                    &mut split_piece_starts_with_dash,
                )?;
                let added = value.get(before_len..).unwrap_or("");
                if before_len == 0
                    && !has_unquoted_glob
                    && added
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '/')
                {
                    starts_with_safe_glob_anchor = true;
                }
                if added.contains('.') {
                    has_literal_dot = true;
                }
                continue;
            }
            if ch == '\'' {
                if !hook_quote_starts_cleanly(&value) {
                    return None;
                }
                let before_len = value.len();
                scan_hook_single_quoted(
                    &chars,
                    &mut i,
                    &mut value,
                    &mut has_outside_dquote_comma,
                    &mut outside_dquote_eq_count,
                    &mut after_delim,
                    &mut split_piece_starts_with_dash,
                )?;
                let added = value.get(before_len..).unwrap_or("");
                if before_len == 0
                    && !has_unquoted_glob
                    && added
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '/')
                {
                    starts_with_safe_glob_anchor = true;
                }
                if added.contains('.') {
                    has_literal_dot = true;
                }
                continue;
            }
            if ch == '\\' {
                // Allow unquoted `\` only as an interior Windows path separator (e.g. `src\lib.rs`
                // or `--path=src\lib.rs`), never in a flag name or before quotes/operators/globs.
                if value.is_empty() || (value.starts_with('-') && !value.contains('=')) {
                    return None;
                }
                let prev_ok = value
                    .chars()
                    .last()
                    .is_some_and(|p| p.is_ascii_alphanumeric() || matches!(p, '_' | '.'));
                let next_ok = chars
                    .get(i + 1)
                    .copied()
                    .is_some_and(|n| n.is_ascii_alphanumeric() || matches!(n, '_' | '.'));
                if !prev_ok || !next_ok {
                    return None;
                }
                after_delim = false;
                value.push(ch);
                i += 1;
                continue;
            }
            if matches!(ch, '*' | '?') {
                has_unquoted_glob = true;
                after_delim = false;
                value.push(ch);
                i += 1;
                continue;
            }
            if ch.is_ascii_alphanumeric()
                || matches!(ch, '_' | '-' | '.' | '/' | ':' | '=' | ',' | '+' | '@')
            {
                if value.is_empty() && !starts_quoted && matches!(ch, '@' | ':') {
                    return None;
                }
                if ch == ',' {
                    has_outside_dquote_comma = true;
                    after_delim = true;
                } else if ch == '=' {
                    outside_dquote_eq_count += 1;
                    after_delim = true;
                } else {
                    if after_delim && ch == '-' {
                        split_piece_starts_with_dash = true;
                    }
                    after_delim = false;
                }
                if ch == '.' {
                    has_literal_dot = true;
                }
                if value.is_empty()
                    && !has_unquoted_glob
                    && (ch.is_ascii_alphanumeric() || ch == '/')
                {
                    starts_with_safe_glob_anchor = true;
                }
                value.push(ch);
                i += 1;
                continue;
            }
            return None;
        }

        if has_unquoted_glob && !has_literal_dot && !starts_with_safe_glob_anchor {
            return None;
        }
        current.push(CliSegmentToken {
            value,
            starts_quoted,
            has_unquoted_glob,
            has_outside_dquote_comma,
            outside_dquote_eq_count,
            split_piece_starts_with_dash,
        });
    }

    if !current.is_empty() {
        segments.push(current);
    }
    if segments.is_empty() {
        None
    } else {
        Some(segments)
    }
}

/// True only for a literal `cd <dir>` directory-change segment that cannot terminate the shell,
/// modify shell execution/alias/hash state, or skip the following `&&` segment in any shell.
fn is_safe_hook_cd_segment(tokens: &[CliSegmentToken]) -> bool {
    let [cmd, dir] = tokens else {
        return false;
    };
    !cmd.starts_quoted
        && cmd.value == "cd"
        && !cmd.has_unquoted_glob
        && !cmd.has_outside_dquote_comma
        && cmd.outside_dquote_eq_count == 0
        && !dir.value.is_empty()
        && !dir.value.starts_with('-')
        && !dir.has_unquoted_glob
        && !dir.has_outside_dquote_comma
        && dir.outside_dquote_eq_count == 0
}

/// Extract an `agy-fast --cli` tool name ONLY when the command is a printable-ASCII direct
/// literal invocation — optionally preceded by a single literal `cd <dir> &&` — with no shell
/// expansions, redirections, control characters, Unicode quote/separator ambiguity, arbitrary
/// chained commands, or help/skip flags, guaranteeing that exit code 0 proves the CLI executed
/// across POSIX `sh`, `bash`, `zsh`, PowerShell, and Windows `cmd.exe`.
#[must_use]
pub(crate) fn extract_guaranteed_agy_fast_cli_tool(cmd: &str) -> Option<&'static str> {
    let segments = tokenize_guaranteed_hook_segments(cmd)?;
    let cli_segment = match segments.as_slice() {
        [only] => only,
        [first, second] if is_safe_hook_cd_segment(first) => second,
        _ => return None,
    };
    parse_agy_fast_cli_tokens(cli_segment, CliSource::Hook).map(|inv| inv.tool)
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

use super::{
    BACKSLASH_QUOTE_RE, CMD_ENV_VAR_RE, CMD_NUL_REDIR_RE, CMD_QUOTED_SET_AT_POS_RE,
    CMD_UNQUOTED_KW_RE, CMD_UNQUOTED_MAIN_RE, EXPLICIT_PS_INVOCATION_RE,
    ExplicitWindowsPowerShellInvocation, PS_CMDLET_INNER_RE, PS_DOUBLE_QUOTABLE_VAR_INNER_RE,
    PS_UNQUOTED_AUTO_VAR_INNER_RE, PS_UNQUOTED_OTHER_RE, PS_WRAPPER_BIN_HEAD_RE, REM_LINE_RE,
    SAFE_FIRST_TOK_RE, UNWRAP_FORBIDDEN_META_RE, UNWRAP_SAFE_BINS, WindowsPowerShellBin,
};

// --- Lookaround-free regex helpers ---

fn prev_byte_not_backslash_or_backtick(s: &str, start: usize) -> bool {
    if start == 0 {
        return true;
    }
    !matches!(s.as_bytes().get(start - 1), Some(b'\\' | b'`'))
}

fn next_byte_not_dash(s: &str, end: usize) -> bool {
    !matches!(s.as_bytes().get(end), Some(b'-'))
}

fn matches_ps_double_quotable_var(s: &str) -> bool {
    let Some(re) = PS_DOUBLE_QUOTABLE_VAR_INNER_RE.as_ref() else {
        return false;
    };
    re.find_iter(s)
        .any(|m| prev_byte_not_backslash_or_backtick(s, m.start()))
}

fn matches_ps_unquoted_syntax(s: &str) -> bool {
    if PS_UNQUOTED_OTHER_RE.as_ref().is_some_and(|r| r.is_match(s)) {
        return true;
    }
    let Some(re) = PS_UNQUOTED_AUTO_VAR_INNER_RE.as_ref() else {
        return false;
    };
    re.find_iter(s)
        .any(|m| prev_byte_not_backslash_or_backtick(s, m.start()))
}

fn matches_ps_cmdlet(s: &str) -> bool {
    let Some(re) = PS_CMDLET_INNER_RE.as_ref() else {
        return false;
    };
    re.find_iter(s).any(|m| next_byte_not_dash(s, m.end()))
}

pub(super) fn matches_cmd_env_var(s: &str) -> bool {
    CMD_ENV_VAR_RE.as_ref().is_some_and(|r| r.is_match(s))
}

pub(super) fn matches_cmd_unquoted_syntax(s: &str) -> bool {
    if CMD_UNQUOTED_MAIN_RE.as_ref().is_some_and(|r| r.is_match(s)) {
        return true;
    }
    if CMD_UNQUOTED_KW_RE
        .as_ref()
        .is_some_and(|r| r.find_iter(s).any(|m| next_byte_not_dash(s, m.end())))
    {
        return true;
    }
    if let Some(re) = CMD_NUL_REDIR_RE.as_ref() {
        for m in re.find_iter(s) {
            if !prev_byte_not_backslash_or_backtick(s, m.start()) {
                continue;
            }
            let after_ok = match s.as_bytes().get(m.end()) {
                None => true,
                Some(&b) => b.is_ascii_whitespace() || matches!(b, b';' | b'&' | b'|' | b')'),
            };
            if after_ok {
                return true;
            }
        }
    }
    false
}

pub(super) fn match_ps_wrapper_bin(trimmed: &str) -> Option<&str> {
    let re = PS_WRAPPER_BIN_HEAD_RE.as_ref()?;
    let m = re.find(trimmed)?;
    let rest = trimmed.get(m.end()..)?;
    if rest.chars().next().is_some_and(char::is_whitespace) {
        Some(m.as_str())
    } else {
        None
    }
}

pub(super) fn is_ps_line_continuation_tail(trimmed_code: &str) -> bool {
    let t = trimmed_code.trim_end();
    if t.is_empty() {
        return false;
    }
    if t.ends_with("&&") || t.ends_with("||") {
        return true;
    }
    let Some(last) = t.chars().next_back() else {
        return false;
    };
    if matches!(last, '`' | '|' | ',' | '{' | '(' | '=') {
        return true;
    }
    if last == '+' {
        let before = t.strip_suffix('+').unwrap_or("");
        return !before.ends_with('+');
    }
    false
}

pub(super) fn win_basename(p: &str) -> &str {
    p.rsplit(['\\', '/']).next().unwrap_or(p)
}

pub(super) fn has_ascii_ext(s: &str, exts: &[&str]) -> bool {
    let lower = s.to_ascii_lowercase();
    exts.iter().any(|e| lower.ends_with(e))
}

pub(super) fn is_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b.first().is_some_and(u8::is_ascii_alphabetic) && b.get(1) == Some(&b':')
}

pub(super) fn is_ps_flag_prefix(flag: &str, canonical_lower: &str, min_len: usize) -> bool {
    let lower = flag.to_ascii_lowercase();
    lower.len() >= min_len && canonical_lower.starts_with(&lower)
}

pub(super) fn is_no_logo_flag(flag: &str) -> bool {
    is_ps_flag_prefix(flag, "-nologo", 4)
}

pub(super) fn is_no_profile_flag(flag: &str) -> bool {
    is_ps_flag_prefix(flag, "-noprofile", 4)
}

pub(super) fn is_non_interactive_flag(flag: &str) -> bool {
    is_ps_flag_prefix(flag, "-noninteractive", 5)
}

pub(super) fn is_benign_ps_flag(flag: &str) -> bool {
    is_no_logo_flag(flag) || is_no_profile_flag(flag) || is_non_interactive_flag(flag)
}

pub(super) fn is_execution_policy_flag(flag: &str) -> bool {
    flag.eq_ignore_ascii_case("-ep") || is_ps_flag_prefix(flag, "-executionpolicy", 3)
}

/// Preserves caller-supplied PowerShell flags and appends missing `-NoLogo`, `-NoProfile`,
/// and `-NonInteractive` flags.
#[must_use]
pub fn merge_windows_powershell_flags(extra_flags: &[String]) -> Vec<String> {
    let mut merged = extra_flags.to_vec();
    let mut has_no_logo = false;
    let mut has_no_profile = false;
    let mut has_non_interactive = false;
    let mut i = 0;
    while i < extra_flags.len() {
        let Some(flag) = extra_flags.get(i) else {
            break;
        };
        if is_execution_policy_flag(flag) {
            i += 2;
            continue;
        }
        if is_no_logo_flag(flag) {
            has_no_logo = true;
        } else if is_no_profile_flag(flag) {
            has_no_profile = true;
        } else if is_non_interactive_flag(flag) {
            has_non_interactive = true;
        }
        i += 1;
    }
    if !has_no_logo {
        merged.push("-NoLogo".to_owned());
    }
    if !has_no_profile {
        merged.push("-NoProfile".to_owned());
    }
    if !has_non_interactive {
        merged.push("-NonInteractive".to_owned());
    }
    merged
}

pub(super) fn has_safe_balanced_double_quotes(text: &str) -> bool {
    if BACKSLASH_QUOTE_RE
        .as_ref()
        .is_some_and(|r| r.is_match(text))
    {
        return false;
    }
    text.bytes().filter(|&b| b == b'"').count() % 2 == 0
}

pub(super) fn take_first_non_ws(s: &str) -> Option<&str> {
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    if end == 0 { None } else { s.get(..end) }
}

/// Unwraps trivial `powershell -Command "..."` / `pwsh -c "..."` wrappers around
/// single allowlisted cross-platform CLI binaries.
pub fn unwrap_trivial_windows_powershell_command(command: &str) -> String {
    let trimmed = command.trim();
    let Some(bin_match) = match_ps_wrapper_bin(trimmed) else {
        return command.to_owned();
    };
    let mut rest = trimmed.get(bin_match.len()..).unwrap_or("");
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return command.to_owned();
        }
        let Some(tok) = take_first_non_ws(rest) else {
            return command.to_owned();
        };
        rest = rest.get(tok.len()..).unwrap_or("");
        if tok.eq_ignore_ascii_case("-command") || tok.eq_ignore_ascii_case("-c") {
            if !rest.chars().next().is_some_and(char::is_whitespace) {
                return command.to_owned();
            }
            break;
        }
        if !is_benign_ps_flag(tok) {
            return command.to_owned();
        }
    }

    let payload = rest.trim();
    if payload.is_empty() {
        return command.to_owned();
    }
    let first_byte = payload.as_bytes().first().copied();
    let inner = if matches!(first_byte, Some(b'"' | b'\'')) {
        let quote = if first_byte == Some(b'"') { '"' } else { '\'' };
        if payload.len() < 2
            || payload.get(1..).and_then(|s| s.find(quote)) != Some(payload.len() - 2)
        {
            return command.to_owned();
        }
        let raw_inner = payload.get(1..payload.len() - 1).unwrap_or("");
        if quote == '"' && raw_inner.ends_with('\\') {
            return command.to_owned();
        }
        let t = raw_inner.trim();
        if quote == '\'' && t.contains('"') && !has_safe_balanced_double_quotes(t) {
            return command.to_owned();
        }
        t
    } else {
        if matches!(first_byte, Some(b'-' | b'&' | b'.' | b'/' | b'\\')) {
            return command.to_owned();
        }
        if payload.contains('"') && !has_safe_balanced_double_quotes(payload) {
            return command.to_owned();
        }
        payload
    };

    if inner.is_empty()
        || UNWRAP_FORBIDDEN_META_RE
            .as_ref()
            .is_some_and(|r| r.is_match(inner))
    {
        return command.to_owned();
    }
    let Some(first_tok) = take_first_non_ws(inner) else {
        return command.to_owned();
    };
    if !SAFE_FIRST_TOK_RE
        .as_ref()
        .is_some_and(|r| r.is_match(first_tok))
    {
        return command.to_owned();
    }
    let lower_tok = first_tok.to_ascii_lowercase();
    let base_bin = lower_tok
        .strip_suffix(".exe")
        .or_else(|| lower_tok.strip_suffix(".cmd"))
        .or_else(|| lower_tok.strip_suffix(".bat"))
        .unwrap_or(&lower_tok);
    if !UNWRAP_SAFE_BINS.contains(base_bin) || needs_powershell_on_windows(inner) {
        return command.to_owned();
    }
    inner.to_owned()
}

fn is_ps_backtick_dq_escape(chars: &[char], bt_idx: usize, saw_template_bt: bool) -> bool {
    if saw_template_bt || chars.get(bt_idx + 1) != Some(&'"') {
        return false;
    }
    let mut k = bt_idx + 2;
    while let Some(&c) = chars.get(k) {
        if c == '\n' || c == '\r' {
            return false;
        }
        if c == '"' {
            return true;
        }
        k += 1;
    }
    false
}

pub(super) fn has_single_quote_after(chars: &[char], start: usize) -> bool {
    chars.get(start..).is_some_and(|s| s.contains(&'\''))
}

fn has_ps_semicolon_chaining(command: &str, without_single: &str, unquoted: &str) -> bool {
    if matches_cmd_env_var(without_single)
        || matches_cmd_unquoted_syntax(unquoted)
        || unquoted.contains("&&")
        || unquoted.contains("||")
    {
        return false;
    }
    let chars: Vec<char> = command.chars().collect();
    let byte_offsets: Vec<usize> = command.char_indices().map(|(b, _)| b).collect();
    let mut quote: Option<char> = None;
    let mut saw_template_bt = false;
    let mut saw_leading_token = false;
    let mut at_stmt_start = true;
    let mut has_semi_chain = false;
    let mut i = 0;

    while let Some(&ch) = chars.get(i) {
        let next = chars.get(i + 1).copied();
        if quote == Some('\'') {
            if ch == '\'' {
                if next == Some('\'') {
                    i += 1;
                } else {
                    quote = None;
                }
            }
            i += 1;
            continue;
        }
        if quote == Some('"') {
            if ch == '\\' && matches!(next, Some('\\' | '"')) {
                i += 2;
                continue;
            }
            if ch == '`' {
                if next == Some('`') {
                    i += 2;
                    continue;
                }
                if is_ps_backtick_dq_escape(&chars, i, saw_template_bt) {
                    i += 2;
                    continue;
                }
                if next != Some('"') {
                    saw_template_bt = true;
                }
                i += 1;
                continue;
            }
            if ch == '"' {
                if next == Some('"') {
                    i += 1;
                } else {
                    quote = None;
                    saw_template_bt = false;
                }
            }
            i += 1;
            continue;
        }
        if ch == '\'' {
            let prev = if i > 0 {
                chars.get(i - 1).copied()
            } else {
                None
            };
            let prev_ok = prev.is_none_or(|p| {
                p.is_whitespace() || matches!(p, '=' | ';' | '|' | '&' | '(' | '{' | ',')
            });
            if prev_ok && has_single_quote_after(&chars, i + 1) {
                quote = Some('\'');
            }
            saw_leading_token = true;
            at_stmt_start = false;
            i += 1;
            continue;
        }
        if ch == '"' {
            quote = Some('"');
            saw_template_bt = false;
            saw_leading_token = true;
            at_stmt_start = false;
            i += 1;
            continue;
        }
        if ch == ';' {
            let prev = if i > 0 {
                chars.get(i - 1).copied()
            } else {
                None
            };
            let prev_prev = if i > 1 {
                chars.get(i - 2).copied()
            } else {
                None
            };
            let is_escaped = matches!(prev, Some('^' | '`'))
                || (prev == Some('\\') && (i == 1 || prev_prev.is_some_and(char::is_whitespace)));
            if saw_leading_token && !is_escaped && matches!(next, Some(' ' | '\t')) {
                let mut j = i + 1;
                while matches!(chars.get(j), Some(' ' | '\t')) {
                    j += 1;
                }
                if let Some(&after) = chars.get(j)
                    && !matches!(after, '\r' | '\n' | ';')
                {
                    has_semi_chain = true;
                }
            }
            at_stmt_start = true;
            i += 1;
            continue;
        }
        if ch == '&' {
            let prev = if i > 0 {
                chars.get(i - 1).copied()
            } else {
                None
            };
            if prev != Some('>') && !at_stmt_start {
                return false;
            }
            if at_stmt_start {
                saw_leading_token = true;
                at_stmt_start = false;
            }
            i += 1;
            continue;
        }
        if matches!(ch, '\r' | '\n') {
            saw_leading_token = false;
            at_stmt_start = true;
            i += 1;
            continue;
        }
        if matches!(ch, '|' | '(' | '{') {
            at_stmt_start = true;
            i += 1;
            continue;
        }
        if matches!(ch, ' ' | '\t') {
            i += 1;
            continue;
        }
        if at_stmt_start
            && let Some(&boff) = byte_offsets.get(i)
            && let Some(slice) = command.get(boff..)
            && CMD_QUOTED_SET_AT_POS_RE
                .as_ref()
                .is_some_and(|r| r.is_match(slice))
        {
            return false;
        }
        saw_leading_token = true;
        at_stmt_start = false;
        i += 1;
    }
    has_semi_chain
}

/// Extracts standalone single-line `powershell`/`pwsh -Command ...` invocations.
pub fn extract_explicit_windows_powershell_invocation(
    command: &str,
) -> Option<ExplicitWindowsPowerShellInvocation> {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return None;
    }
    let bin_match = match_ps_wrapper_bin(trimmed)?;
    let raw_bin = bin_match.trim_matches(['"', '\'']).to_ascii_lowercase();
    let requested_bin = if raw_bin.starts_with("pwsh") {
        WindowsPowerShellBin::Pwsh
    } else {
        WindowsPowerShellBin::PowerShellExe
    };

    let mut rest = trimmed.get(bin_match.len()..)?;
    loop {
        rest = rest.trim_start();
        let tok = take_first_non_ws(rest)?;
        rest = rest.get(tok.len()..)?;
        if tok.eq_ignore_ascii_case("-command") || tok.eq_ignore_ascii_case("-c") {
            if !rest.chars().next().is_some_and(char::is_whitespace) {
                return None;
            }
            break;
        }
        if !is_benign_ps_flag(tok) {
            return None;
        }
    }
    let payload = rest.trim();
    if payload.is_empty() || matches_cmd_env_var(payload) {
        return None;
    }
    let first = payload.as_bytes().first().copied()?;
    let script = if matches!(first, b'"' | b'\'') {
        let quote = char::from(first);
        if payload.len() < 2
            || payload.get(1..).and_then(|s| s.find(quote)) != Some(payload.len() - 2)
        {
            return None;
        }
        let raw_inner = payload.get(1..payload.len() - 1)?;
        if quote == '"' && raw_inner.ends_with('\\') {
            return None;
        }
        raw_inner.trim()
    } else {
        if first == b'-'
            || payload
                .bytes()
                .any(|b| matches!(b, b'&' | b'|' | b'<' | b'>' | b'^' | b'"' | b'`' | b'\''))
        {
            return None;
        }
        payload
    };
    if script.is_empty() {
        return None;
    }
    Some(ExplicitWindowsPowerShellInvocation {
        requested_bin,
        script: script.to_owned(),
    })
}

pub(super) fn strip_quoted_spans(command: &str, strip_double_quotes: bool) -> String {
    let chars: Vec<char> = command.chars().collect();
    let mut out = String::with_capacity(command.len());
    let mut quote: Option<char> = None;
    let mut saw_template_bt = false;
    let mut i = 0;

    while let Some(&ch) = chars.get(i) {
        let next = chars.get(i + 1).copied();
        if quote == Some('\'') {
            if ch == '\'' {
                if next == Some('\'') {
                    i += 1;
                } else {
                    quote = None;
                    out.push(' ');
                }
            }
            i += 1;
            continue;
        }
        if quote == Some('"') {
            if ch == '\\'
                && let Some(n) = next.filter(|&c| c == '\\' || c == '"')
            {
                if !strip_double_quotes {
                    out.push(ch);
                    out.push(n);
                }
                i += 2;
                continue;
            }
            if ch == '`' {
                if next == Some('`') {
                    if !strip_double_quotes {
                        out.push_str("``");
                    }
                    i += 2;
                    continue;
                }
                if is_ps_backtick_dq_escape(&chars, i, saw_template_bt) {
                    if !strip_double_quotes {
                        out.push_str("`\"");
                    }
                    i += 2;
                    continue;
                }
                if next != Some('"') {
                    saw_template_bt = true;
                }
                if !strip_double_quotes {
                    out.push(ch);
                }
                i += 1;
                continue;
            }
            if ch == '"' {
                if next == Some('"') {
                    if !strip_double_quotes {
                        out.push_str("\"\"");
                    }
                    i += 2;
                    continue;
                }
                quote = None;
                saw_template_bt = false;
                out.push(if strip_double_quotes { ' ' } else { '"' });
                i += 1;
                continue;
            }
            if !strip_double_quotes {
                out.push(ch);
            }
            i += 1;
            continue;
        }
        if ch == '\'' {
            let prev = if i > 0 {
                chars.get(i - 1).copied()
            } else {
                None
            };
            let prev_ok = prev.is_none_or(|p| {
                p.is_whitespace() || matches!(p, '=' | ';' | '|' | '&' | '(' | '{' | ',')
            });
            if prev_ok && has_single_quote_after(&chars, i + 1) {
                quote = Some('\'');
                out.push(' ');
            } else {
                out.push(ch);
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            quote = Some('"');
            saw_template_bt = false;
            out.push(if strip_double_quotes { ' ' } else { '"' });
            i += 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// Returns true only when `command` has an embedded line break after trimming.
#[must_use]
pub fn has_embedded_newline(command: &str) -> bool {
    command.trim().bytes().any(|b| matches!(b, b'\r' | b'\n'))
}

pub(super) fn is_cmd_comment_prefix(s: &str) -> bool {
    s.starts_with("::") || REM_LINE_RE.as_ref().is_some_and(|r| r.is_match(s))
}

pub(super) fn advance_cmd_line_quote_state(
    line: &str,
    initial_quote: Option<char>,
    has_following_sq: bool,
    allow_bt_escape: bool,
) -> Option<char> {
    let mut quote = initial_quote;
    if quote.is_none() && is_cmd_comment_prefix(line.trim_start()) {
        return None;
    }
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while let Some(&ch) = chars.get(i) {
        if quote == Some('\'') {
            if ch == '\'' {
                if chars.get(i + 1) == Some(&'\'') {
                    i += 1;
                } else {
                    quote = None;
                }
            }
            i += 1;
            continue;
        }
        if quote == Some('"') {
            if ch == '\\' {
                let mut bs = 0;
                while chars.get(i + bs) == Some(&'\\') {
                    bs += 1;
                }
                if chars.get(i + bs) == Some(&'"') {
                    if bs % 2 == 0 {
                        quote = None;
                    }
                    i += bs + 1;
                    continue;
                }
                i += bs;
                continue;
            }
            if allow_bt_escape && ch == '`' {
                let mut bt = 0;
                while chars.get(i + bt) == Some(&'`') {
                    bt += 1;
                }
                if chars.get(i + bt) == Some(&'"') && bt % 2 == 1 {
                    i += bt + 1;
                    continue;
                }
                i += bt;
                continue;
            }
            if ch == '"' {
                if chars.get(i + 1) == Some(&'"') {
                    i += 1;
                } else {
                    quote = None;
                }
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            quote = Some('"');
            i += 1;
            continue;
        }
        if ch == '\'' {
            let prev = if i > 0 {
                chars.get(i - 1).copied()
            } else {
                None
            };
            let prev_ok = prev.is_none_or(|p| p.is_whitespace() || p == '=');
            if prev_ok && (has_following_sq || has_single_quote_after(&chars, i + 1)) {
                quote = Some('\'');
            }
        }
        i += 1;
    }
    quote
}

pub(super) fn is_explicit_ps_line(line: &str) -> bool {
    EXPLICIT_PS_INVOCATION_RE
        .as_ref()
        .is_some_and(|r| r.is_match(line))
}

fn strip_explicit_ps_lines(command: &str) -> String {
    if !has_embedded_newline(command) {
        return if is_explicit_ps_line(command) {
            String::new()
        } else {
            command.to_owned()
        };
    }
    let lines: Vec<&str> = command
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let last_sq_line = lines.iter().rposition(|l| l.contains('\''));
    let mut kept: Vec<&str> = Vec::new();
    let mut quote: Option<char> = None;
    let mut skipping = false;
    for (idx, line) in lines.iter().enumerate() {
        let has_following = last_sq_line.is_some_and(|last| idx < last);
        if skipping {
            quote = advance_cmd_line_quote_state(line, quote, has_following, true);
            if quote.is_none() {
                skipping = false;
            }
            continue;
        }
        if quote.is_none() && is_explicit_ps_line(line) {
            let end_q = advance_cmd_line_quote_state(line, None, has_following, true);
            if end_q.is_some() {
                quote = end_q;
                skipping = true;
            }
            continue;
        }
        kept.push(line);
        quote = advance_cmd_line_quote_state(line, quote, has_following, false);
    }
    kept.join("\n").trim().to_owned()
}

/// Detects whether a Windows command uses PowerShell syntax.
#[must_use]
pub fn needs_powershell_on_windows(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    let inspectable = strip_explicit_ps_lines(trimmed);
    if inspectable.is_empty() {
        return false;
    }
    let without_single = strip_quoted_spans(&inspectable, false);
    if matches_ps_double_quotable_var(&without_single) {
        return true;
    }
    let unquoted = strip_quoted_spans(&inspectable, true);
    matches_ps_unquoted_syntax(&unquoted)
        || matches_ps_cmdlet(&unquoted)
        || has_ps_semicolon_chaining(&inspectable, &without_single, &unquoted)
}

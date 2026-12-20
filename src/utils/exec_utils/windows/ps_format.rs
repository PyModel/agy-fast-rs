use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

use super::ps_parse::{
    has_embedded_newline, has_single_quote_after, is_benign_ps_flag, is_cmd_comment_prefix,
    is_execution_policy_flag, is_ps_line_continuation_tail, match_ps_wrapper_bin,
    take_first_non_ws,
};
use super::{
    PS_FAIL_FAST_STMT_CHECK, PS_NEXT_BLOCK_CONT_RE, PS_NON_INVOCATION_TAIL_RE, PS_UTF8_PREFIX,
    ParsedExplicitPowerShell,
};

#[derive(Default)]
struct PsScanState {
    quote: Option<char>,
    here_quote: Option<char>,
    in_block_comment: bool,
    brace_depth: usize,
    paren_depth: usize,
    bracket_depth: usize,
}

fn scan_ps_line(line: &str, state: &mut PsScanState) -> (String, bool) {
    let mut start_idx = 0usize;
    let mut code_part = String::new();
    let chars: Vec<char> = line.chars().collect();
    if let Some(hq) = state.here_quote {
        let close = if hq == '"' { "\"@" } else { "'@" };
        if !line.starts_with(close) {
            return (String::new(), true);
        }
        state.here_quote = None;
        code_part.push_str(" __STR__ ");
        start_idx = 2;
    }
    let mut j = start_idx;
    while let Some(&ch) = chars.get(j) {
        let next = chars.get(j + 1).copied();
        if state.in_block_comment {
            if ch == '#' && next == Some('>') {
                state.in_block_comment = false;
                j += 2;
                continue;
            }
            j += 1;
            continue;
        }
        if state.quote == Some('\'') {
            if ch == '\'' {
                if next == Some('\'') {
                    j += 2;
                    continue;
                }
                state.quote = None;
                if code_part.is_empty() {
                    code_part.push_str(" __STR__ ");
                }
            }
            j += 1;
            continue;
        }
        if state.quote == Some('"') {
            if ch == '`' && next.is_some() {
                j += 2;
                continue;
            }
            if ch == '"' {
                if next == Some('"') {
                    j += 2;
                    continue;
                }
                state.quote = None;
                if code_part.is_empty() {
                    code_part.push_str(" __STR__ ");
                }
            }
            j += 1;
            continue;
        }
        if ch == '<' && next == Some('#') {
            state.in_block_comment = true;
            j += 2;
            continue;
        }
        if ch == '#' {
            break;
        }
        if ch == '`'
            && let Some(n) = next
        {
            code_part.push(ch);
            code_part.push(n);
            j += 2;
            continue;
        }
        if ch == '@'
            && let Some(q) = next.filter(|&c| c == '"' || c == '\'')
            && chars
                .get(j + 2..)
                .is_some_and(|rest| rest.iter().all(|c| c.is_whitespace()))
        {
            state.here_quote = Some(q);
            break;
        }
        if ch == '\'' || ch == '"' {
            state.quote = Some(ch);
            code_part.push_str(" __STR__ ");
            j += 1;
            continue;
        }
        match ch {
            '{' => state.brace_depth += 1,
            '}' => state.brace_depth = state.brace_depth.saturating_sub(1),
            '(' => state.paren_depth += 1,
            ')' => state.paren_depth = state.paren_depth.saturating_sub(1),
            '[' => state.bracket_depth += 1,
            ']' => state.bracket_depth = state.bracket_depth.saturating_sub(1),
            _ => {}
        }
        code_part.push(ch);
        j += 1;
    }
    (code_part, false)
}

fn format_single_ps_line(line: &str) -> String {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let indent_len = line.len().saturating_sub(trimmed.len());
    let indent = line.get(..indent_len).unwrap_or("");
    let chars: Vec<char> = trimmed.chars().collect();
    let Some(&quote) = chars.first().filter(|&&c| c == '"' || c == '\'') else {
        return line.to_owned();
    };
    let mut idx = 1;
    while let Some(&ch) = chars.get(idx) {
        if quote == '"' && ch == '`' && idx + 1 < chars.len() {
            idx += 2;
            continue;
        }
        if ch == quote {
            if chars.get(idx + 1) == Some(&quote) {
                idx += 2;
                continue;
            }
            let after_byte = trimmed
                .char_indices()
                .nth(idx + 1)
                .map_or(trimmed.len(), |(b, _)| b);
            let after = trimmed.get(after_byte..).unwrap_or("");
            if !after.starts_with([' ', '\t']) {
                return line.to_owned();
            }
            let rest = after.trim_start_matches([' ', '\t']);
            if !rest.is_empty()
                && !rest.starts_with(['\r', '\n'])
                && PS_NON_INVOCATION_TAIL_RE
                    .as_ref()
                    .is_none_or(|r| !r.is_match(rest))
            {
                return format!("{indent}& {trimmed}");
            }
            return line.to_owned();
        }
        idx += 1;
    }
    line.to_owned()
}

/// Prepends `&` when a PowerShell command starts with a quoted executable path followed
/// by arguments.
#[must_use]
pub fn format_powershell_command(command: &str) -> String {
    if !command.bytes().any(|b| matches!(b, b'\r' | b'\n')) {
        let trimmed = command.trim();
        if !trimmed.starts_with(['"', '\'']) {
            return command.to_owned();
        }
        let formatted = format_single_ps_line(trimmed);
        return if formatted == trimmed {
            command.to_owned()
        } else {
            formatted
        };
    }
    let mut state = PsScanState::default();
    let mut out = String::with_capacity(command.len());
    let mut changed = false;
    let bytes = command.as_bytes();
    let mut pos = 0;
    while pos <= command.len() {
        let mut end = pos;
        while end < bytes.len() && !matches!(bytes.get(end), Some(b'\r' | b'\n')) {
            end += 1;
        }
        let line = command.get(pos..end).unwrap_or("");
        let sep_end = if bytes.get(end) == Some(&b'\r') && bytes.get(end + 1) == Some(&b'\n') {
            end + 2
        } else if end < bytes.len() {
            end + 1
        } else {
            end
        };
        let sep = command.get(end..sep_end).unwrap_or("");
        let formatted =
            if state.quote.is_none() && state.here_quote.is_none() && !state.in_block_comment {
                format_single_ps_line(line)
            } else {
                line.to_owned()
            };
        if formatted != line {
            changed = true;
        }
        out.push_str(&formatted);
        out.push_str(sep);
        let _ = scan_ps_line(line, &mut state);
        if sep_end == end {
            break;
        }
        pos = sep_end;
    }
    if changed { out } else { command.to_owned() }
}

fn peek_next_non_comment_ps_line(lines: &[&str], start_idx: usize) -> String {
    let mut in_block = false;
    for raw in lines.get(start_idx..).unwrap_or(&[]) {
        let chars: Vec<char> = raw.chars().collect();
        let mut code = String::new();
        let mut j = 0;
        while let Some(&ch) = chars.get(j) {
            let next = chars.get(j + 1).copied();
            if in_block {
                if ch == '#' && next == Some('>') {
                    in_block = false;
                    j += 2;
                    continue;
                }
                j += 1;
                continue;
            }
            if ch == '<' && next == Some('#') {
                in_block = true;
                j += 2;
                continue;
            }
            if ch == '#' {
                break;
            }
            code.push(ch);
            j += 1;
        }
        let t = code.trim();
        if !t.is_empty() {
            return t.to_owned();
        }
    }
    String::new()
}

/// Wraps top-level statements in a multiline PowerShell script with fail-fast checks.
pub fn wrap_multiline_powershell_fail_fast(script: &str) -> String {
    let lines: Vec<&str> = script
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut state = PsScanState::default();
    let mut pending_before_block = false;
    let mut out: Vec<String> = vec!["$global:LASTEXITCODE = $null".to_owned()];

    for (i, &line) in lines.iter().enumerate() {
        let was_in_multiline = state.quote.is_some() || state.here_quote.is_some();
        out.push(line.to_owned());
        let (code_part, stayed_here) = scan_ps_line(line, &mut state);
        if stayed_here {
            continue;
        }
        let trimmed_code = code_part.trim();
        if state.in_block_comment {
            if !trimmed_code.is_empty() && !is_ps_line_continuation_tail(trimmed_code) {
                pending_before_block = true;
            }
            continue;
        }
        let had_pending = pending_before_block;
        pending_before_block = false;
        if trimmed_code.is_empty() && !was_in_multiline && !had_pending {
            continue;
        }
        if state.quote.is_some()
            || state.here_quote.is_some()
            || state.brace_depth > 0
            || state.paren_depth > 0
            || state.bracket_depth > 0
        {
            continue;
        }
        if !trimmed_code.is_empty() && is_ps_line_continuation_tail(trimmed_code) {
            continue;
        }
        let next_line = peek_next_non_comment_ps_line(&lines, i + 1);
        if !next_line.is_empty()
            && PS_NEXT_BLOCK_CONT_RE
                .as_ref()
                .is_some_and(|r| r.is_match(&next_line))
        {
            continue;
        }
        out.push(PS_FAIL_FAST_STMT_CHECK.to_owned());
    }
    out.join("\n")
}

/// Prepends UTF-8 output encoding setup (and fail-fast checks for multiline scripts).
#[must_use]
pub fn build_powershell_utf8_command(command: &str) -> String {
    let trimmed = command.trim();
    if has_embedded_newline(trimmed) {
        let formatted = format_powershell_command(trimmed);
        format!(
            "{PS_UTF8_PREFIX}\n{}",
            wrap_multiline_powershell_fail_fast(&formatted)
        )
    } else {
        format!("{PS_UTF8_PREFIX} {}", format_powershell_command(command))
    }
}

/// Encodes a PowerShell script as UTF-16LE Base64 for `-EncodedCommand`.
#[must_use]
pub fn encode_powershell_command(script: &str) -> String {
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    BASE64_STANDARD.encode(&bytes)
}

pub(super) fn parse_explicit_multiline_powershell(
    command: &str,
) -> Option<ParsedExplicitPowerShell> {
    let trimmed = command.trim();
    if !has_embedded_newline(trimmed) {
        return None;
    }
    let bin_match = match_ps_wrapper_bin(trimmed)?;
    let bin = bin_match.trim().trim_matches(['"', '\'']).to_owned();
    let mut rest = trimmed.get(bin_match.len()..)?;
    let mut flags: Vec<String> = Vec::new();
    loop {
        rest = rest.trim_start_matches([' ', '\t']);
        if rest.is_empty() || rest.starts_with(['\r', '\n']) {
            return None;
        }
        let tok = take_first_non_ws(rest)?;
        rest = rest.get(tok.len()..)?;
        if tok.eq_ignore_ascii_case("-command") || tok.eq_ignore_ascii_case("-c") {
            if !rest.starts_with([' ', '\t']) {
                return None;
            }
            break;
        }
        if is_benign_ps_flag(tok) {
            flags.push(tok.to_owned());
            continue;
        }
        if is_execution_policy_flag(tok) {
            rest = rest.trim_start_matches([' ', '\t']);
            if rest.is_empty() || rest.starts_with(['\r', '\n']) {
                return None;
            }
            let val = take_first_non_ws(rest)?;
            flags.push(tok.to_owned());
            flags.push(val.to_owned());
            rest = rest.get(val.len()..)?;
            continue;
        }
        return None;
    }
    let payload = rest.trim_start_matches([' ', '\t']);
    let chars: Vec<char> = payload.chars().collect();
    let &quote = chars.first().filter(|&&c| c == '"' || c == '\'')?;
    let mut idx = 1;
    let mut closed_at: Option<usize> = None;
    let mut script = String::new();
    if quote == '\'' {
        while let Some(&c) = chars.get(idx) {
            if c == '\'' {
                if chars.get(idx + 1) == Some(&'\'') {
                    script.push('\'');
                    idx += 2;
                    continue;
                }
                closed_at = Some(idx);
                break;
            }
            script.push(c);
            idx += 1;
        }
    } else {
        while let Some(&c) = chars.get(idx) {
            if c == '\\' {
                let mut bs = 0;
                while chars.get(idx + bs) == Some(&'\\') {
                    bs += 1;
                }
                if chars.get(idx + bs) == Some(&'"') {
                    for _ in 0..(bs / 2) {
                        script.push('\\');
                    }
                    if bs % 2 == 1 {
                        script.push('"');
                        idx += bs + 1;
                        continue;
                    }
                    if chars.get(idx + bs + 1) == Some(&'"') {
                        script.push('"');
                        idx += bs + 2;
                        continue;
                    }
                    closed_at = Some(idx + bs);
                    break;
                }
                for _ in 0..bs {
                    script.push('\\');
                }
                idx += bs;
                continue;
            }
            if c == '`' {
                let mut bt = 0;
                while chars.get(idx + bt) == Some(&'`') {
                    bt += 1;
                }
                if chars.get(idx + bt) == Some(&'"') && bt % 2 == 1 {
                    for _ in 0..bt {
                        script.push('`');
                    }
                    script.push('"');
                    idx += bt + 1;
                    continue;
                }
                for _ in 0..bt {
                    script.push('`');
                }
                idx += bt;
                continue;
            }
            if c == '"' {
                if chars.get(idx + 1) == Some(&'"') {
                    script.push('"');
                    idx += 2;
                    continue;
                }
                closed_at = Some(idx);
                break;
            }
            script.push(c);
            idx += 1;
        }
    }
    if closed_at != Some(chars.len().saturating_sub(1)) || script.trim().is_empty() {
        return None;
    }
    Some(ParsedExplicitPowerShell { bin, flags, script })
}

/// Checks whether a command contains an embedded newline inside a quoted string.
#[must_use]
pub fn has_newline_inside_quotes(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    let byte_offsets: Vec<usize> = command.char_indices().map(|(b, _)| b).collect();
    let mut quote: Option<char> = None;
    let mut at_line_start = true;
    let mut i = 0;
    while let Some(&ch) = chars.get(i) {
        if quote == Some('\'') {
            if matches!(ch, '\n' | '\r') {
                return true;
            }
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
            if matches!(ch, '\n' | '\r') {
                return true;
            }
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
            if ch == '"' {
                quote = None;
            }
            i += 1;
            continue;
        }
        if matches!(ch, '\n' | '\r') {
            at_line_start = true;
            i += 1;
            continue;
        }
        if at_line_start {
            if matches!(ch, ' ' | '\t') {
                i += 1;
                continue;
            }
            at_line_start = false;
            if let Some(&boff) = byte_offsets.get(i)
                && let Some(rest) = command.get(boff..)
                && is_cmd_comment_prefix(rest)
            {
                while let Some(&c) = chars.get(i) {
                    if matches!(c, '\n' | '\r') {
                        break;
                    }
                    i += 1;
                }
                continue;
            }
        }
        if ch == '"' {
            quote = Some('"');
        } else if ch == '\'' {
            let prev = if i > 0 {
                chars.get(i - 1).copied()
            } else {
                None
            };
            let prev_ok = prev.is_none_or(|p| p.is_whitespace() || p == '=');
            if prev_ok && has_single_quote_after(&chars, i + 1) {
                quote = Some('\'');
            }
        }
        i += 1;
    }
    false
}

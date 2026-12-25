//! Shell segment splitting and per-token expansion classification for CLI invocation parsing.

use crate::runtime::cli_runner::TokenExpansion;

pub(super) struct CliSegmentToken {
    pub(super) value: String,
    pub(super) starts_quoted: bool,
    pub(super) expansion: TokenExpansion,
    pub(super) literal_prefix_len: usize,
}

pub(super) fn split_unquoted_shell_segments(cmd: &str) -> Vec<String> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<char> = None;
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars.get(i).copied().unwrap_or('\0');
        if quote == Some('$') {
            if ch == '\\' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if ch == '\'' {
                quote = None;
            }
            i += 1;
            continue;
        }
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
        if ch == '$' && chars.get(i + 1).copied() == Some('\'') {
            quote = Some('$');
            i += 2;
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

/// Allowlist of braced parameter expansions inside `"..."` guaranteed to produce a single argv
/// word across POSIX `sh`, `bash`, and `zsh` (plain scalars, `${#VAR}`, and scalar default/trim/
/// substitution modifiers with no array subscripts, indirect refs, zsh flags, or multi-word `$`).
fn is_safe_double_quoted_braced_param(inner: &[char]) -> bool {
    if inner.is_empty() {
        return false;
    }
    let mut idx = 0usize;
    if inner.first() == Some(&'#') {
        idx += 1;
    }
    let Some(&first) = inner.get(idx) else {
        return false;
    };
    if first.is_ascii_alphabetic() || first == '_' {
        idx += 1;
        while inner
            .get(idx)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
        {
            idx += 1;
        }
    } else if first.is_ascii_digit() {
        idx += 1;
        while inner.get(idx).is_some_and(char::is_ascii_digit) {
            idx += 1;
        }
    } else {
        return false;
    }
    if idx == inner.len() {
        return true;
    }
    if inner.first() == Some(&'#') {
        return false;
    }
    let Some(&op) = inner.get(idx) else {
        return false;
    };
    if !matches!(op, ':' | '-' | '+' | '?' | '%' | '#' | '/' | '^' | ',') {
        return false;
    }
    let mut k = idx + 1;
    while let Some(&ch) = inner.get(k) {
        if matches!(ch, '`' | '{' | '[' | '"' | '\'') {
            return false;
        }
        if ch == '$' {
            match inner.get(k + 1).copied() {
                None | Some(' ' | '\t' | '/' | ':' | ';' | ',' | '.') => {}
                Some(nxt) if nxt.is_ascii_alphanumeric() || nxt == '_' => {}
                Some(_) => return false,
            }
        }
        k += 1;
    }
    true
}

fn classify_double_quoted_braced_param(chars: &[char], brace_idx: usize) -> TokenExpansion {
    let mut j = brace_idx + 1;
    let mut close_idx = None;
    while j < chars.len() {
        let ch = chars.get(j).copied().unwrap_or('\0');
        if ch == '\\' && j + 1 < chars.len() {
            j += 2;
            continue;
        }
        if ch == '"' {
            break;
        }
        if ch == '}' {
            close_idx = Some(j);
            break;
        }
        j += 1;
    }
    let Some(end) = close_idx else {
        return TokenExpansion::MultiWord;
    };
    let inner = chars.get(brace_idx + 1..end).unwrap_or(&[]);
    if is_safe_double_quoted_braced_param(inner) {
        TokenExpansion::SingleWord
    } else {
        TokenExpansion::MultiWord
    }
}

fn has_unquoted_brace_expansion(chars: &[char], open_idx: usize) -> bool {
    let len = chars.len();
    let mut j = open_idx + 1;
    let mut depth = 1usize;
    let mut has_sep = false;
    while j < len {
        let ch = chars.get(j).copied().unwrap_or('\0');
        if matches!(ch, ' ' | '\t' | '\r' | '\n') || redirect_width(&chars[j..]) != 0 {
            return false;
        }
        if ch == '\'' {
            j += 1;
            while j < len && chars.get(j).copied() != Some('\'') {
                j += 1;
            }
            if j < len {
                j += 1;
            }
            continue;
        }
        if ch == '"' {
            j += 1;
            while j < len && chars.get(j).copied() != Some('"') {
                if chars.get(j).copied() == Some('\\') && j + 1 < len {
                    j += 2;
                    continue;
                }
                j += 1;
            }
            if j < len {
                j += 1;
            }
            continue;
        }
        if ch == '\\' && j + 1 < len {
            j += 2;
            continue;
        }
        if ch == '{' {
            depth += 1;
        } else if ch == '}' {
            depth -= 1;
            if depth == 0 {
                return has_sep;
            }
        } else if ch == ',' {
            has_sep = true;
        } else if ch == '.' && chars.get(j + 1).copied() == Some('.') {
            has_sep = true;
            j += 2;
            continue;
        }
        j += 1;
    }
    false
}

/// Detect Windows `cmd.exe` `%VAR%`, `%VAR:~slice%`, and `%VAR:find=repl%` expansions
/// (including whitespace in replacements and `wcstol` slice syntax like `~+0` / `~0x0`) without
/// matching git format placeholders such as `--format=%s`, `--format=%H %s`, or `--format=%h:%s`.
fn has_cmd_percent_var(chars: &[char], pct_idx: usize) -> bool {
    let mut j = pct_idx + 1;
    let mut name_len = 0usize;
    let mut last_was_sep = false;
    while let Some(&ch) = chars.get(j) {
        if ch == '%' {
            return name_len > 0 && !last_was_sep;
        }
        if ch == ':' && name_len > 0 && !last_was_sep {
            let mod_start = j + 1;
            let mut k = mod_start;
            let mut has_eq = false;
            let is_slice = chars.get(k).copied() == Some('~');
            if is_slice {
                k += 1;
            }
            while let Some(&mc) = chars.get(k) {
                if mc == '%' {
                    return if is_slice {
                        k > mod_start + 1
                    } else {
                        has_eq && k > mod_start + 1
                    };
                }
                if matches!(mc, '\r' | '\n' | '"') {
                    return false;
                }
                if mc == '=' && k > mod_start {
                    has_eq = true;
                }
                k += 1;
            }
            return false;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' {
            last_was_sep = false;
        } else if name_len > 0 && matches!(ch, '-' | '.') {
            last_was_sep = true;
        } else {
            return false;
        }
        name_len += 1;
        j += 1;
    }
    false
}

struct ExpansionTracker {
    expansion: TokenExpansion,
    literal_prefix_len: usize,
}

impl ExpansionTracker {
    const fn new() -> Self {
        Self {
            expansion: TokenExpansion::None,
            literal_prefix_len: usize::MAX,
        }
    }

    fn record(&mut self, kind: TokenExpansion, pos: usize) {
        self.expansion.merge(kind);
        if pos < self.literal_prefix_len {
            self.literal_prefix_len = pos;
        }
    }
}

fn scan_double_quoted_segment(
    chars: &[char],
    i: &mut usize,
    value: &mut String,
    tracker: &mut ExpansionTracker,
) {
    let len = chars.len();
    *i += 1;
    while *i < len && chars.get(*i).copied() != Some('"') {
        let ch = chars.get(*i).copied().unwrap_or('\0');
        if ch == '\\'
            && let Some(&nxt) = chars.get(*i + 1)
        {
            if nxt == '"' || nxt == '\\' {
                value.push(nxt);
                *i += 2;
                continue;
            }
            if nxt == '$' || nxt == '`' {
                value.push(ch);
                value.push(nxt);
                *i += 2;
                continue;
            }
        }
        if ch == '`' || (ch == '%' && has_cmd_percent_var(chars, *i)) {
            tracker.record(TokenExpansion::MultiWord, value.len());
        } else if ch == '$' {
            match chars.get(*i + 1).copied() {
                None
                | Some('"' | ' ' | '\t' | '\r' | '\n' | '/' | ':' | ';' | ',' | '.' | '\\') => {}
                Some('{') => {
                    let kind = classify_double_quoted_braced_param(chars, *i + 1);
                    tracker.record(kind, value.len());
                }
                Some(nxt)
                    if nxt.is_ascii_alphanumeric()
                        || matches!(nxt, '_' | '?' | '$' | '!' | '-' | '#') =>
                {
                    tracker.record(TokenExpansion::SingleWord, value.len());
                }
                Some(_) => {
                    tracker.record(TokenExpansion::MultiWord, value.len());
                }
            }
        }
        value.push(ch);
        *i += 1;
    }
    if *i < len && chars.get(*i).copied() == Some('"') {
        *i += 1;
    }
}

fn scan_ansi_c_quoted_segment(
    chars: &[char],
    i: &mut usize,
    value: &mut String,
    tracker: &mut ExpansionTracker,
) {
    let len = chars.len();
    tracker.record(TokenExpansion::SingleWord, value.len());
    value.push('$');
    *i += 2;
    let mut closed = false;
    while *i < len {
        let ch = chars.get(*i).copied().unwrap_or('\0');
        if ch == '\\'
            && let Some(&nxt) = chars.get(*i + 1)
        {
            if nxt == '\'' {
                tracker.record(TokenExpansion::MultiWord, value.len());
            }
            value.push(ch);
            value.push(nxt);
            *i += 2;
            continue;
        }
        if ch == '\'' {
            closed = true;
            *i += 1;
            break;
        }
        value.push(ch);
        *i += 1;
    }
    if !closed {
        tracker.record(TokenExpansion::MultiWord, value.len());
    }
}

pub(super) fn tokenize_cli_segment(seg: &str) -> Vec<CliSegmentToken> {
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
        let mut tracker = ExpansionTracker::new();
        let mut first_unquoted_escape_pos: Option<usize> = None;
        let mut has_unquoted_glob = false;
        let mut has_unsafe_glob_syntax = false;
        let mut has_guaranteed_literal_dot = false;
        let mut starts_with_literal_non_flag = false;

        while i < len {
            let ch = chars.get(i).copied().unwrap_or('\0');
            if redirect_width(&chars[i..]) != 0 || matches!(ch, ' ' | '\t' | '\r' | '\n') {
                break;
            }
            if ch == '\'' {
                let before_len = value.len();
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
                let added = value.get(before_len..).unwrap_or("");
                if before_len == 0
                    && tracker.expansion == TokenExpansion::None
                    && !has_unquoted_glob
                    && first_unquoted_escape_pos.is_none()
                    && !added.is_empty()
                    && !added.starts_with('-')
                {
                    starts_with_literal_non_flag = true;
                }
                if !has_unsafe_glob_syntax && added.contains('.') {
                    has_guaranteed_literal_dot = true;
                }
                continue;
            }
            if ch == '"' {
                let before_len = value.len();
                scan_double_quoted_segment(&chars, &mut i, &mut value, &mut tracker);
                let lit_end = tracker.literal_prefix_len.min(value.len());
                let added_literal = if lit_end > before_len {
                    value.get(before_len..lit_end).unwrap_or("")
                } else {
                    ""
                };
                if before_len == 0
                    && !has_unquoted_glob
                    && first_unquoted_escape_pos.is_none()
                    && !added_literal.is_empty()
                    && !added_literal.starts_with('-')
                {
                    starts_with_literal_non_flag = true;
                }
                if !has_unsafe_glob_syntax && added_literal.contains('.') {
                    has_guaranteed_literal_dot = true;
                }
                continue;
            }
            if ch == '\\' {
                if let Some(&nxt) = chars.get(i + 1) {
                    if matches!(nxt, ' ' | '\t' | '"' | '\'' | '>' | '<' | '&') {
                        // Windows cmd.exe treats `\` literally, so escaping whitespace, quotes,
                        // or operators with `\` diverges from POSIX argv/redirection boundaries.
                        tracker.record(TokenExpansion::MultiWord, value.len());
                        value.push(nxt);
                        i += 2;
                        continue;
                    }
                    if nxt == '\\' {
                        value.push(nxt);
                        i += 2;
                        continue;
                    }
                    first_unquoted_escape_pos.get_or_insert(value.len());
                    value.push(ch);
                    value.push(nxt);
                    i += 2;
                    continue;
                }
                first_unquoted_escape_pos.get_or_insert(value.len());
                value.push(ch);
                i += 1;
                continue;
            }
            if ch == '$' {
                match chars.get(i + 1).copied() {
                    Some('\'') => {
                        scan_ansi_c_quoted_segment(&chars, &mut i, &mut value, &mut tracker);
                        continue;
                    }
                    Some('"') => {
                        tracker.record(TokenExpansion::SingleWord, value.len());
                    }
                    None | Some(' ' | '\t' | '\r' | '\n') => {}
                    Some(_) => {
                        tracker.record(TokenExpansion::MultiWord, value.len());
                    }
                }
            } else if ch == '^' {
                first_unquoted_escape_pos.get_or_insert(value.len());
            } else if (ch == '{' && has_unquoted_brace_expansion(&chars, i))
                || (ch == '%' && has_cmd_percent_var(&chars, i))
            {
                tracker.record(TokenExpansion::MultiWord, value.len());
            } else if matches!(ch, '*' | '?') {
                has_unquoted_glob = true;
            } else if matches!(ch, '[' | '#' | '~') {
                // Fail closed on unquoted glob brackets (`[...]`) and zsh extended-glob
                // modifiers (`#`, `~`) rather than trying to mirror shell-specific fallbacks.
                has_unquoted_glob = true;
                has_unsafe_glob_syntax = true;
            } else {
                if !has_unsafe_glob_syntax && ch == '.' {
                    has_guaranteed_literal_dot = true;
                }
                if value.is_empty()
                    && tracker.expansion == TokenExpansion::None
                    && !has_unquoted_glob
                    && first_unquoted_escape_pos.is_none()
                    && ch != '-'
                {
                    starts_with_literal_non_flag = true;
                }
            }
            value.push(ch);
            i += 1;
        }
        if let Some(pos) = first_unquoted_escape_pos
            && value.trim_start_matches(['\\', '^']).starts_with('-')
        {
            tracker.record(TokenExpansion::SingleWord, pos);
        }
        if has_unquoted_glob
            && (has_unsafe_glob_syntax
                || (!has_guaranteed_literal_dot && !starts_with_literal_non_flag))
        {
            tracker.record(TokenExpansion::MultiWord, 0);
        }
        let literal_prefix_len = tracker.literal_prefix_len.min(value.len());

        if redirect_target {
            redirect_target = false;
        } else if !(matches!(chars.get(i), Some('<' | '>'))
            && chars[start..i].iter().all(char::is_ascii_digit))
        {
            tokens.push(CliSegmentToken {
                value,
                starts_quoted,
                expansion: tracker.expansion,
                literal_prefix_len,
            });
        }
    }
    if redirect_target { Vec::new() } else { tokens }
}

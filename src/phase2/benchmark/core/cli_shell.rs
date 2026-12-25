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

fn is_shell_param_start(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '@' | '*' | '?' | '$' | '!' | '-' | '#')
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
    let splits_words = matches!(inner.first(), Some('@' | '*' | '!' | '(' | '=' | '^' | '~'))
        || inner.contains(&'`')
        || inner
            .windows(3)
            .any(|w| w == ['[', '@', ']'] || w == ['[', '*', ']'])
        || inner
            .windows(2)
            .any(|w| matches!(w, ['$', '@' | '*' | '{' | '(']));
    if splits_words {
        TokenExpansion::MultiWord
    } else {
        TokenExpansion::SingleWord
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

/// Detect Windows `cmd.exe` `%VAR%`, `%VAR:~slice%`, and `%VAR:find=repl%` expansions without
/// matching git format placeholders such as `--format=%s`, `--format=%H %s`, or `--format=%h:%s`.
fn has_cmd_percent_var(chars: &[char], pct_idx: usize) -> bool {
    let mut j = pct_idx + 1;
    let mut name_len = 0usize;
    while let Some(&ch) = chars.get(j) {
        if ch == '%' {
            return name_len > 0;
        }
        if ch == ':' && name_len > 0 {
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
                if matches!(mc, ' ' | '\t' | '\r' | '\n' | '"') {
                    return false;
                }
                if is_slice && !mc.is_ascii_digit() && !matches!(mc, '-' | ',') {
                    return false;
                }
                if mc == '=' && k > mod_start {
                    has_eq = true;
                }
                k += 1;
            }
            return false;
        }
        if !ch.is_ascii_alphanumeric() && ch != '_' {
            return false;
        }
        name_len += 1;
        j += 1;
    }
    false
}

/// Scan a POSIX glob bracket expression `[...]` within one shell word, returning the index of
/// its closing `]` (respecting leading `!`/`^`, leading `]`, quotes, escapes, and nested
/// `[:class:]` / `[.coll.]` / `[=equiv=]`).
fn scan_glob_bracket(chars: &[char], open_idx: usize) -> Option<usize> {
    let len = chars.len();
    let mut j = open_idx + 1;
    if matches!(chars.get(j).copied(), Some('!' | '^')) {
        j += 1;
    }
    if chars.get(j).copied() == Some(']') {
        j += 1;
    }
    while j < len {
        let ch = chars.get(j).copied().unwrap_or('\0');
        if matches!(ch, ' ' | '\t' | '\r' | '\n') || redirect_width(&chars[j..]) != 0 {
            return None;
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
        if ch == '['
            && let Some(kind @ (':' | '.' | '=')) = chars.get(j + 1).copied()
        {
            j += 2;
            while j + 1 < len
                && !(chars.get(j).copied() == Some(kind) && chars.get(j + 1).copied() == Some(']'))
            {
                j += 1;
            }
            if j + 1 < len {
                j += 2;
                continue;
            }
            return None;
        }
        if ch == ']' {
            return Some(j);
        }
        j += 1;
    }
    None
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
                Some('@' | '*' | '(') => {
                    tracker.record(TokenExpansion::MultiWord, value.len());
                }
                Some('{') => {
                    let kind = classify_double_quoted_braced_param(chars, *i + 1);
                    tracker.record(kind, value.len());
                }
                Some(nxt) if is_shell_param_start(nxt) => {
                    tracker.record(TokenExpansion::SingleWord, value.len());
                }
                _ => {}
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
        let mut glob_bracket_end: Option<usize> = None;
        let mut has_literal_dot_or_required_slash = false;
        let mut starts_with_literal_non_flag = false;
        let mut consecutive_unquoted_stars = 0usize;

        while i < len {
            if glob_bracket_end.is_some_and(|end| i > end) {
                glob_bracket_end = None;
            }
            let in_glob_bracket = glob_bracket_end.is_some();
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
                if !in_glob_bracket {
                    let added = value.get(before_len..).unwrap_or("");
                    if before_len == 0
                        && tracker.expansion == TokenExpansion::None
                        && !added.is_empty()
                        && !added.starts_with('-')
                    {
                        starts_with_literal_non_flag = true;
                    }
                    if added.contains('.')
                        || (consecutive_unquoted_stars < 2 && added.contains('/'))
                    {
                        has_literal_dot_or_required_slash = true;
                    }
                }
                consecutive_unquoted_stars = 0;
                continue;
            }
            if ch == '"' {
                let before_len = value.len();
                scan_double_quoted_segment(&chars, &mut i, &mut value, &mut tracker);
                if !in_glob_bracket {
                    let lit_end = tracker.literal_prefix_len.min(value.len());
                    let added_literal = if lit_end > before_len {
                        value.get(before_len..lit_end).unwrap_or("")
                    } else {
                        ""
                    };
                    if before_len == 0
                        && !added_literal.is_empty()
                        && !added_literal.starts_with('-')
                    {
                        starts_with_literal_non_flag = true;
                    }
                    if added_literal.contains('.')
                        || (consecutive_unquoted_stars < 2 && added_literal.contains('/'))
                    {
                        has_literal_dot_or_required_slash = true;
                    }
                }
                consecutive_unquoted_stars = 0;
                continue;
            }
            if ch == '\\' {
                consecutive_unquoted_stars = 0;
                if let Some(&nxt) = chars.get(i + 1) {
                    if matches!(nxt, ' ' | '\t') {
                        // Windows cmd.exe does not escape whitespace with `\`, so `dir\ --help`
                        // splits into separate argv words there.
                        tracker.record(TokenExpansion::MultiWord, value.len());
                        value.push(nxt);
                        i += 2;
                        continue;
                    }
                    if matches!(nxt, '"' | '\'' | '\\' | '>' | '<' | '&') {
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
                consecutive_unquoted_stars = 0;
                match chars.get(i + 1).copied() {
                    Some('\'') => {
                        scan_ansi_c_quoted_segment(&chars, &mut i, &mut value, &mut tracker);
                        continue;
                    }
                    Some('"') => {
                        tracker.record(TokenExpansion::SingleWord, value.len());
                    }
                    Some(nxt) if matches!(nxt, '{' | '(') || is_shell_param_start(nxt) => {
                        tracker.record(TokenExpansion::MultiWord, value.len());
                    }
                    _ => {}
                }
            } else if ch == '^' {
                consecutive_unquoted_stars = 0;
                first_unquoted_escape_pos.get_or_insert(value.len());
            } else if (ch == '{' && has_unquoted_brace_expansion(&chars, i))
                || (ch == '%' && has_cmd_percent_var(&chars, i))
            {
                consecutive_unquoted_stars = 0;
                tracker.record(TokenExpansion::MultiWord, value.len());
            } else if matches!(ch, '*' | '?') {
                has_unquoted_glob = true;
                if ch == '*' && !in_glob_bracket {
                    consecutive_unquoted_stars += 1;
                } else {
                    consecutive_unquoted_stars = 0;
                }
            } else if ch == '[' {
                consecutive_unquoted_stars = 0;
                if !in_glob_bracket && let Some(end) = scan_glob_bracket(&chars, i) {
                    has_unquoted_glob = true;
                    glob_bracket_end = Some(end);
                }
            } else {
                if !in_glob_bracket {
                    if ch == '.' || (ch == '/' && consecutive_unquoted_stars < 2) {
                        has_literal_dot_or_required_slash = true;
                    }
                    if value.is_empty() && tracker.expansion == TokenExpansion::None && ch != '-' {
                        starts_with_literal_non_flag = true;
                    }
                }
                consecutive_unquoted_stars = 0;
            }
            value.push(ch);
            i += 1;
        }
        if let Some(pos) = first_unquoted_escape_pos
            && value.trim_start_matches(['\\', '^']).starts_with('-')
        {
            tracker.record(TokenExpansion::SingleWord, pos);
        }
        if has_unquoted_glob && !has_literal_dot_or_required_slash && !starts_with_literal_non_flag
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

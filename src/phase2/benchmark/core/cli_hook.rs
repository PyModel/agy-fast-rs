//! Strict printable-ASCII cross-shell literal tokenizer for `routing-hook` CLI attribution.
//!
//! Guarantees that word, quote, delimiter, and `&&` boundaries cannot bypass CLI execution
//! across POSIX `sh`, `bash`, `zsh`, PowerShell (`Standard`/`Windows`/`Legacy`), and Windows
//! `cmd.exe`/`.cmd` shims.

use super::cli_parse::CliSegmentToken;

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

struct HookTokenBuilder {
    value: String,
    starts_quoted: bool,
    has_unquoted_glob: bool,
    has_unquoted_backslash: bool,
    has_literal_dot: bool,
    starts_with_safe_glob_anchor: bool,
    has_outside_dquote_comma: bool,
    outside_dquote_eq_count: usize,
    after_delim: bool,
    split_piece_starts_with_dash: bool,
}

impl HookTokenBuilder {
    fn new(starts_quoted: bool) -> Self {
        Self {
            value: String::new(),
            starts_quoted,
            has_unquoted_glob: false,
            has_unquoted_backslash: false,
            has_literal_dot: false,
            starts_with_safe_glob_anchor: false,
            has_outside_dquote_comma: false,
            outside_dquote_eq_count: 0,
            after_delim: false,
            split_piece_starts_with_dash: false,
        }
    }

    fn note_quoted_slice(&mut self, before_len: usize) {
        let added = self.value.get(before_len..).unwrap_or("");
        if before_len == 0
            && !self.has_unquoted_glob
            && added
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '/')
        {
            self.starts_with_safe_glob_anchor = true;
        }
        if added.contains('.') {
            self.has_literal_dot = true;
        }
    }

    fn scan_double_quoted(&mut self, chars: &[char], i: &mut usize) -> Option<()> {
        // Allow quotes only at token start (`"val"`) or immediately after `[A-Za-z0-9_-]+=`
        // (`--flag="val"`); mid-word quotes such as `."--help"` split into two tokens in
        // PowerShell (`[".", "--help"]`).
        if !hook_quote_starts_cleanly(&self.value) {
            return None;
        }
        let len = chars.len();
        *i += 1;
        let start_len = self.value.len();
        let mut closed = false;
        while *i < len {
            let ch = chars.get(*i).copied().unwrap_or('\0');
            if ch == '"' {
                closed = true;
                *i += 1;
                break;
            }
            // PowerShell Legacy and Windows-default `.cmd` passing strips `"` from space-free args
            // (`NeedQuotes` only re-quotes whitespace), so forbid `cmd.exe` operators/grouping
            // inside `"..."` and allow `^` only immediately before `[A-Za-z0-9_]`.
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
            self.value.push(ch);
            *i += 1;
        }
        // Reject unclosed quotes, empty `""` (dropped under PowerShell Legacy / `.cmd` unquoting),
        // and any trailing text attached to the closing `"` (PowerShell splits `"foo"--help` into
        // two arguments and treats `""` as an escaped quote).
        if !closed || self.value.len() == start_len || !hook_quote_ends_cleanly(chars, *i) {
            return None;
        }
        let added = self.value.get(start_len..).unwrap_or("");
        if self.after_delim && added.starts_with('-') {
            self.split_piece_starts_with_dash = true;
        }
        self.after_delim = false;
        // Space-free `"..."` tokens lose their outer `"` in PowerShell `Legacy`/`Windows` -> `.cmd`
        // dispatch, so any `,` or `=` inside them can split arguments in a `.cmd` shim just like
        // unquoted delimiters.
        if !added.bytes().any(|b| matches!(b, b' ' | b'\t')) {
            let mut inner_after_delim = false;
            for ch in added.chars() {
                if ch == ',' {
                    self.has_outside_dquote_comma = true;
                    inner_after_delim = true;
                } else if ch == '=' {
                    self.outside_dquote_eq_count += 1;
                    inner_after_delim = true;
                } else {
                    if inner_after_delim && ch == '-' {
                        self.split_piece_starts_with_dash = true;
                    }
                    inner_after_delim = false;
                }
            }
        }
        self.note_quoted_slice(start_len);
        Some(())
    }

    fn scan_single_quoted(&mut self, chars: &[char], i: &mut usize) -> Option<()> {
        if !hook_quote_starts_cleanly(&self.value) {
            return None;
        }
        let len = chars.len();
        *i += 1;
        let start_len = self.value.len();
        // Reject single-quoted strings starting with `"` (e.g. `'"--help"'`, `'""--help'`,
        // `'"--text"'`): PowerShell Legacy argument passing strips outer `'...'` and passes inner
        // `"` to Windows CommandLineToArgvW, which strips `"` and exposes `--help` / `--text`.
        if chars.get(*i).copied() == Some('"') {
            return None;
        }
        let mut closed = false;
        let mut dquote_count = 0usize;
        let mut prev_was_dquote = false;
        let mut piece_start_seen_non_quote = !self.after_delim;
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
                        self.has_outside_dquote_comma = true;
                    } else {
                        self.outside_dquote_eq_count += 1;
                    }
                    self.after_delim = true;
                    piece_start_seen_non_quote = false;
                } else if !piece_start_seen_non_quote {
                    if ch == '-' {
                        self.split_piece_starts_with_dash = true;
                    }
                    piece_start_seen_non_quote = true;
                    self.after_delim = false;
                }
            }
            self.value.push(ch);
            *i += 1;
        }
        // Reject unclosed quotes, empty `''` (dropped under PowerShell Legacy), unbalanced `"`
        // (which would stay open across `&&` in cmd.exe), and any trailing text attached to the
        // closing `'` (PowerShell splits `'foo'--help` and treats `''` as an escaped quote).
        if !closed
            || self.value.len() == start_len
            || !dquote_count.is_multiple_of(2)
            || !hook_quote_ends_cleanly(chars, *i)
        {
            return None;
        }
        self.note_quoted_slice(start_len);
        Some(())
    }

    fn push_unquoted_backslash(&mut self, chars: &[char], i: &mut usize) -> Option<()> {
        // Allow unquoted `\` only as an interior Windows path separator (e.g. `src\lib.rs`
        // or `--path=src\lib.rs`), never in a flag name or before quotes/operators/globs.
        if self.value.is_empty() || (self.value.starts_with('-') && !self.value.contains('=')) {
            return None;
        }
        let prev_ok = self
            .value
            .chars()
            .last()
            .is_some_and(|p| p.is_ascii_alphanumeric() || matches!(p, '_' | '.'));
        let next_ok = chars
            .get(*i + 1)
            .copied()
            .is_some_and(|n| n.is_ascii_alphanumeric() || matches!(n, '_' | '.'));
        if !prev_ok || !next_ok {
            return None;
        }
        self.after_delim = false;
        self.has_unquoted_backslash = true;
        self.value.push('\\');
        *i += 1;
        Some(())
    }

    fn push_unquoted_char(&mut self, ch: char) -> Option<()> {
        if matches!(ch, '*' | '?') {
            self.has_unquoted_glob = true;
            self.after_delim = false;
            self.value.push(ch);
            return Some(());
        }
        if !(ch.is_ascii_alphanumeric()
            || matches!(ch, '_' | '-' | '.' | '/' | ':' | '=' | ',' | '+' | '@'))
        {
            return None;
        }
        if self.value.is_empty() && !self.starts_quoted && matches!(ch, '@' | ':') {
            return None;
        }
        if ch == ',' {
            self.has_outside_dquote_comma = true;
            self.after_delim = true;
        } else if ch == '=' {
            self.outside_dquote_eq_count += 1;
            self.after_delim = true;
        } else {
            if self.after_delim && ch == '-' {
                self.split_piece_starts_with_dash = true;
            }
            self.after_delim = false;
        }
        if ch == '.' {
            self.has_literal_dot = true;
        }
        if self.value.is_empty()
            && !self.has_unquoted_glob
            && (ch.is_ascii_alphanumeric() || ch == '/')
        {
            self.starts_with_safe_glob_anchor = true;
        }
        self.value.push(ch);
        Some(())
    }

    fn finish(self) -> Option<CliSegmentToken> {
        if self.has_unquoted_glob && !self.has_literal_dot && !self.starts_with_safe_glob_anchor {
            return None;
        }
        Some(CliSegmentToken {
            value: self.value,
            starts_quoted: self.starts_quoted,
            has_unquoted_glob: self.has_unquoted_glob,
            has_unquoted_backslash: self.has_unquoted_backslash,
            has_outside_dquote_comma: self.has_outside_dquote_comma,
            outside_dquote_eq_count: self.outside_dquote_eq_count,
            split_piece_starts_with_dash: self.split_piece_starts_with_dash,
        })
    }
}

/// Strictly tokenize a printable-ASCII command line into `&&`-separated literal segments whose
/// word, quote, and operator boundaries cannot bypass execution across POSIX `sh`, `bash`, `zsh`,
/// PowerShell (`Standard`/`Windows`/`Legacy`), and Windows `cmd.exe`/`.cmd` shims. Returns `None`
/// on non-ASCII characters, control characters (except `\t`), backticks, `!`, two-or-more `%`,
/// expansions, redirections, `cmd.exe` operators inside quotes, empty quotes, mid-word quotes
/// (except `[A-Za-z0-9_-]+="val"`/`'val'`), or ambiguous cross-shell syntax, and tracks `,`/`=`
/// splits in unquoted, single-quoted, and space-free double-quoted tokens so Hook attribution
/// fails closed.
pub(super) fn tokenize_guaranteed_hook_segments(cmd: &str) -> Option<Vec<Vec<CliSegmentToken>>> {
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

        let mut token = HookTokenBuilder::new(matches!(chars.get(i).copied(), Some('\'' | '"')));
        while i < len {
            let ch = chars.get(i).copied().unwrap_or('\0');
            if matches!(ch, ' ' | '\t' | '&') {
                break;
            }
            match ch {
                '"' => token.scan_double_quoted(&chars, &mut i)?,
                '\'' => token.scan_single_quoted(&chars, &mut i)?,
                '\\' => token.push_unquoted_backslash(&chars, &mut i)?,
                _ => {
                    token.push_unquoted_char(ch)?;
                    i += 1;
                }
            }
        }
        current.push(token.finish()?);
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
pub(super) fn is_safe_hook_cd_segment(tokens: &[CliSegmentToken]) -> bool {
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

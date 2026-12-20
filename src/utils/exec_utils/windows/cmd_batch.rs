use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::utils::exec_utils::spawn::get_env_path_key_and_value;

use super::ps_parse::{
    has_ascii_ext, has_embedded_newline, is_cmd_comment_prefix, is_drive_prefix,
    matches_cmd_env_var, win_basename,
};
use super::{
    CMD_BATCH_ENV_VAR_RE, CMD_BUILTINS, CMD_ELSE_DO_RE, CMD_FOR_IN_RE, CMD_IF_RE, CMD_LABEL_RE,
    DEFAULT_WINDOWS_PATHEXT, DIRECT_INLINE_PYTHON_BIN_RE, WINDOWS_BATCH_SHIMS,
    WindowsCommandResolutionOptions,
};

fn get_windows_pathext_list(env: &HashMap<String, String>) -> Vec<String> {
    let raw = env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATHEXT"))
        .map_or("", |(_, v)| v.as_str());
    let list: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.starts_with('.') {
                s.to_owned()
            } else {
                format!(".{s}")
            }
        })
        .collect();
    if list.is_empty() {
        DEFAULT_WINDOWS_PATHEXT
            .iter()
            .map(|&s| s.to_owned())
            .collect()
    } else {
        list
    }
}

fn find_file_with_pathext(base: &Path, pathext: &[String], has_known_ext: bool) -> Option<String> {
    if has_known_ext && base.is_file() {
        return Some(base.to_string_lossy().into_owned());
    }
    let base_str = base.to_string_lossy();
    for ext in pathext {
        let cand = PathBuf::from(format!("{base_str}{ext}"));
        if cand.is_file() {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    if !has_known_ext && base.is_file() {
        return Some(base_str.into_owned());
    }
    None
}

pub(super) fn resolve_windows_command_path_sync(
    raw_command: &str,
    options: Option<&WindowsCommandResolutionOptions>,
) -> Option<String> {
    let is_windows = options.and_then(|o| o.is_windows).unwrap_or(cfg!(windows));
    if !is_windows {
        return None;
    }
    let cmd = raw_command.replace('"', "");
    let cmd = cmd.trim();
    if cmd.is_empty()
        || cmd == "."
        || cmd == ".."
        || cmd
            .bytes()
            .any(|b| matches!(b, b'%' | b'*' | b'?' | b'<' | b'>' | b'|'))
    {
        return None;
    }
    let owned_env;
    let env = if let Some(e) = options.and_then(|o| o.env.as_ref()) {
        e
    } else {
        owned_env = std::env::vars().collect();
        &owned_env
    };
    let cwd = options
        .and_then(|o| o.cwd.clone())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let pathext = get_windows_pathext_list(env);
    let cmd_lower = cmd.to_ascii_lowercase();
    let has_known_ext = has_ascii_ext(cmd, &[".exe", ".com", ".cmd", ".bat"])
        || pathext
            .iter()
            .any(|ext| cmd_lower.ends_with(&ext.to_ascii_lowercase()));

    let has_sep = cmd.contains('\\') || cmd.contains('/') || is_drive_prefix(cmd);
    if has_sep {
        if !cfg!(windows) && (is_drive_prefix(cmd) || cmd.starts_with("\\\\")) {
            return None;
        }
        let resolved_base = if cfg!(windows) {
            cwd.join(cmd)
        } else {
            cwd.join(cmd.replace('\\', "/"))
        };
        return find_file_with_pathext(&resolved_base, &pathext, has_known_ext);
    }
    if CMD_BUILTINS.contains(cmd_lower.as_str()) {
        return None;
    }
    let mut search_dirs: Vec<PathBuf> = vec![cwd];
    let (_, path_val) = get_env_path_key_and_value(env, true);
    for raw_dir in path_val.split(';') {
        let dir = raw_dir.trim().trim_matches('"').trim();
        if !dir.is_empty() {
            if !cfg!(windows)
                && (is_drive_prefix(dir) || dir.starts_with("\\\\") || dir.contains('\\'))
            {
                continue;
            }
            search_dirs.push(PathBuf::from(dir));
        }
    }
    for dir in search_dirs {
        if let Some(found) = find_file_with_pathext(&dir.join(cmd), &pathext, has_known_ext) {
            return Some(found);
        }
    }
    None
}

/// Determines whether a command token resolves to a `.cmd`/`.bat` shim on Windows.
pub fn is_windows_batch_shim_command(
    raw_command: &str,
    options: Option<&WindowsCommandResolutionOptions>,
) -> bool {
    let cleaned = raw_command.replace('"', "");
    let unquoted = cleaned.trim();
    if unquoted.is_empty() || unquoted.contains(['*', '?']) {
        return false;
    }
    if has_ascii_ext(unquoted, &[".cmd", ".bat"]) {
        return true;
    }
    if has_ascii_ext(unquoted, &[".exe", ".com"]) {
        return false;
    }
    let has_sep = unquoted.contains('\\') || unquoted.contains('/') || is_drive_prefix(unquoted);
    let base = win_basename(unquoted).to_ascii_lowercase();
    if !has_sep && CMD_BUILTINS.contains(base.as_str()) {
        return false;
    }
    if let Some(resolved) = resolve_windows_command_path_sync(unquoted, options) {
        return has_ascii_ext(&resolved, &[".cmd", ".bat"]);
    }
    WINDOWS_BATCH_SHIMS.contains(base.as_str())
}

struct TokenizedDirect {
    bin: String,
    args: Vec<String>,
    arg_had_sq: Vec<bool>,
}

fn tokenize_direct_windows_command(
    command: &str,
    options: Option<&WindowsCommandResolutionOptions>,
    reject_unquoted_caret: bool,
    reject_dq_env_var: bool,
) -> Option<TokenizedDirect> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut had_sq_list: Vec<bool> = Vec::new();
    let mut i = 0;

    while i < chars.len() {
        while matches!(chars.get(i), Some(' ' | '\t')) {
            i += 1;
        }
        let Some(&first) = chars.get(i) else {
            break;
        };
        if matches!(first, '\r' | '\n') {
            return None;
        }
        let mut tok = String::new();
        let mut quote: Option<char> = None;
        let mut had_sq = false;
        let mut double_span = String::new();
        while let Some(&ch) = chars.get(i) {
            if quote.is_none() {
                if matches!(ch, ' ' | '\t') {
                    break;
                }
                if matches!(
                    ch,
                    '\r' | '\n' | '|' | '&' | ';' | '>' | '<' | '(' | ')' | '`' | '$' | '%'
                ) {
                    return None;
                }
                if reject_unquoted_caret && ch == '^' {
                    return None;
                }
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                    if ch == '\'' {
                        had_sq = true;
                    } else {
                        double_span.clear();
                    }
                    i += 1;
                    continue;
                }
                tok.push(ch);
                i += 1;
                continue;
            }
            if quote == Some('\'') {
                if ch == '\'' {
                    quote = None;
                } else {
                    tok.push(ch);
                }
                i += 1;
                continue;
            }
            if ch == '\\' {
                let mut bs = 0;
                while chars.get(i + bs) == Some(&'\\') {
                    bs += 1;
                }
                if chars.get(i + bs) == Some(&'"') {
                    for _ in 0..(bs / 2) {
                        tok.push('\\');
                        double_span.push('\\');
                    }
                    if bs % 2 == 1 {
                        tok.push('"');
                        double_span.push('"');
                    } else {
                        if reject_dq_env_var && matches_cmd_env_var(&double_span) {
                            return None;
                        }
                        quote = None;
                    }
                    i += bs + 1;
                    continue;
                }
                for _ in 0..bs {
                    tok.push('\\');
                    double_span.push('\\');
                }
                i += bs;
                continue;
            }
            if ch == '"' {
                if reject_dq_env_var && matches_cmd_env_var(&double_span) {
                    return None;
                }
                quote = None;
                i += 1;
                continue;
            }
            tok.push(ch);
            double_span.push(ch);
            i += 1;
        }
        if quote.is_some() {
            return None;
        }
        tokens.push(tok);
        had_sq_list.push(had_sq);
    }

    let (bin, args) = tokens.split_first()?;
    if bin.is_empty() || has_ascii_ext(bin, &[".cmd", ".bat"]) {
        return None;
    }
    let lower_base = win_basename(bin).to_ascii_lowercase();
    let base = lower_base.strip_suffix(".exe").unwrap_or(&lower_base);
    if CMD_BUILTINS.contains(base) || is_windows_batch_shim_command(bin, options) {
        return None;
    }
    Some(TokenizedDirect {
        bin: bin.clone(),
        args: args.to_vec(),
        arg_had_sq: had_sq_list.get(1..).unwrap_or(&[]).to_vec(),
    })
}

pub(super) fn parse_direct_multiline_command(
    command: &str,
    options: Option<&WindowsCommandResolutionOptions>,
) -> Option<(String, Vec<String>)> {
    let parsed = tokenize_direct_windows_command(command, options, false, false)?;
    Some((parsed.bin, parsed.args))
}

pub(super) fn parse_direct_windows_inline_script_command(
    command: &str,
    options: Option<&WindowsCommandResolutionOptions>,
) -> Option<(String, Vec<String>)> {
    let trimmed = command.trim();
    if trimmed.is_empty() || has_embedded_newline(trimmed) || !trimmed.contains('\'') {
        return None;
    }
    let parsed = tokenize_direct_windows_command(trimmed, options, true, true)?;
    let lower_base = win_basename(&parsed.bin).to_ascii_lowercase();
    let base = lower_base.strip_suffix(".exe").unwrap_or(&lower_base);
    if DIRECT_INLINE_PYTHON_BIN_RE
        .as_ref()
        .is_some_and(|r| r.is_match(base))
    {
        for (i, arg) in parsed.args.iter().enumerate() {
            if arg == "--" {
                break;
            }
            if arg == "-c" {
                return if parsed.arg_had_sq.get(i + 1) == Some(&true) {
                    Some((parsed.bin, parsed.args))
                } else {
                    None
                };
            }
            if arg.starts_with("-c") && arg.len() > 2 {
                return if parsed.arg_had_sq.get(i) == Some(&true) {
                    Some((parsed.bin, parsed.args))
                } else {
                    None
                };
            }
        }
        return None;
    }
    if base == "node" {
        for (i, arg) in parsed.args.iter().enumerate() {
            if arg == "--" {
                break;
            }
            if matches!(arg.as_str(), "-e" | "--eval" | "-p" | "--print") {
                return if parsed.arg_had_sq.get(i + 1) == Some(&true) {
                    Some((parsed.bin, parsed.args))
                } else {
                    None
                };
            }
            if arg.starts_with("--eval=") || arg.starts_with("--print=") {
                return if parsed.arg_had_sq.get(i) == Some(&true) {
                    Some((parsed.bin, parsed.args))
                } else {
                    None
                };
            }
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallMode {
    None,
    Auto,
    Explicit,
}

fn escape_batch_stray_percents(segment: &str, call_mode: CallMode) -> String {
    let stray = if call_mode == CallMode::None {
        "%%"
    } else {
        "%%%%"
    };
    let doubled = if call_mode == CallMode::Auto {
        "%%%%"
    } else {
        "%%"
    };
    let chars: Vec<char> = segment.chars().collect();
    let byte_offsets: Vec<usize> = segment.char_indices().map(|(b, _)| b).collect();
    let mut out = String::with_capacity(segment.len());
    let mut i = 0;
    while let Some(&ch) = chars.get(i) {
        if ch != '%' {
            out.push(ch);
            i += 1;
            continue;
        }
        if chars.get(i + 1) == Some(&'%') {
            out.push_str(doubled);
            i += 2;
            continue;
        }
        if let Some(&boff) = byte_offsets.get(i)
            && let Some(slice) = segment.get(boff..)
            && let Some(m) = CMD_BATCH_ENV_VAR_RE.as_ref().and_then(|r| r.find(slice))
        {
            out.push_str(m.as_str());
            i += m.as_str().chars().count();
            continue;
        }
        out.push_str(stray);
        i += 1;
    }
    out
}

fn is_cmd_for_in_open_paren(line: &str, paren_byte: usize, stmt_start: usize) -> bool {
    let prefix = line.get(stmt_start..paren_byte).unwrap_or("").trim();
    CMD_FOR_IN_RE.as_ref().is_some_and(|r| r.is_match(prefix))
}

fn is_cmd_block_open_paren(line: &str, paren_byte: usize, stmt_start: usize) -> bool {
    let prefix = line.get(stmt_start..paren_byte).unwrap_or("").trim();
    if prefix.is_empty() || prefix == "@" {
        return true;
    }
    CMD_ELSE_DO_RE.as_ref().is_some_and(|r| r.is_match(prefix))
        || CMD_IF_RE.as_ref().is_some_and(|r| r.is_match(prefix))
        || CMD_FOR_IN_RE.as_ref().is_some_and(|r| r.is_match(prefix))
}

fn is_cmd_comment_or_empty(trimmed: &str) -> bool {
    trimmed.is_empty() || is_cmd_comment_prefix(trimmed)
}

fn count_cmd_unquoted_closing_parens(lines: &[&str], start_idx: usize) -> usize {
    let mut count = 0usize;
    for raw in lines.get(start_idx..).unwrap_or(&[]) {
        if is_cmd_comment_or_empty(raw.trim()) {
            continue;
        }
        let chars: Vec<char> = raw.chars().collect();
        let mut in_quotes = false;
        let mut i = 0;
        while let Some(&ch) = chars.get(i) {
            if ch == '"' {
                in_quotes = !in_quotes;
            } else if !in_quotes {
                if ch == '^' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                if ch == ')' {
                    count += 1;
                }
            }
            i += 1;
        }
    }
    count
}

fn process_windows_cmd_batch_line(
    line: &str,
    options: Option<&WindowsCommandResolutionOptions>,
) -> String {
    let chars: Vec<char> = line.chars().collect();
    let byte_offsets: Vec<usize> = line.char_indices().map(|(b, _)| b).collect();
    let byte_at = |idx: usize| -> usize { byte_offsets.get(idx).copied().unwrap_or(line.len()) };

    let mut out = String::with_capacity(line.len());
    let mut in_quotes = false;
    let mut at_stmt_start = true;
    let mut stmt_start_byte = 0usize;
    let mut open_block_parens = 0usize;
    let mut call_mode = CallMode::None;
    let mut seg_buf = String::new();

    let flush = |out: &mut String, seg: &mut String, mode: CallMode| {
        if !seg.is_empty() {
            out.push_str(&escape_batch_stray_percents(seg, mode));
            seg.clear();
        }
    };

    let mut i = 0;
    while let Some(&ch) = chars.get(i) {
        if !in_quotes && at_stmt_start {
            if matches!(ch, ' ' | '\t') {
                out.push(ch);
                i += 1;
                continue;
            }
            if ch == '(' {
                out.push('(');
                open_block_parens += 1;
                stmt_start_byte = byte_at(i + 1);
                call_mode = CallMode::None;
                i += 1;
                continue;
            }
            let mut cursor = i;
            let mut at_prefix = String::new();
            if chars.get(cursor) == Some(&'@') {
                at_prefix.push('@');
                cursor += 1;
                while let Some(&ws) = chars.get(cursor).filter(|&&c| c == ' ' || c == '\t') {
                    at_prefix.push(ws);
                    cursor += 1;
                }
            }
            let mut raw_tok_chars = 0usize;
            if chars.get(cursor) == Some(&'"') {
                if let Some(rel_close) = chars
                    .get(cursor + 1..)
                    .and_then(|s| s.iter().position(|&c| c == '"'))
                {
                    let mut end = cursor + 1 + rel_close + 1;
                    while let Some(&c) = chars.get(end) {
                        if c.is_whitespace() || matches!(c, '&' | '|' | '>' | '<' | '(' | ')') {
                            break;
                        }
                        end += 1;
                    }
                    raw_tok_chars = end - cursor;
                }
            } else if cursor < chars.len() {
                let mut end = cursor;
                while let Some(&c) = chars.get(end) {
                    if c.is_whitespace() || matches!(c, '&' | '|' | '>' | '<' | '(' | ')' | '"') {
                        break;
                    }
                    end += 1;
                }
                raw_tok_chars = end - cursor;
            }

            if raw_tok_chars > 0 {
                let raw_tok = line
                    .get(byte_at(cursor)..byte_at(cursor + raw_tok_chars))
                    .unwrap_or("");
                let unquoted = raw_tok.replace('"', "");
                if unquoted.eq_ignore_ascii_case("call") {
                    call_mode = CallMode::Explicit;
                    out.push_str(&at_prefix);
                    out.push_str(raw_tok);
                } else if is_windows_batch_shim_command(&unquoted, options) {
                    call_mode = CallMode::Auto;
                    out.push_str(&at_prefix);
                    out.push_str("call ");
                    out.push_str(&escape_batch_stray_percents(raw_tok, call_mode));
                } else {
                    call_mode = CallMode::None;
                    out.push_str(&at_prefix);
                    out.push_str(&escape_batch_stray_percents(raw_tok, call_mode));
                }
                i = cursor + raw_tok_chars;
                at_stmt_start = false;
                continue;
            }
            if !at_prefix.is_empty() {
                out.push_str(&at_prefix);
                i = cursor;
                call_mode = CallMode::None;
                at_stmt_start = false;
                continue;
            }
            call_mode = CallMode::None;
            at_stmt_start = false;
        }

        if ch == '"' {
            in_quotes = !in_quotes;
            seg_buf.push(ch);
            i += 1;
            continue;
        }
        if !in_quotes
            && ch == '^'
            && let Some(&next) = chars.get(i + 1)
            && next != '%'
        {
            seg_buf.push(ch);
            seg_buf.push(next);
            i += 2;
            continue;
        }
        if !in_quotes && (ch == '&' || ch == '|') {
            if chars.get(i + 1) == Some(&ch) {
                flush(&mut out, &mut seg_buf, call_mode);
                out.push(ch);
                out.push(ch);
                i += 2;
                at_stmt_start = true;
                stmt_start_byte = byte_at(i);
                call_mode = CallMode::None;
                continue;
            }
            if ch == '&' {
                if i > 0 && chars.get(i - 1) == Some(&'>') {
                    seg_buf.push(ch);
                    i += 1;
                    continue;
                }
                flush(&mut out, &mut seg_buf, call_mode);
                out.push(ch);
                i += 1;
                at_stmt_start = true;
                stmt_start_byte = byte_at(i);
                call_mode = CallMode::None;
                continue;
            }
            flush(&mut out, &mut seg_buf, call_mode);
            out.push(ch);
            i += 1;
            stmt_start_byte = byte_at(i);
            call_mode = CallMode::None;
            continue;
        }
        let cur_byte = byte_at(i);
        if !in_quotes && ch == '(' && is_cmd_block_open_paren(line, cur_byte, stmt_start_byte) {
            let is_for_in = is_cmd_for_in_open_paren(line, cur_byte, stmt_start_byte);
            flush(&mut out, &mut seg_buf, call_mode);
            out.push('(');
            open_block_parens += 1;
            if !is_for_in {
                at_stmt_start = true;
            }
            i += 1;
            stmt_start_byte = byte_at(i);
            call_mode = CallMode::None;
            continue;
        }
        if !in_quotes && ch == ')' && open_block_parens > 0 {
            flush(&mut out, &mut seg_buf, call_mode);
            out.push(')');
            open_block_parens -= 1;
            i += 1;
            stmt_start_byte = byte_at(i);
            call_mode = CallMode::None;
            continue;
        }
        seg_buf.push(ch);
        i += 1;
    }

    flush(&mut out, &mut seg_buf, call_mode);
    out
}

/// Builds a fail-fast Windows `.cmd` batch script for non-PowerShell multiline commands.
pub fn build_windows_cmd_batch_script(
    command: &str,
    options: Option<&WindowsCommandResolutionOptions>,
) -> String {
    let raw_lines: Vec<&str> = command
        .trim()
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut out: Vec<String> = vec!["@echo off".to_owned()];
    let mut paren_depth = 0usize;

    for (line_idx, &raw_line) in raw_lines.iter().enumerate() {
        let trimmed = raw_line.trim();
        if is_cmd_comment_or_empty(trimmed) {
            out.push(raw_line.to_owned());
            continue;
        }
        out.push(process_windows_cmd_batch_line(raw_line, options));

        let chars: Vec<char> = raw_line.chars().collect();
        let byte_offsets: Vec<usize> = raw_line.char_indices().map(|(b, _)| b).collect();
        let byte_at =
            |idx: usize| -> usize { byte_offsets.get(idx).copied().unwrap_or(raw_line.len()) };
        let mut in_quotes = false;
        let mut stmt_start = 0usize;
        let mut next_depth = paren_depth;
        let mut i = 0;
        while let Some(&ch) = chars.get(i) {
            if ch == '"' {
                in_quotes = !in_quotes;
            } else if !in_quotes {
                if ch == '^' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                if ch == '&' || ch == '|' {
                    stmt_start = byte_at(i + 1);
                } else if ch == '(' && is_cmd_block_open_paren(raw_line, byte_at(i), stmt_start) {
                    next_depth += 1;
                    stmt_start = byte_at(i + 1);
                } else if ch == ')' && next_depth > 0 {
                    next_depth -= 1;
                    stmt_start = byte_at(i + 1);
                }
            }
            i += 1;
        }
        paren_depth = if next_depth > 0 {
            next_depth.min(count_cmd_unquoted_closing_parens(&raw_lines, line_idx + 1))
        } else {
            0
        };
        let continues = raw_line.trim_end().ends_with('^');
        let is_label = CMD_LABEL_RE.as_ref().is_some_and(|r| r.is_match(trimmed));
        if paren_depth == 0 && !continues && !is_label {
            out.push("if %ERRORLEVEL% neq 0 exit /b %ERRORLEVEL%".to_owned());
        }
    }

    format!("{}\r\n", out.join("\r\n"))
}

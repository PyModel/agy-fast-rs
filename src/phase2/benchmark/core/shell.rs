use super::types::{
    BENIGN_GLUE_CMDS, ENV_NAME_RE, FD_MUTATING_ARGS, FD_TARGET_RE, FIND_MUTATING_ARGS,
    GIT_ALWAYS_READONLY_SUBCMDS, GIT_BRANCH_VALUE_FLAGS, GIT_GLOBAL_BOOL_FLAGS,
    GIT_GLOBAL_VALUE_FLAGS, GIT_TAG_N_RE, KNOWN_SYSTEM_BIN_PREFIXES, NULL_REDIRECT_TARGET_RE,
    READONLY_SIMPLE_CMDS, re_is_match,
};

struct ShellToken {
    value: String,
    quoted: bool,
    is_env_assign: bool,
}

fn read_shell_word(chars: &[char], i: &mut usize) -> Option<ShellToken> {
    let len = chars.len();
    let mut value = String::new();
    let mut quoted = false;
    let mut has_chars = false;
    let mut is_env_assign = false;

    while *i < len {
        let ch = chars.get(*i).copied().unwrap_or('\0');
        if ch == '\'' {
            quoted = true;
            has_chars = true;
            *i += 1;
            while *i < len && chars.get(*i).copied() != Some('\'') {
                if let Some(&c) = chars.get(*i) {
                    value.push(c);
                }
                *i += 1;
            }
            if *i < len {
                *i += 1;
            }
            continue;
        }
        if ch == '"' {
            quoted = true;
            has_chars = true;
            *i += 1;
            while *i < len && chars.get(*i).copied() != Some('"') {
                let inner = chars.get(*i).copied().unwrap_or('\0');
                if inner == '\\'
                    && let Some(&nxt) = chars.get(*i + 1)
                {
                    if nxt == '\n' {
                        *i += 2;
                        continue;
                    }
                    if matches!(nxt, '"' | '\\' | '$' | '`') {
                        value.push(nxt);
                        *i += 2;
                        continue;
                    }
                }
                if inner == '`' || (inner == '$' && chars.get(*i + 1).copied() == Some('(')) {
                    return None;
                }
                value.push(inner);
                *i += 1;
            }
            if *i < len {
                *i += 1;
            }
            continue;
        }
        if ch == '\\' {
            if let Some(&nxt) = chars.get(*i + 1) {
                if nxt == '\n' {
                    *i += 2;
                    continue;
                }
                if nxt == '\r' && chars.get(*i + 2).copied() == Some('\n') {
                    *i += 3;
                    continue;
                }
                value.push(nxt);
                has_chars = true;
                *i += 2;
                continue;
            }
            value.push(ch);
            has_chars = true;
            *i += 1;
            continue;
        }
        if ch == '`' || (ch == '$' && chars.get(*i + 1).copied() == Some('(')) {
            return None;
        }
        if matches!(
            ch,
            ' ' | '\t' | '\r' | '\n' | '|' | '&' | ';' | '<' | '>' | '(' | ')'
        ) {
            break;
        }
        if ch == '=' && !quoted && !is_env_assign && re_is_match(&ENV_NAME_RE, &value) {
            is_env_assign = true;
        }
        value.push(ch);
        has_chars = true;
        *i += 1;
    }

    if has_chars {
        Some(ShellToken {
            value,
            quoted,
            is_env_assign,
        })
    } else {
        Some(ShellToken {
            value: String::new(),
            quoted: false,
            is_env_assign: false,
        })
    }
}

/// One simple command of a script.
struct ShellSegment {
    tokens: Vec<ShellToken>,
    /// Reads the output of the segment before it.
    piped: bool,
}

/// Collects segments and remembers which separator came before each one.
#[derive(Default)]
struct SegmentList {
    done: Vec<ShellSegment>,
    after_pipe: bool,
}

impl SegmentList {
    /// Ends the current segment. An empty one keeps the last separator: `a |` may continue on the
    /// next line.
    fn end(&mut self, current: &mut Vec<ShellToken>, with_pipe: bool) {
        if !current.is_empty() {
            self.done.push(ShellSegment {
                tokens: std::mem::take(current),
                piped: self.after_pipe,
            });
            self.after_pipe = with_pipe;
        }
    }
}

fn parse_safe_shell_segments(cmd: &str) -> Option<Vec<ShellSegment>> {
    let chars: Vec<char> = cmd.chars().collect();
    let len = chars.len();
    let mut segments = SegmentList::default();
    let mut current: Vec<ShellToken> = Vec::new();
    let mut i = 0usize;

    while i < len {
        let ch = chars.get(i).copied().unwrap_or('\0');
        if ch == ' ' || ch == '\t' {
            i += 1;
            continue;
        }
        if ch == '\\'
            && (chars.get(i + 1).copied() == Some('\n')
                || (chars.get(i + 1).copied() == Some('\r')
                    && chars.get(i + 2).copied() == Some('\n')))
        {
            i += if chars.get(i + 1).copied() == Some('\r') {
                3
            } else {
                2
            };
            continue;
        }
        if ch == '#' {
            while i < len && chars.get(i).copied() != Some('\n') {
                i += 1;
            }
            continue;
        }
        if matches!(ch, '\n' | '\r' | ';') {
            segments.end(&mut current, false);
            i += 1;
            continue;
        }
        if ch == '|' {
            let is_or = chars.get(i + 1).copied() == Some('|');
            segments.end(&mut current, !is_or);
            i += if is_or { 2 } else { 1 };
            continue;
        }
        if ch == '&' {
            if chars.get(i + 1).copied() == Some('&') {
                segments.end(&mut current, false);
                i += 2;
                continue;
            }
            if chars.get(i + 1).copied() == Some('>') {
                i += if chars.get(i + 2).copied() == Some('>') {
                    3
                } else {
                    2
                };
                while i < len && matches!(chars.get(i).copied(), Some(' ' | '\t')) {
                    i += 1;
                }
                let target = read_shell_word(&chars, &mut i)?;
                if !re_is_match(&NULL_REDIRECT_TARGET_RE, &target.value) {
                    return None;
                }
                continue;
            }
            return None;
        }
        if ch == '(' || ch == ')' {
            return None;
        }

        let saved_pos = i;
        let mut has_fd_prefix = false;
        while i < len && chars.get(i).is_some_and(char::is_ascii_digit) {
            i += 1;
            has_fd_prefix = true;
        }
        if !(has_fd_prefix && matches!(chars.get(i).copied(), Some('>' | '<'))) {
            i = saved_pos;
        }

        let op = chars.get(i).copied().unwrap_or('\0');
        if op == '>' {
            i += 1;
            if chars.get(i).copied() == Some('&') {
                i += 1;
                while i < len && matches!(chars.get(i).copied(), Some(' ' | '\t')) {
                    i += 1;
                }
                let target = read_shell_word(&chars, &mut i)?;
                if !re_is_match(&FD_TARGET_RE, &target.value) {
                    return None;
                }
                continue;
            }
            if matches!(chars.get(i).copied(), Some('>' | '|')) {
                i += 1;
            }
            while i < len && matches!(chars.get(i).copied(), Some(' ' | '\t')) {
                i += 1;
            }
            let target = read_shell_word(&chars, &mut i)?;
            if !re_is_match(&NULL_REDIRECT_TARGET_RE, &target.value) {
                return None;
            }
            continue;
        }
        if op == '<' {
            if chars.get(i + 1).copied() == Some('<') {
                if chars.get(i + 2).copied() == Some('<') {
                    i += 3;
                    while i < len && matches!(chars.get(i).copied(), Some(' ' | '\t')) {
                        i += 1;
                    }
                    let _ = read_shell_word(&chars, &mut i)?;
                    continue;
                }
                return None;
            }
            if chars.get(i + 1).copied() == Some('>') {
                return None;
            }
            i += 1;
            if chars.get(i).copied() == Some('&') {
                i += 1;
            }
            while i < len && matches!(chars.get(i).copied(), Some(' ' | '\t')) {
                i += 1;
            }
            let _ = read_shell_word(&chars, &mut i)?;
            continue;
        }

        let tok = read_shell_word(&chars, &mut i)?;
        if !tok.value.is_empty() || tok.quoted {
            current.push(tok);
        }
    }

    segments.end(&mut current, false);
    Some(segments.done)
}

fn normalize_command_name(raw: &str) -> &str {
    for &prefix in KNOWN_SYSTEM_BIN_PREFIXES {
        if let Some(rest) = raw.strip_prefix(prefix)
            && !rest.is_empty()
            && !rest.contains('/')
        {
            return rest;
        }
    }
    raw
}

fn is_sed_mutating(args: &[&str]) -> bool {
    let mut i = 0usize;
    while i < args.len() {
        let a = args.get(i).copied().unwrap_or("");
        if a == "--" {
            break;
        }
        if a == "--in-place" || a.starts_with("--in-place=") {
            return true;
        }
        if matches!(a, "-e" | "-f" | "--expression" | "--file") {
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix('-')
            && !rest.starts_with('-')
            && !rest.is_empty()
        {
            for flag in rest.chars() {
                if flag == 'e' || flag == 'f' {
                    break;
                }
                if flag == 'i' {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn is_awk_mutating(args: &[&str]) -> bool {
    for (i, &a) in args.iter().enumerate() {
        if a == "--" {
            break;
        }
        if a == "-i" && args.get(i + 1).copied() == Some("inplace") {
            return true;
        }
        if a == "-iinplace" || a == "--include=inplace" {
            return true;
        }
        if a == "--include" && args.get(i + 1).copied() == Some("inplace") {
            return true;
        }
    }
    false
}

fn is_git_list_filter_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--contains" | "--no-contains" | "--merged" | "--no-merged" | "--points-at"
    )
}

fn is_readonly_git_branch(args: &[&str]) -> bool {
    let mut explicit_list = false;
    let mut positional_count = 0usize;
    let mut i = 0usize;
    while i < args.len() {
        let a = args.get(i).copied().unwrap_or("");
        if a == "--" {
            positional_count += args.len().saturating_sub(i + 1);
            break;
        }
        if a == "--list" {
            explicit_list = true;
            i += 1;
            continue;
        }
        if matches!(
            a,
            "--delete"
                | "--move"
                | "--copy"
                | "--force"
                | "--unset-upstream"
                | "--edit-description"
                | "--create-reflog"
                | "--track"
                | "--no-track"
                | "--set-upstream-to"
        ) || a.starts_with("--set-upstream-to=")
        {
            return false;
        }
        if GIT_BRANCH_VALUE_FLAGS.contains(&a) {
            if is_git_list_filter_flag(a) {
                explicit_list = true;
            }
            if args.get(i + 1).is_some_and(|n| !n.starts_with('-')) {
                i += 1;
            }
            i += 1;
            continue;
        }
        if a.starts_with("--") {
            let flag_name = a.split_once('=').map_or(a, |(k, _)| k);
            if is_git_list_filter_flag(flag_name) {
                explicit_list = true;
            }
            i += 1;
            continue;
        }
        if let Some(rest) = a.strip_prefix('-')
            && !rest.is_empty()
        {
            if rest
                .chars()
                .any(|c| matches!(c, 'd' | 'D' | 'm' | 'M' | 'c' | 'C' | 'f' | 'u'))
            {
                return false;
            }
            if rest.contains('l') {
                explicit_list = true;
            }
            i += 1;
            continue;
        }
        positional_count += 1;
        i += 1;
    }
    explicit_list || positional_count == 0
}

fn is_readonly_git_remote(args: &[&str]) -> bool {
    for &a in args {
        if a == "-v" || a == "--verbose" {
            continue;
        }
        return a == "show" || a == "get-url";
    }
    true
}

fn is_readonly_git_tag(args: &[&str]) -> bool {
    let mut explicit_list = false;
    let mut positional_count = 0usize;
    let mut i = 0usize;
    while i < args.len() {
        let a = args.get(i).copied().unwrap_or("");
        if a == "--" {
            positional_count += args.len().saturating_sub(i + 1);
            break;
        }
        if matches!(a, "-l" | "--list" | "--verify") {
            explicit_list = true;
            i += 1;
            continue;
        }
        if matches!(
            a,
            "--delete"
                | "--annotate"
                | "--sign"
                | "--force"
                | "--message"
                | "--file"
                | "--local-user"
        ) || a.starts_with("--message=")
            || a.starts_with("--file=")
            || a.starts_with("--local-user=")
        {
            return false;
        }
        if GIT_BRANCH_VALUE_FLAGS.contains(&a) {
            if is_git_list_filter_flag(a) {
                explicit_list = true;
            }
            if args.get(i + 1).is_some_and(|n| !n.starts_with('-')) {
                i += 1;
            }
            i += 1;
            continue;
        }
        if let Some(rest) = a.strip_prefix('-')
            && !rest.starts_with('-')
            && !rest.is_empty()
        {
            if re_is_match(&GIT_TAG_N_RE, a) {
                explicit_list = true;
                i += 1;
                continue;
            }
            if rest
                .chars()
                .any(|c| matches!(c, 'd' | 'a' | 's' | 'u' | 'f' | 'm' | 'F'))
            {
                return false;
            }
            if rest.chars().any(|c| matches!(c, 'l' | 'v')) {
                explicit_list = true;
            }
            i += 1;
            continue;
        }
        if a.starts_with("--") {
            let flag_name = a.split_once('=').map_or(a, |(k, _)| k);
            if is_git_list_filter_flag(flag_name) {
                explicit_list = true;
            }
            i += 1;
            continue;
        }
        positional_count += 1;
        i += 1;
    }
    explicit_list || positional_count == 0
}

fn is_readonly_git(args: &[&str]) -> bool {
    let mut idx = 0usize;
    while idx < args.len() {
        let a = args.get(idx).copied().unwrap_or("");
        if !a.starts_with('-') {
            break;
        }
        if GIT_GLOBAL_BOOL_FLAGS.contains(&a) {
            idx += 1;
            continue;
        }
        if GIT_GLOBAL_VALUE_FLAGS.contains(&a) {
            idx += 2;
            continue;
        }
        if (a.starts_with("-C") && a.len() > 2)
            || (a.starts_with("-c") && a.len() > 2)
            || a.starts_with("--git-dir=")
            || a.starts_with("--work-tree=")
            || a.starts_with("--namespace=")
            || a.starts_with("--super-prefix=")
            || a.starts_with("--config-env=")
        {
            idx += 1;
            continue;
        }
        return false;
    }
    let Some(&subcmd) = args.get(idx) else {
        return false;
    };
    let sub_args = args.get(idx + 1..).unwrap_or(&[]);
    if GIT_ALWAYS_READONLY_SUBCMDS.contains(&subcmd) {
        return !sub_args
            .iter()
            .any(|&a| a == "--output" || a.starts_with("--output="));
    }
    match subcmd {
        "branch" => is_readonly_git_branch(sub_args),
        "remote" => is_readonly_git_remote(sub_args),
        "tag" => is_readonly_git_tag(sub_args),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellSegmentKind {
    ReadonlySearch,
    BenignGlue,
    Other,
}

fn classify_shell_segment(tokens: &[ShellToken]) -> ShellSegmentKind {
    let mut idx = 0usize;
    while idx < tokens.len() && tokens.get(idx).is_some_and(|t| t.is_env_assign) {
        idx += 1;
    }
    let Some(first) = tokens.get(idx) else {
        return ShellSegmentKind::BenignGlue;
    };
    if normalize_command_name(&first.value) == "env" {
        idx += 1;
        while let Some(t) = tokens.get(idx) {
            if t.value == "--" {
                idx += 1;
                break;
            }
            if t.value == "-i" || t.is_env_assign {
                idx += 1;
                continue;
            }
            if t.value == "-u" && idx + 1 < tokens.len() {
                idx += 2;
                continue;
            }
            if t.value.starts_with('-') {
                return ShellSegmentKind::Other;
            }
            break;
        }
        if idx >= tokens.len() {
            return ShellSegmentKind::Other;
        }
    }

    let Some(cmd_tok) = tokens.get(idx) else {
        return ShellSegmentKind::Other;
    };
    let cmd_name = normalize_command_name(&cmd_tok.value);
    let lower_cmd = cmd_name.to_ascii_lowercase();
    let args: Vec<&str> = tokens
        .get(idx + 1..)
        .unwrap_or(&[])
        .iter()
        .map(|t| t.value.as_str())
        .collect();

    if READONLY_SIMPLE_CMDS.contains(&cmd_name)
        || READONLY_SIMPLE_CMDS.contains(&lower_cmd.as_str())
    {
        return ShellSegmentKind::ReadonlySearch;
    }
    if cmd_name == "find" {
        return if args.iter().any(|a| FIND_MUTATING_ARGS.contains(a)) {
            ShellSegmentKind::Other
        } else {
            ShellSegmentKind::ReadonlySearch
        };
    }
    if cmd_name == "fd" {
        return if args.iter().any(|a| {
            FD_MUTATING_ARGS.contains(a)
                || a.starts_with("--exec=")
                || a.starts_with("--exec-batch=")
        }) {
            ShellSegmentKind::Other
        } else {
            ShellSegmentKind::ReadonlySearch
        };
    }
    if cmd_name == "sed" {
        return if is_sed_mutating(&args) {
            ShellSegmentKind::Other
        } else {
            ShellSegmentKind::ReadonlySearch
        };
    }
    if cmd_name == "awk" || cmd_name == "gawk" {
        return if is_awk_mutating(&args) {
            ShellSegmentKind::Other
        } else {
            ShellSegmentKind::ReadonlySearch
        };
    }
    if cmd_name == "git" {
        return if is_readonly_git(&args) {
            ShellSegmentKind::ReadonlySearch
        } else {
            ShellSegmentKind::Other
        };
    }
    if BENIGN_GLUE_CMDS.contains(&cmd_name) {
        return ShellSegmentKind::BenignGlue;
    }
    ShellSegmentKind::Other
}

/// Number of searches in a script that only reads: each pipeline with a read-only search counts
/// once, so `rg foo | head` is one search. `0` when any part of the script does something else.
pub(crate) fn count_readonly_searches(cmd: &str) -> usize {
    let Some(segments) = parse_safe_shell_segments(cmd) else {
        return 0;
    };
    let mut searches = 0usize;
    let mut pipeline_counted = false;
    for seg in &segments {
        if !seg.piped {
            pipeline_counted = false;
        }
        match classify_shell_segment(&seg.tokens) {
            ShellSegmentKind::Other => return 0,
            ShellSegmentKind::ReadonlySearch if !pipeline_counted => {
                pipeline_counted = true;
                searches += 1;
            }
            ShellSegmentKind::ReadonlySearch | ShellSegmentKind::BenignGlue => {}
        }
    }
    searches
}

pub(crate) fn is_readonly_search_shell(cmd: &str) -> bool {
    count_readonly_searches(cmd) > 0
}

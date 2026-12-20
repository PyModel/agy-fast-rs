//! Read-only `git` query validation, hardening, and execution (`src/tools/batch-search.ts`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::utils::exec_utils::{ExecOptions, build_spawn_env, exec_binary_async};
use crate::utils::utf16::{is_js_whitespace, js_trim};

use super::QueryBudgetContext;

const READONLY_GIT_SUBCOMMANDS: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "branch",
    "rev-parse",
    "ls-files",
    "ls-tree",
    "blame",
    "shortlog",
    "describe",
    "tag",
    "remote",
    "grep",
    "rev-list",
    "cat-file",
];

const FORBIDDEN_GIT_GLOBAL_FLAGS: &[&str] = &[
    "-c",
    "--config",
    "--config-env",
    "--exec-path",
    "--ext-diff",
    "--textconv",
    "--output",
    "--exec",
    "--upload-pack",
    "--git-dir",
    "--work-tree",
];

const ALLOWED_BRANCH_BOOL_FLAGS: &[&str] = &[
    "--all",
    "--remotes",
    "--verbose",
    "--list",
    "--show-current",
    "--no-abbrev",
    "--no-color",
    "--ignore-case",
    "--omit-empty",
    "--no-column",
    "--quiet",
];

const ALLOWED_BRANCH_EQ_ONLY_OPTIONAL_FLAGS: &[&str] = &["--abbrev", "--color", "--column"];
const ALLOWED_BRANCH_COMMIT_OPTIONAL_FLAGS: &[&str] = &["--merged", "--no-merged"];
const ALLOWED_BRANCH_COMMIT_VALUE_FLAGS: &[&str] = &["--contains", "--no-contains", "--points-at"];
const ALLOWED_BRANCH_VALUE_FLAGS: &[&str] = &[
    "--contains",
    "--no-contains",
    "--points-at",
    "--sort",
    "--format",
];

const ALLOWED_TAG_BOOL_FLAGS: &[&str] = &[
    "--list",
    "--no-color",
    "--ignore-case",
    "--omit-empty",
    "--no-column",
];
const ALLOWED_TAG_EQ_ONLY_OPTIONAL_FLAGS: &[&str] = &["--color", "--column"];
const ALLOWED_TAG_COMMIT_OPTIONAL_FLAGS: &[&str] = &["--merged", "--no-merged"];
const ALLOWED_TAG_COMMIT_VALUE_FLAGS: &[&str] = &["--contains", "--no-contains", "--points-at"];
const ALLOWED_TAG_VALUE_FLAGS: &[&str] = &[
    "--contains",
    "--no-contains",
    "--points-at",
    "--sort",
    "--format",
];

const ALLOWED_REMOTE_SUBCOMMANDS: &[&str] = &["show", "get-url"];

const GREP_LONG_NUMERIC_VALUE_FLAGS: &[&str] = &[
    "--context",
    "--before-context",
    "--after-context",
    "--max-count",
    "--max-depth",
    "--threads",
];

static GREP_NUMERIC_VALUE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[0-9]+[kKmMgG]?$").ok());
static GREP_SEPARATE_NUMERIC_VALUE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[+-]?[0-9]+[kKmMgG]?$").ok());
static TAG_SHORT_LINES_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^-n[0-9]*$").ok());

const ALLOWED_CAT_FILE_SHORT_FLAGS: &[&str] = &["-t", "-s", "-p", "-e"];
const ALLOWED_CAT_FILE_LONG_FLAGS: &[&str] = &[
    "--allow-unknown-type",
    "--use-mailmap",
    "--no-use-mailmap",
    "--mailmap",
    "--no-mailmap",
];

const SHORTLOG_VALUE_FLAGS: &[&str] = &[
    "--group",
    "--format",
    "--since",
    "--after",
    "--until",
    "--before",
    "--author",
    "--committer",
    "--grep",
    "--max-count",
    "--skip",
];

const SHORTLOG_REV_SELECTOR_FLAGS: &[&str] = &[
    "--all",
    "--branches",
    "--tags",
    "--remotes",
    "--glob",
    "--stdin",
];

fn has_env_key(env: &HashMap<String, String>, key: &str) -> bool {
    if cfg!(windows) {
        env.keys().any(|k| k.eq_ignore_ascii_case(key))
    } else {
        env.contains_key(key)
    }
}

/// Builds a non-interactive environment for `git` invocations (`withNonInteractiveGitEnv`).
pub(crate) fn non_interactive_git_env() -> HashMap<String, String> {
    let mut env = build_spawn_env(None);
    if !has_env_key(&env, "GIT_TERMINAL_PROMPT") {
        env.insert("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    }
    if !has_env_key(&env, "GCM_INTERACTIVE") {
        env.insert("GCM_INTERACTIVE".to_string(), "never".to_string());
    }
    env
}

/// Splits a shell-like git query string into argument tokens (`tokenizeArgs`).
pub fn tokenize_args(input: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut quote: Option<char> = None;
    let mut escape = false;

    for ch in input.chars() {
        if escape {
            current.push(ch);
            has_token = true;
            escape = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escape = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            has_token = true;
            continue;
        }
        if is_js_whitespace(ch) {
            if has_token {
                tokens.push(std::mem::take(&mut current));
                has_token = false;
            }
            continue;
        }
        current.push(ch);
        has_token = true;
    }

    if quote.is_some() {
        return Err("Unterminated quote in git query".to_string());
    }
    if escape {
        return Err("Trailing escape backslash in git query".to_string());
    }
    if has_token {
        tokens.push(current);
    }
    Ok(tokens)
}

fn flag_name_of(arg: &str) -> &str {
    arg.split_once('=').map_or(arg, |(name, _)| name)
}

fn is_allowed_grep_short_bool(ch: char) -> bool {
    matches!(
        ch,
        'v' | 'i'
            | 'w'
            | 'a'
            | 'I'
            | 'r'
            | 'E'
            | 'G'
            | 'F'
            | 'P'
            | 'n'
            | 'h'
            | 'H'
            | 'l'
            | 'L'
            | 'z'
            | 'o'
            | 'c'
            | 'p'
            | 'W'
            | 'q'
            | '0'..='9'
    )
}

fn validate_status_args(rest: &[String]) -> Result<(), String> {
    for arg in rest {
        if arg == "--" {
            break;
        }
        if arg.starts_with("--") {
            let flag_name = flag_name_of(arg);
            if flag_name.starts_with("--v") {
                return Err(format!(
                    "Flag '{arg}' is not allowed in read-only git status query (verbose status executes diff textconv; use 'diff' instead)"
                ));
            }
        } else if let Some(short_chars) = arg.strip_prefix('-')
            && !short_chars.is_empty()
        {
            for ch in short_chars.chars() {
                // -u[<mode>] and -M[<n>] consume the remainder of the token as their value
                if ch == 'u' || ch == 'M' {
                    break;
                }
                if ch == 'v' {
                    return Err(format!(
                        "Flag '{arg}' is not allowed in read-only git status query (verbose status executes diff textconv; use 'diff' instead)"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn validate_branch_args(rest: &[String]) -> Result<(), String> {
    let mut has_list_flag = false;
    let mut expect_value = false;
    let mut expect_non_flag_commit = false;
    for arg in rest {
        if expect_value {
            expect_value = false;
            continue;
        }
        if expect_non_flag_commit {
            expect_non_flag_commit = false;
            if arg.starts_with('-') {
                return Err(format!(
                    "Expected commit ref after commit filter flag (got '{arg}')"
                ));
            }
            continue;
        }
        if arg == "--" {
            if !has_list_flag {
                return Err(
                    "Positional branch arguments are only allowed with --list in read-only mode"
                        .to_string(),
                );
            }
            break;
        }
        if arg.starts_with("--") {
            let has_eq = arg.contains('=');
            let flag_name = flag_name_of(arg);
            if has_eq {
                if !ALLOWED_BRANCH_VALUE_FLAGS.contains(&flag_name)
                    && !ALLOWED_BRANCH_EQ_ONLY_OPTIONAL_FLAGS.contains(&flag_name)
                    && !ALLOWED_BRANCH_COMMIT_OPTIONAL_FLAGS.contains(&flag_name)
                {
                    return Err(format!(
                        "Flag '{arg}' is not allowed in read-only git branch query"
                    ));
                }
            } else if ALLOWED_BRANCH_COMMIT_VALUE_FLAGS.contains(&flag_name) {
                expect_non_flag_commit = true;
                has_list_flag = true;
            } else if ALLOWED_BRANCH_COMMIT_OPTIONAL_FLAGS.contains(&flag_name) {
                // `--merged`/`--no-merged` take an optional `[<commit>]`, so a following flag is valid.
                has_list_flag = true;
            } else if ALLOWED_BRANCH_VALUE_FLAGS.contains(&flag_name) {
                expect_value = true;
            } else if !ALLOWED_BRANCH_BOOL_FLAGS.contains(&flag_name)
                && !ALLOWED_BRANCH_EQ_ONLY_OPTIONAL_FLAGS.contains(&flag_name)
            {
                return Err(format!(
                    "Flag '{arg}' is not allowed in read-only git branch query"
                ));
            }
            if flag_name == "--list"
                || ALLOWED_BRANCH_COMMIT_OPTIONAL_FLAGS.contains(&flag_name)
                || ALLOWED_BRANCH_COMMIT_VALUE_FLAGS.contains(&flag_name)
            {
                has_list_flag = true;
            }
        } else if let Some(short_chars) = arg.strip_prefix('-')
            && !short_chars.is_empty()
        {
            for ch in short_chars.chars() {
                if !matches!(ch, 'a' | 'r' | 'v' | 'l' | 'q' | 'i') {
                    return Err(format!(
                        "Flag '{arg}' is not allowed in read-only git branch query"
                    ));
                }
                if ch == 'l' {
                    has_list_flag = true;
                }
            }
        } else if !has_list_flag {
            return Err(format!(
                "Positional branch argument '{arg}' is only allowed with --list in read-only mode"
            ));
        }
    }
    Ok(())
}

fn validate_tag_args(rest: &[String]) -> Result<(), String> {
    let mut allows_positionals = false;
    let mut expect_value = false;
    let mut expect_non_flag_commit = false;
    for arg in rest {
        if expect_value {
            expect_value = false;
            continue;
        }
        if expect_non_flag_commit {
            expect_non_flag_commit = false;
            if arg.starts_with('-') {
                return Err(format!(
                    "Expected commit ref after commit filter flag (got '{arg}')"
                ));
            }
            continue;
        }
        if arg == "--" {
            if !allows_positionals {
                return Err(
                    "Positional tag arguments are only allowed with --list in read-only mode"
                        .to_string(),
                );
            }
            break;
        }
        if arg.starts_with("--") {
            let has_eq = arg.contains('=');
            let flag_name = flag_name_of(arg);
            if has_eq {
                if !ALLOWED_TAG_VALUE_FLAGS.contains(&flag_name)
                    && !ALLOWED_TAG_EQ_ONLY_OPTIONAL_FLAGS.contains(&flag_name)
                    && !ALLOWED_TAG_COMMIT_OPTIONAL_FLAGS.contains(&flag_name)
                {
                    return Err(format!(
                        "Flag '{arg}' is not allowed in read-only git tag query"
                    ));
                }
            } else if ALLOWED_TAG_COMMIT_VALUE_FLAGS.contains(&flag_name) {
                expect_non_flag_commit = true;
                allows_positionals = true;
            } else if ALLOWED_TAG_COMMIT_OPTIONAL_FLAGS.contains(&flag_name) {
                allows_positionals = true;
            } else if ALLOWED_TAG_VALUE_FLAGS.contains(&flag_name) {
                expect_value = true;
            } else if !ALLOWED_TAG_BOOL_FLAGS.contains(&flag_name)
                && !ALLOWED_TAG_EQ_ONLY_OPTIONAL_FLAGS.contains(&flag_name)
            {
                return Err(format!(
                    "Flag '{arg}' is not allowed in read-only git tag query"
                ));
            }
            if flag_name == "--list"
                || ALLOWED_TAG_COMMIT_OPTIONAL_FLAGS.contains(&flag_name)
                || ALLOWED_TAG_COMMIT_VALUE_FLAGS.contains(&flag_name)
            {
                allows_positionals = true;
            }
        } else if let Some(short_chars) = arg.strip_prefix('-')
            && !short_chars.is_empty()
        {
            if TAG_SHORT_LINES_RE
                .as_ref()
                .is_some_and(|re| re.is_match(arg))
            {
                allows_positionals = true;
            } else {
                for ch in short_chars.chars() {
                    if !matches!(ch, 'l' | 'i') {
                        return Err(format!(
                            "Flag '{arg}' is not allowed in read-only git tag query"
                        ));
                    }
                    if ch == 'l' {
                        allows_positionals = true;
                    }
                }
            }
        } else if !allows_positionals {
            return Err(format!(
                "Positional tag argument '{arg}' is only allowed with --list in read-only mode"
            ));
        }
    }
    Ok(())
}

fn validate_remote_args(rest: &[String]) -> Result<(), String> {
    let mut remote_subcmd: Option<&str> = None;
    for arg in rest {
        if let Some(sub) = remote_subcmd {
            if arg.starts_with('-') {
                let ok_flag = (sub == "show" && arg == "-n")
                    || (sub == "get-url" && (arg == "--push" || arg == "--all"));
                if !ok_flag {
                    return Err(format!(
                        "Flag '{arg}' is not allowed for read-only git remote {sub}"
                    ));
                }
            } else if arg.contains("://")
                || arg.contains(':')
                || arg.contains('/')
                || arg.contains('\\')
            {
                return Err(format!(
                    "Remote target '{arg}' must be a configured remote name, not a URL or path"
                ));
            }
        } else {
            if arg == "-v" || arg == "--verbose" {
                continue;
            }
            if arg.starts_with('-') {
                return Err(format!(
                    "Flag '{arg}' is not allowed in read-only git remote query"
                ));
            }
            if !ALLOWED_REMOTE_SUBCOMMANDS.contains(&arg.as_str()) {
                return Err(format!(
                    "Mutating git remote subcommand '{arg}' is not allowed"
                ));
            }
            remote_subcmd = Some(arg.as_str());
        }
    }
    Ok(())
}

fn validate_grep_args(rest: &[String]) -> Result<(), String> {
    let mut expect_value = false;
    let mut expect_numeric_value = false;
    for arg in rest {
        if expect_value {
            expect_value = false;
            continue;
        }
        if expect_numeric_value {
            expect_numeric_value = false;
            if !GREP_SEPARATE_NUMERIC_VALUE_RE
                .as_ref()
                .is_some_and(|re| re.is_match(arg))
            {
                return Err(format!(
                    "Flag '{arg}' is not allowed in read-only git grep query"
                ));
            }
            continue;
        }
        if arg == "--" {
            break;
        }
        if arg.starts_with("--") {
            let has_eq = arg.contains('=');
            let flag_name = flag_name_of(arg);
            if flag_name.starts_with("--op") || flag_name.starts_with("--no-ind") {
                return Err(format!(
                    "Flag '{arg}' is not allowed in read-only git grep query"
                ));
            }
            if !has_eq && GREP_LONG_NUMERIC_VALUE_FLAGS.contains(&flag_name) {
                expect_numeric_value = true;
            }
        } else if let Some(chars) = arg.strip_prefix('-')
            && !chars.is_empty()
        {
            for (byte_idx, ch) in chars.char_indices() {
                if matches!(ch, 'A' | 'B' | 'C' | 'm') {
                    let tail = chars.get(byte_idx + ch.len_utf8()..).unwrap_or("");
                    if tail.is_empty() {
                        expect_numeric_value = true;
                    } else if !GREP_NUMERIC_VALUE_RE
                        .as_ref()
                        .is_some_and(|re| re.is_match(tail))
                    {
                        return Err(format!(
                            "Flag '{arg}' is not allowed in read-only git grep query"
                        ));
                    }
                    break;
                }
                if matches!(ch, 'e' | 'f') {
                    if byte_idx + ch.len_utf8() == chars.len() {
                        expect_value = true;
                    }
                    break;
                }
                if !is_allowed_grep_short_bool(ch) {
                    return Err(format!(
                        "Flag '{arg}' is not allowed in read-only git grep query"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Validates a read-only `git` query and returns `["--no-pager", subcmd, ...rest]`.
pub fn validate_readonly_git_args(pattern: &str) -> Result<Vec<String>, String> {
    let raw_tokens = tokenize_args(js_trim(pattern))?;
    let tokens: &[String] = if raw_tokens.first().is_some_and(|t| t == "git") {
        raw_tokens.get(1..).unwrap_or(&[])
    } else {
        &raw_tokens
    };
    let Some(subcmd) = tokens.first() else {
        return Err(
            "Empty git query. Example: 'status --short' or 'log -n 5 --oneline'".to_string(),
        );
    };
    if subcmd.starts_with('-') {
        return Err(format!(
            "Git query must start with a read-only subcommand (got '{subcmd}')"
        ));
    }
    if !READONLY_GIT_SUBCOMMANDS.contains(&subcmd.as_str()) {
        return Err(format!(
            "Git subcommand '{subcmd}' is not allowed in batch_search (read-only only: {})",
            READONLY_GIT_SUBCOMMANDS.join(", ")
        ));
    }

    let rest = tokens.get(1..).unwrap_or(&[]);
    let mut after_double_dash = false;
    for arg in rest {
        if matches!(arg.as_str(), "&&" | "||" | ";" | "|") {
            return Err(format!(
                "Shell operator '{arg}' is not supported in git queries; split chained commands into separate batch_search queries"
            ));
        }
        if after_double_dash {
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        let flag_name = flag_name_of(arg);
        let is_allowed_c_flag = (subcmd == "grep" && arg.starts_with("-c") && !arg.contains('='))
            || (subcmd == "ls-files" && arg == "-c");
        if !is_allowed_c_flag
            && (FORBIDDEN_GIT_GLOBAL_FLAGS.contains(&flag_name)
                || arg.starts_with("--output=")
                || flag_name == "--ext"
                || flag_name.starts_with("--ext-")
                || flag_name.starts_with("--textc")
                || (arg.starts_with("-c") && arg.len() > 2))
        {
            return Err(format!(
                "Flag '{arg}' is not allowed in read-only git query"
            ));
        }
    }

    match subcmd.as_str() {
        "diff" => {
            for arg in rest {
                if arg == "--" {
                    break;
                }
                if arg.starts_with("--") && flag_name_of(arg) == "--no-index" {
                    return Err(format!(
                        "Flag '{arg}' is not allowed in read-only git diff query"
                    ));
                }
            }
        }
        "status" => validate_status_args(rest)?,
        "branch" => validate_branch_args(rest)?,
        "tag" => validate_tag_args(rest)?,
        "remote" => validate_remote_args(rest)?,
        "grep" => validate_grep_args(rest)?,
        "rev-list" => {
            for arg in rest {
                if arg == "--" {
                    break;
                }
                if arg.starts_with("--") && flag_name_of(arg).starts_with("--std") {
                    return Err(format!(
                        "Flag '{arg}' is not allowed in read-only git rev-list query"
                    ));
                }
            }
        }
        "cat-file" => {
            for arg in rest {
                if arg == "--" {
                    break;
                }
                if arg.starts_with('-')
                    && !ALLOWED_CAT_FILE_SHORT_FLAGS.contains(&arg.as_str())
                    && !ALLOWED_CAT_FILE_LONG_FLAGS.contains(&arg.as_str())
                {
                    return Err(format!(
                        "Flag '{arg}' is not allowed in read-only git cat-file query"
                    ));
                }
            }
        }
        _ => {}
    }

    let mut out = Vec::with_capacity(tokens.len() + 1);
    out.push("--no-pager".to_string());
    out.extend(tokens.iter().cloned());
    Ok(out)
}

fn harden_git_exec_args(validated_args: &[String]) -> Vec<String> {
    let subcmd = validated_args.get(1).map(String::as_str);
    let rest = validated_args.get(2..).unwrap_or(&[]);
    let mut sub_args: Vec<String> = match subcmd {
        Some("diff" | "log" | "show" | "rev-list") => {
            let mut v = vec!["--no-ext-diff".to_string(), "--no-textconv".to_string()];
            v.extend(rest.iter().cloned());
            v
        }
        Some("blame" | "grep") => {
            let mut v = vec!["--no-textconv".to_string()];
            v.extend(rest.iter().cloned());
            v
        }
        Some("remote") => {
            let mut v = rest.to_vec();
            if let Some(remote_sub_idx) = rest.iter().position(|a| !a.starts_with('-'))
                && rest.get(remote_sub_idx).is_some_and(|s| s == "show")
                && !rest.iter().any(|a| a == "-n")
            {
                v.insert(remote_sub_idx + 1, "-n".to_string());
            }
            v
        }
        Some("shortlog") => {
            let mut has_rev = false;
            let mut expect_val = false;
            let mut dash_dash_idx: Option<usize> = None;
            for (i, a) in rest.iter().enumerate() {
                if expect_val {
                    expect_val = false;
                    continue;
                }
                if a == "--" {
                    dash_dash_idx = Some(i);
                    break;
                }
                if a.starts_with('-') {
                    let fname = flag_name_of(a);
                    if SHORTLOG_REV_SELECTOR_FLAGS.contains(&fname) {
                        has_rev = true;
                    } else if !a.contains('=') && SHORTLOG_VALUE_FLAGS.contains(&fname) {
                        expect_val = true;
                    }
                    continue;
                }
                has_rev = true;
            }
            let mut inner = rest.to_vec();
            if !has_rev {
                if let Some(idx) = dash_dash_idx {
                    inner.insert(idx, "HEAD".to_string());
                } else {
                    inner.push("HEAD".to_string());
                }
            }
            let mut v = vec!["--no-ext-diff".to_string(), "--no-textconv".to_string()];
            v.extend(inner);
            v
        }
        _ => rest.to_vec(),
    };

    let mut out: Vec<String> = crate::utils::fs_utils::HARDENED_GIT_CONFIG_ARGS
        .iter()
        .chain(std::iter::once(&"--no-pager"))
        .map(|s| (*s).to_string())
        .collect();
    if let Some(sc) = subcmd {
        out.push(sc.to_string());
    }
    out.append(&mut sub_args);
    out
}

pub(crate) async fn run_git_query(
    pattern: &str,
    search_root: &Path,
    budget: &QueryBudgetContext,
) -> Result<String, String> {
    let git_args = validate_readonly_git_args(pattern)?;
    let exec_args = harden_git_exec_args(&git_args);
    let remaining_ms = budget.remaining_ms();
    if remaining_ms == 0 {
        return Err("git query timed out".to_string());
    }
    let opts = ExecOptions {
        cwd: Some(search_root.to_path_buf()),
        timeout_ms: Some(remaining_ms.clamp(250, 10_000)),
        max_output_bytes: Some(512 * 1024),
        env: Some(non_interactive_git_env()),
        cancel: None,
    };
    let res = exec_binary_async("git", &exec_args, &opts).await;
    if let Some(err) = res.error {
        return Err(format!("git execution error: {err}"));
    }
    if res.timed_out {
        return Err("git query timed out".to_string());
    }
    if res.exit_code != Some(0) {
        if git_args.get(1).is_some_and(|s| s == "grep")
            && res.exit_code == Some(1)
            && js_trim(&res.stderr).is_empty()
            && js_trim(&res.stdout).is_empty()
        {
            return Ok("(no matches)".to_string());
        }
        let msg = if res.stderr.is_empty() {
            js_trim(&res.stdout)
        } else {
            js_trim(&res.stderr)
        };
        if !msg.is_empty() {
            return Err(msg.to_string());
        }
        let code_str = res
            .exit_code
            .map_or_else(|| "null".to_string(), |c| c.to_string());
        return Err(format!("git exited with code {code_str}"));
    }

    let out = res.stdout.trim_end_matches(is_js_whitespace);
    if out.is_empty() {
        Ok("(empty output)".to_string())
    } else {
        Ok(out.to_string())
    }
}

//! Windows shell routing, PowerShell detection/wrapping, quoting, and `.cmd` batch
//! generation (port of the Windows execution helpers in `src/utils/exec-utils.ts`).

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use regex::Regex;
use tempfile::Builder as TempFileBuilder;

use crate::utils::exec_utils::decode::get_windows_system32_binary;
use crate::utils::exec_utils::spawn::{
    ShellMode, aborted_result, exec_binary_async, get_env_path_key_and_value,
    resolve_windows_comspec, spawn_and_collect,
};
use crate::utils::exec_utils::{ExecOptions, ExecResult};

/// Hint emitted when a command times out and looks like a watch/dev-server process.
pub const WATCH_MODE_TIMEOUT_HINT: &str =
    "Hint: command looks like a watch/dev-server process; pass --run or a non-watch command.";

/// Hint emitted when a Windows `cmd.exe` command fails with single-quoted shell metacharacters.
pub const WINDOWS_CMD_SINGLE_QUOTE_HINT: &str = "Hint: cmd.exe treats single quotes (') as literal characters, so unescaped <, >, |, &, or {} inside '...' can fail; use double quotes, PowerShell syntax, or a temporary script file.";

/// Safe ceiling below Windows `CreateProcess`'s 32,767-char command-line limit.
pub const MAX_PS_ENCODED_COMMAND_CHARS: usize = 28_000;

const PS_UTF8_PREFIX: &str = "try { [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false) } catch {}; $OutputEncoding = [System.Text.UTF8Encoding]::new($false);";

const PS_FAIL_FAST_STMT_CHECK: &str = "$__agyOk = $?; $__agyCode = $LASTEXITCODE; if ($__agyCode -and $__agyCode -ne 0) { exit $__agyCode }; if (-not $__agyOk) { exit 1 }; $global:LASTEXITCODE = $null";

const DEFAULT_WINDOWS_PATHEXT: &[&str] = &[".COM", ".EXE", ".BAT", ".CMD"];

/// Preferred Windows PowerShell binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsPowerShellBin {
    Pwsh,
    PowerShellExe,
}

impl WindowsPowerShellBin {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pwsh => "pwsh",
            Self::PowerShellExe => "powershell.exe",
        }
    }
}

/// Optional filesystem context used when resolving Windows command paths and shims.
#[derive(Debug, Clone, Default)]
pub struct WindowsCommandResolutionOptions {
    pub cwd: Option<PathBuf>,
    pub env: Option<HashMap<String, String>>,
    pub is_windows: Option<bool>,
}

/// Execution plan chosen by [`plan_windows_shell_route`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowsShellRoute {
    ExplicitPsSingle {
        requested_bin: WindowsPowerShellBin,
        script: String,
        effective_command: String,
    },
    ExplicitPsMultiline {
        requested_bin: WindowsPowerShellBin,
        bin: String,
        flags: Vec<String>,
        script: String,
    },
    ExplicitPsMultilineError {
        error: String,
    },
    PowerShell {
        command: String,
        is_multiline: bool,
    },
    DirectSingle {
        bin: String,
        args: Vec<String>,
    },
    DirectMultiline {
        bin: String,
        args: Vec<String>,
    },
    DirectMultilineError {
        error: String,
    },
    CmdMultilineBatch {
        command: String,
    },
    CmdSingle {
        command: String,
    },
}

/// Extracted standalone single-line explicit `pwsh`/`powershell -Command` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplicitWindowsPowerShellInvocation {
    pub requested_bin: WindowsPowerShellBin,
    pub script: String,
}

/// Parsed explicit multiline `pwsh`/`powershell -Command` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedExplicitPowerShell {
    pub bin: String,
    pub flags: Vec<String>,
    pub script: String,
}

// --- Static regexes (plain `regex` crate only; zero lookarounds) ---

static PS_DOUBLE_QUOTABLE_VAR_INNER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\$env:[A-Za-z_][A-Za-z0-9_]*|\$(?:LASTEXITCODE|PSVersionTable|PSScriptRoot|PROFILE)\b)").ok()
});
static PS_UNQUOTED_AUTO_VAR_INNER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\$(?:HOME|PWD|null|true|false|_)\b").ok());
static PS_UNQUOTED_OTHER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?im)\$\([^)]|@\(|(?:^|[;\r\n])\s*\$[A-Za-z_][A-Za-z0-9_]*\s*=").ok()
});
static PS_CMDLET_INNER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[;|&({\r\n]\s*)(?:Get|Set|New|Remove|Test|Select|Where|ForEach|Sort|Group|Measure|Compare|ConvertTo|ConvertFrom|Export|Import|Invoke|Start|Stop|Restart|Wait|Read|Write|Out|Format|Resolve|Join|Split|Copy|Move|Rename|Clear|Add|Push|Pop|Enable|Disable)-[A-Z][A-Za-z0-9]*\b",
    )
    .ok()
});
static CMD_ENV_VAR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"%[A-Za-z_][A-Za-z0-9_()]*%").ok());
static CMD_BATCH_ENV_VAR_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^%(?:[A-Za-z_][A-Za-z0-9_]*|(?:Common)?ProgramFiles\(x86\))%").ok()
});
static CMD_UNQUOTED_MAIN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|[;&|(\r\n])\s*@?(?:set\s+(?:/[ap]\s+|[A-Za-z_][A-Za-z0-9_]*=)|::|(?:cd|chdir)\s+/d\b|if\s+(?:/i\s+(?:not\s+)?|(?:not\s+)?(?:errorlevel\s+\d|exist\s|defined\s|cmdextversion\s+\d|[^(\r\n;&|]*==))|for\s+(?:/[dflr]\b|%%?[A-Za-z]\s+in\b))",
    )
    .ok()
});
static CMD_UNQUOTED_KW_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[;&|(\r\n])\s*@?(?:setlocal|endlocal|rem|call|goto)\b").ok()
});
static CMD_NUL_REDIR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(?:>>?|<)\s*nul").ok());
static CMD_QUOTED_SET_AT_POS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"(?i)^@?set[ \t]+(?:/[ap][ \t]+)?"[A-Za-z_][A-Za-z0-9_]*="#).ok()
});
static EXPLICIT_PS_INVOCATION_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?i)^\s*["']?(?:pwsh|powershell)(?:\.exe)?["']?(?:\s|$)"#).ok());
static PS_NON_INVOCATION_TAIL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:[|;&+}=),*?]|(?:[1-6*])?>|-(?:c|i)?(?:eq|ne|gt|ge|lt|le|like|notlike|match|notmatch|replace|split|join|in|notin|contains|notcontains|is|isnot|as|and|or|xor|shl|shr|band|bor|bxor)\b|-f\b|$)",
    )
    .ok()
});
static PS_WRAPPER_BIN_HEAD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"(?i)^(?:"(?:pwsh|powershell)(?:\.exe)?"|'(?:pwsh|powershell)(?:\.exe)?'|(?:pwsh|powershell)(?:\.exe)?)"#).ok()
});
static UNWRAP_FORBIDDEN_META_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"[|;&><`$(){}@%!^*\r\n'#,?\[\]~\x00-\x08\x0b\x0c\x0e-\x1f\u{0085}\u{00a0}\u{2013}-\u{2015}\u{2018}-\u{201f}\u{2028}\u{2029}\u{3000}]").ok()
});
static BACKSLASH_QUOTE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r#"\\+""#).ok());
static SAFE_FIRST_TOK_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_+.-]+$").ok());
static PS_NEXT_BLOCK_CONT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*(?:[{}|]|else\b|elseif\b|catch\b|finally\b)").ok());
static DIRECT_INLINE_PYTHON_BIN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:python(?:\d+(?:\.\d+)?)?|py)$").ok());
static REM_LINE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^@?rem(?:\s|$)").ok());
static CMD_FOR_IN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^@?for\b.*\bin$").ok());
static CMD_ELSE_DO_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[\s)])(?:else|do)$").ok());
static CMD_IF_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:else\s+)?@?if\b").ok());
static CMD_LABEL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^:[A-Za-z0-9_.-]+$").ok());

static UNWRAP_SAFE_BINS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "git",
        "rg",
        "node",
        "npm",
        "npx",
        "pnpm",
        "yarn",
        "bun",
        "deno",
        "python",
        "python3",
        "py",
        "pip",
        "pip3",
        "pytest",
        "uv",
        "ruff",
        "mypy",
        "flake8",
        "black",
        "go",
        "cargo",
        "rustc",
        "rustup",
        "java",
        "javac",
        "mvn",
        "gradle",
        "tsc",
        "tsx",
        "eslint",
        "prettier",
        "vitest",
        "jest",
        "biome",
        "dotnet",
        "cmake",
        "make",
        "ninja",
        "gcc",
        "g++",
        "clang",
        "gh",
        "docker",
        "kubectl",
        "terraform",
        "agy",
    ]
    .into_iter()
    .collect()
});

static CMD_BUILTINS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "assoc", "break", "call", "cd", "chdir", "cls", "color", "copy", "date", "del", "dir",
        "echo", "endlocal", "erase", "exit", "for", "ftype", "goto", "if", "md", "mkdir", "mklink",
        "move", "path", "pause", "popd", "prompt", "pushd", "rd", "rem", "ren", "rename", "rmdir",
        "set", "setlocal", "shift", "start", "time", "title", "type", "ver", "verify", "vol",
    ]
    .into_iter()
    .collect()
});

static WINDOWS_BATCH_SHIMS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "npm",
        "npx",
        "pnpm",
        "pnpx",
        "yarn",
        "yarnpkg",
        "corepack",
        "tsc",
        "tsx",
        "eslint",
        "prettier",
        "vitest",
        "jest",
        "biome",
        "next",
        "vite",
        "astro",
        "nuxt",
        "ng",
        "nx",
        "turbo",
        "playwright",
        "cypress",
    ]
    .into_iter()
    .collect()
});

#[derive(Debug, Default)]
struct WindowsShellCache {
    path_key: String,
    preferred_probed: bool,
    preferred: Option<WindowsPowerShellBin>,
    preferred_exec_path: Option<String>,
    legacy_probed: bool,
    legacy_exec_path: Option<String>,
}

static WINDOWS_SHELL_CACHE: LazyLock<Mutex<WindowsShellCache>> =
    LazyLock::new(|| Mutex::new(WindowsShellCache::default()));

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

fn matches_cmd_env_var(s: &str) -> bool {
    CMD_ENV_VAR_RE.as_ref().is_some_and(|r| r.is_match(s))
}

fn matches_cmd_unquoted_syntax(s: &str) -> bool {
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

fn match_ps_wrapper_bin(trimmed: &str) -> Option<&str> {
    let re = PS_WRAPPER_BIN_HEAD_RE.as_ref()?;
    let m = re.find(trimmed)?;
    let rest = trimmed.get(m.end()..)?;
    if rest.chars().next().is_some_and(char::is_whitespace) {
        Some(m.as_str())
    } else {
        None
    }
}

fn is_ps_line_continuation_tail(trimmed_code: &str) -> bool {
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

fn win_basename(p: &str) -> &str {
    p.rsplit(['\\', '/']).next().unwrap_or(p)
}

fn has_ascii_ext(s: &str, exts: &[&str]) -> bool {
    let lower = s.to_ascii_lowercase();
    exts.iter().any(|e| lower.ends_with(e))
}

fn is_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b.first().is_some_and(u8::is_ascii_alphabetic) && b.get(1) == Some(&b':')
}

fn is_ps_flag_prefix(flag: &str, canonical_lower: &str, min_len: usize) -> bool {
    let lower = flag.to_ascii_lowercase();
    lower.len() >= min_len && canonical_lower.starts_with(&lower)
}

fn is_no_logo_flag(flag: &str) -> bool {
    is_ps_flag_prefix(flag, "-nologo", 4)
}

fn is_no_profile_flag(flag: &str) -> bool {
    is_ps_flag_prefix(flag, "-noprofile", 4)
}

fn is_non_interactive_flag(flag: &str) -> bool {
    is_ps_flag_prefix(flag, "-noninteractive", 5)
}

fn is_benign_ps_flag(flag: &str) -> bool {
    is_no_logo_flag(flag) || is_no_profile_flag(flag) || is_non_interactive_flag(flag)
}

fn is_execution_policy_flag(flag: &str) -> bool {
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

fn has_safe_balanced_double_quotes(text: &str) -> bool {
    if BACKSLASH_QUOTE_RE
        .as_ref()
        .is_some_and(|r| r.is_match(text))
    {
        return false;
    }
    text.bytes().filter(|&b| b == b'"').count() % 2 == 0
}

fn take_first_non_ws(s: &str) -> Option<&str> {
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

fn has_single_quote_after(chars: &[char], start: usize) -> bool {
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

fn strip_quoted_spans(command: &str, strip_double_quotes: bool) -> String {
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

fn is_cmd_comment_prefix(s: &str) -> bool {
    s.starts_with("::") || REM_LINE_RE.as_ref().is_some_and(|r| r.is_match(s))
}

fn advance_cmd_line_quote_state(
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

fn is_explicit_ps_line(line: &str) -> bool {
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

fn parse_explicit_multiline_powershell(command: &str) -> Option<ParsedExplicitPowerShell> {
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

fn resolve_windows_command_path_sync(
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

fn parse_direct_multiline_command(
    command: &str,
    options: Option<&WindowsCommandResolutionOptions>,
) -> Option<(String, Vec<String>)> {
    let parsed = tokenize_direct_windows_command(command, options, false, false)?;
    Some((parsed.bin, parsed.args))
}

fn parse_direct_windows_inline_script_command(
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

/// Classifies how a Windows shell command should be executed.
#[must_use]
pub fn plan_windows_shell_route(command: &str) -> WindowsShellRoute {
    plan_windows_shell_route_with_options(command, None)
}

/// Classifies how a Windows shell command should be executed with optional resolution context.
#[must_use]
pub fn plan_windows_shell_route_with_options(
    command: &str,
    options: Option<&WindowsCommandResolutionOptions>,
) -> WindowsShellRoute {
    let effective = unwrap_trivial_windows_powershell_command(command)
        .trim()
        .to_owned();
    let is_multiline = has_embedded_newline(&effective);

    if !is_multiline
        && let Some(explicit) = extract_explicit_windows_powershell_invocation(&effective)
    {
        return WindowsShellRoute::ExplicitPsSingle {
            requested_bin: explicit.requested_bin,
            script: explicit.script,
            effective_command: effective,
        };
    }

    if is_multiline && is_explicit_ps_line(&effective) {
        if let Some(parsed) = parse_explicit_multiline_powershell(&effective) {
            let requested_bin = if parsed.bin.to_ascii_lowercase().starts_with("pwsh") {
                WindowsPowerShellBin::Pwsh
            } else {
                WindowsPowerShellBin::PowerShellExe
            };
            return WindowsShellRoute::ExplicitPsMultiline {
                requested_bin,
                bin: parsed.bin,
                flags: parsed.flags,
                script: parsed.script,
            };
        }
        if has_newline_inside_quotes(&effective) {
            return WindowsShellRoute::ExplicitPsMultilineError {
                error: "Multiline explicit PowerShell invocation with outer shell chaining is not supported on Windows; pass the PowerShell script directly without wrapping it in `pwsh -Command`.".to_owned(),
            };
        }
    }

    if needs_powershell_on_windows(&effective) {
        return WindowsShellRoute::PowerShell {
            command: effective,
            is_multiline,
        };
    }

    if is_multiline {
        if has_newline_inside_quotes(&effective) {
            if let Some((bin, args)) = parse_direct_multiline_command(&effective, options) {
                return WindowsShellRoute::DirectMultiline { bin, args };
            }
            return WindowsShellRoute::DirectMultilineError {
                error: "Multiline quoted arguments combined with shell operators are not supported by cmd.exe on Windows; use a script file or PowerShell syntax.".to_owned(),
            };
        }
        return WindowsShellRoute::CmdMultilineBatch { command: effective };
    }

    if let Some((bin, args)) = parse_direct_windows_inline_script_command(&effective, options) {
        return WindowsShellRoute::DirectSingle { bin, args };
    }

    WindowsShellRoute::CmdSingle { command: effective }
}

/// Emits a diagnostic hint when a Windows `cmd.exe` command exits non-zero and contains
/// balanced `'...'` spans holding `<`, `>`, `|`, `&`, or `{}`.
#[must_use]
pub fn detect_windows_cmd_single_quote_hint(
    command: &str,
    exit_code: Option<i32>,
    options: Option<&WindowsCommandResolutionOptions>,
) -> Option<&'static str> {
    let is_windows = options.and_then(|o| o.is_windows).unwrap_or(cfg!(windows));
    if !is_windows || matches!(exit_code, None | Some(0)) {
        return None;
    }
    let route = plan_windows_shell_route_with_options(command, options);
    let target = match &route {
        WindowsShellRoute::CmdSingle { command }
        | WindowsShellRoute::CmdMultilineBatch { command } => command.as_str(),
        _ => return None,
    };
    let chars: Vec<char> = target.chars().collect();
    let mut in_dq = false;
    let mut i = 0;
    while let Some(&ch) = chars.get(i) {
        if ch == '"' {
            in_dq = !in_dq;
            i += 1;
            continue;
        }
        if !in_dq && ch == '\'' {
            let prev = if i > 0 {
                chars.get(i - 1).copied()
            } else {
                None
            };
            let prev_ok = prev.is_none_or(|p| !p.is_alphanumeric() && p != '_');
            if prev_ok
                && let Some(rel_close) = chars
                    .get(i + 1..)
                    .and_then(|s| s.iter().position(|&c| c == '\''))
            {
                let span = chars.get(i + 1..i + 1 + rel_close).unwrap_or(&[]);
                if span
                    .iter()
                    .any(|c| matches!(c, '<' | '>' | '|' | '&' | '{' | '}'))
                {
                    return Some(WINDOWS_CMD_SINGLE_QUOTE_HINT);
                }
                i += rel_close + 2;
                continue;
            }
        }
        i += 1;
    }
    None
}

struct ProbeShellOutcome {
    path: Option<String>,
    timed_out: bool,
    cancelled: bool,
}

fn is_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

fn cache_path_key_for_env(env: Option<&HashMap<String, String>>) -> String {
    match env {
        Some(map) => get_env_path_key_and_value(map, true).1,
        None => std::env::var("PATH").unwrap_or_default(),
    }
}

async fn probe_shell_exec_path(
    bin: WindowsPowerShellBin,
    env: Option<&HashMap<String, String>>,
    cancel: Option<&Arc<AtomicBool>>,
) -> ProbeShellOutcome {
    if is_cancelled(cancel) {
        return ProbeShellOutcome {
            path: None,
            timed_out: false,
            cancelled: true,
        };
    }
    let (where_bin, cwd) = get_windows_system32_binary("where.exe");
    let exe_query = if bin.as_str().to_ascii_lowercase().ends_with(".exe") {
        bin.as_str().to_owned()
    } else {
        format!("{}.exe", bin.as_str())
    };
    let opts = ExecOptions {
        cwd: Some(cwd.clone()),
        timeout_ms: Some(2000),
        max_output_bytes: Some(4096),
        env: env.cloned(),
        cancel: cancel.cloned(),
    };
    let where_res = exec_binary_async(
        &where_bin.to_string_lossy(),
        std::slice::from_ref(&exe_query),
        &opts,
    )
    .await;
    if is_cancelled(cancel) {
        return ProbeShellOutcome {
            path: None,
            timed_out: false,
            cancelled: true,
        };
    }
    if where_res.error.is_none() && !where_res.timed_out {
        if where_res.exit_code != Some(0) {
            return ProbeShellOutcome {
                path: None,
                timed_out: false,
                cancelled: false,
            };
        }
        let found = where_res
            .stdout
            .lines()
            .map(str::trim)
            .find(|l| has_ascii_ext(l, &[".exe"]))
            .map(ToOwned::to_owned);
        return ProbeShellOutcome {
            path: found,
            timed_out: false,
            cancelled: false,
        };
    }
    if is_cancelled(cancel) {
        return ProbeShellOutcome {
            path: None,
            timed_out: false,
            cancelled: true,
        };
    }
    let probe_opts = ExecOptions {
        timeout_ms: Some(3000),
        ..opts
    };
    let args = vec![
        "-NoLogo".to_owned(),
        "-NoProfile".to_owned(),
        "-NonInteractive".to_owned(),
        "-Command".to_owned(),
        "exit 0".to_owned(),
    ];
    let res = exec_binary_async(&exe_query, &args, &probe_opts).await;
    if is_cancelled(cancel) {
        return ProbeShellOutcome {
            path: None,
            timed_out: false,
            cancelled: true,
        };
    }
    if res.error.is_none() && !res.timed_out && res.exit_code == Some(0) {
        ProbeShellOutcome {
            path: Some(exe_query),
            timed_out: false,
            cancelled: false,
        }
    } else {
        ProbeShellOutcome {
            path: None,
            timed_out: where_res.timed_out || res.timed_out,
            cancelled: false,
        }
    }
}

async fn resolve_windows_powershell_with_env(
    env: Option<&HashMap<String, String>>,
    cancel: Option<&Arc<AtomicBool>>,
) -> (Option<WindowsPowerShellBin>, Option<String>, bool) {
    let path_key = cache_path_key_for_env(env);
    if let Ok(guard) = WINDOWS_SHELL_CACHE.lock()
        && guard.path_key == path_key
        && guard.preferred_probed
    {
        return (guard.preferred, guard.preferred_exec_path.clone(), false);
    }
    let pwsh = probe_shell_exec_path(WindowsPowerShellBin::Pwsh, env, cancel).await;
    if pwsh.cancelled || is_cancelled(cancel) {
        return (None, None, true);
    }
    if let Some(path) = pwsh.path {
        if let Ok(mut guard) = WINDOWS_SHELL_CACHE.lock() {
            if guard.path_key != path_key {
                *guard = WindowsShellCache {
                    path_key,
                    ..WindowsShellCache::default()
                };
            }
            guard.preferred_probed = true;
            guard.preferred = Some(WindowsPowerShellBin::Pwsh);
            guard.preferred_exec_path = Some(path.clone());
        }
        return (Some(WindowsPowerShellBin::Pwsh), Some(path), false);
    }
    let legacy = probe_shell_exec_path(WindowsPowerShellBin::PowerShellExe, env, cancel).await;
    if legacy.cancelled || is_cancelled(cancel) {
        return (None, None, true);
    }
    let preferred = legacy
        .path
        .as_ref()
        .map(|_| WindowsPowerShellBin::PowerShellExe);
    if let Ok(mut guard) = WINDOWS_SHELL_CACHE.lock() {
        if guard.path_key != path_key {
            *guard = WindowsShellCache {
                path_key,
                ..WindowsShellCache::default()
            };
        }
        if !legacy.timed_out {
            guard.legacy_probed = true;
            guard.legacy_exec_path.clone_from(&legacy.path);
        }
        if !pwsh.timed_out && !legacy.timed_out {
            guard.preferred_probed = true;
            guard.preferred = preferred;
            guard.preferred_exec_path.clone_from(&legacy.path);
        }
    }
    (preferred, legacy.path, false)
}

async fn resolve_explicit_windows_powershell_exec_path_with_env(
    requested: WindowsPowerShellBin,
    env: Option<&HashMap<String, String>>,
    cancel: Option<&Arc<AtomicBool>>,
) -> (Option<String>, bool) {
    let path_key = cache_path_key_for_env(env);
    let (preferred, pref_path, cancelled) = resolve_windows_powershell_with_env(env, cancel).await;
    if cancelled {
        return (None, true);
    }
    if requested == WindowsPowerShellBin::Pwsh {
        return (
            if preferred == Some(WindowsPowerShellBin::Pwsh) {
                Some(pref_path.unwrap_or_else(|| "pwsh".to_owned()))
            } else {
                None
            },
            false,
        );
    }
    if preferred == Some(WindowsPowerShellBin::PowerShellExe) && pref_path.is_some() {
        return (pref_path, false);
    }
    if let Ok(guard) = WINDOWS_SHELL_CACHE.lock()
        && guard.path_key == path_key
        && guard.legacy_probed
    {
        return (guard.legacy_exec_path.clone(), false);
    }
    if is_cancelled(cancel) {
        return (None, true);
    }
    let resolved = probe_shell_exec_path(WindowsPowerShellBin::PowerShellExe, env, cancel).await;
    if resolved.cancelled || is_cancelled(cancel) {
        return (None, true);
    }
    if !resolved.timed_out
        && let Ok(mut guard) = WINDOWS_SHELL_CACHE.lock()
    {
        if guard.path_key != path_key {
            *guard = WindowsShellCache {
                path_key,
                ..WindowsShellCache::default()
            };
        }
        guard.legacy_probed = true;
        guard.legacy_exec_path.clone_from(&resolved.path);
    }
    (resolved.path, false)
}

/// Resolves and caches the preferred Windows PowerShell executable (`pwsh` then `powershell.exe`).
pub async fn resolve_windows_powershell() -> (Option<WindowsPowerShellBin>, Option<String>) {
    let (bin, path, _) = resolve_windows_powershell_with_env(None, None).await;
    (bin, path)
}

/// Resolves and caches the executable path for an explicit PowerShell binary request.
pub async fn resolve_explicit_windows_powershell_exec_path(
    requested: WindowsPowerShellBin,
) -> Option<String> {
    resolve_explicit_windows_powershell_exec_path_with_env(requested, None, None)
        .await
        .0
}

/// Runs a PowerShell script directly (`-Command`, `-EncodedCommand`, or temp UTF-8 BOM `.ps1`).
#[cfg(windows)]
pub(crate) async fn run_powershell_script(
    ps_executable: &str,
    extra_flags: &[String],
    full_script: &str,
    use_encoded: bool,
    opts: &ExecOptions,
) -> ExecResult {
    if opts
        .cancel
        .as_ref()
        .is_some_and(|c| c.load(Ordering::Relaxed))
    {
        return aborted_result();
    }
    let mut base_flags = merge_windows_powershell_flags(extra_flags);
    if !use_encoded {
        base_flags.push("-Command".to_owned());
        base_flags.push(full_script.to_owned());
        return spawn_and_collect(ps_executable, &base_flags, ShellMode::None, opts).await;
    }
    let encoded = encode_powershell_command(full_script);
    if encoded.len() <= MAX_PS_ENCODED_COMMAND_CHARS {
        base_flags.push("-EncodedCommand".to_owned());
        base_flags.push(encoded);
        return spawn_and_collect(ps_executable, &base_flags, ShellMode::None, opts).await;
    }

    let start = Instant::now();
    let temp_res = TempFileBuilder::new()
        .prefix("agy-fast-ps-")
        .suffix(".ps1")
        .tempfile()
        .and_then(|mut f| {
            let content = format!("\u{feff}{full_script}\r\n");
            f.write_all(content.as_bytes())?;
            Ok(f.into_temp_path())
        });
    let temp_path = match temp_res {
        Ok(tp) => tp,
        Err(err) => {
            let msg = format!("Failed to write temporary PowerShell script: {err}");
            return ExecResult {
                exit_code: Some(1),
                duration_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                stderr: msg.clone(),
                error: Some(msg),
                ..ExecResult::default()
            };
        }
    };
    if !base_flags.iter().any(|f| is_execution_policy_flag(f)) {
        base_flags.push("-ExecutionPolicy".to_owned());
        base_flags.push("Bypass".to_owned());
    }
    base_flags.push("-File".to_owned());
    base_flags.push(temp_path.to_string_lossy().into_owned());
    spawn_and_collect(ps_executable, &base_flags, ShellMode::None, opts).await
}

/// Runs a non-PowerShell multiline command via a fail-fast temporary `.cmd` batch file.
pub async fn run_windows_multiline_cmd_batch(command: &str, opts: &ExecOptions) -> ExecResult {
    if opts
        .cancel
        .as_ref()
        .is_some_and(|c| c.load(Ordering::Relaxed))
    {
        return aborted_result();
    }
    let start = Instant::now();
    let res_opts = WindowsCommandResolutionOptions {
        cwd: opts.cwd.clone(),
        env: opts.env.clone(),
        is_windows: Some(cfg!(windows)),
    };
    let script = build_windows_cmd_batch_script(command, Some(&res_opts));
    let temp_res = TempFileBuilder::new()
        .prefix("agy-fast-cmd-")
        .suffix(".cmd")
        .tempfile()
        .and_then(|mut f| {
            f.write_all(script.as_bytes())?;
            Ok(f.into_temp_path())
        });
    let temp_path = match temp_res {
        Ok(tp) => tp,
        Err(err) => {
            let msg = format!("Failed to write temporary Windows cmd script: {err}");
            return ExecResult {
                exit_code: Some(1),
                duration_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                stderr: msg.clone(),
                error: Some(msg),
                ..ExecResult::default()
            };
        }
    };
    let cmd_exe = resolve_windows_comspec(opts.env.as_ref());
    let args = vec![
        "/d".to_owned(),
        "/c".to_owned(),
        temp_path.to_string_lossy().into_owned(),
    ];
    spawn_and_collect(&cmd_exe, &args, ShellMode::None, opts).await
}

#[cfg(windows)]
pub(crate) async fn run_windows_shell_command(command: &str, opts: &ExecOptions) -> ExecResult {
    let res_opts = WindowsCommandResolutionOptions {
        cwd: opts.cwd.clone(),
        env: opts.env.clone(),
        is_windows: Some(true),
    };
    let route = plan_windows_shell_route_with_options(command, Some(&res_opts));
    match route {
        WindowsShellRoute::ExplicitPsSingle {
            requested_bin,
            script,
            effective_command,
        } => {
            let (exec_path, cancelled) = resolve_explicit_windows_powershell_exec_path_with_env(
                requested_bin,
                opts.env.as_ref(),
                opts.cancel.as_ref(),
            )
            .await;
            if cancelled {
                return aborted_result();
            }
            if let Some(exec_path) = exec_path {
                let utf8_cmd = build_powershell_utf8_command(&script);
                run_powershell_script(&exec_path, &[], &utf8_cmd, false, opts).await
            } else {
                spawn_and_collect(&effective_command, &[], ShellMode::WindowsCmd, opts).await
            }
        }
        WindowsShellRoute::ExplicitPsMultiline {
            requested_bin,
            bin,
            flags,
            script,
        } => {
            let (exec_path, cancelled) = resolve_explicit_windows_powershell_exec_path_with_env(
                requested_bin,
                opts.env.as_ref(),
                opts.cancel.as_ref(),
            )
            .await;
            if cancelled {
                return aborted_result();
            }
            let exec_path = exec_path.unwrap_or(bin);
            let body = build_powershell_utf8_command(&script);
            run_powershell_script(&exec_path, &flags, &body, true, opts).await
        }
        WindowsShellRoute::ExplicitPsMultilineError { error }
        | WindowsShellRoute::DirectMultilineError { error } => ExecResult {
            error: Some(error),
            ..ExecResult::default()
        },
        WindowsShellRoute::PowerShell {
            command: ps_cmd,
            is_multiline,
        } => {
            let (ps_bin, pref_path, cancelled) =
                resolve_windows_powershell_with_env(opts.env.as_ref(), opts.cancel.as_ref()).await;
            if cancelled
                || opts
                    .cancel
                    .as_ref()
                    .is_some_and(|c| c.load(Ordering::Relaxed))
            {
                return aborted_result();
            }
            if let Some(bin) = ps_bin {
                let exec_path = pref_path.unwrap_or_else(|| bin.as_str().to_owned());
                let utf8_cmd = build_powershell_utf8_command(&ps_cmd);
                run_powershell_script(&exec_path, &[], &utf8_cmd, is_multiline, opts).await
            } else if is_multiline {
                ExecResult {
                    error: Some("Multiline PowerShell command requires pwsh or powershell.exe on Windows, which was not found.".to_owned()),
                    ..ExecResult::default()
                }
            } else {
                spawn_and_collect(&ps_cmd, &[], ShellMode::WindowsCmd, opts).await
            }
        }
        WindowsShellRoute::DirectSingle { bin, args }
        | WindowsShellRoute::DirectMultiline { bin, args } => {
            spawn_and_collect(&bin, &args, ShellMode::None, opts).await
        }
        WindowsShellRoute::CmdMultilineBatch { command: cmd } => {
            run_windows_multiline_cmd_batch(&cmd, opts).await
        }
        WindowsShellRoute::CmdSingle { command: cmd } => {
            spawn_and_collect(&cmd, &[], ShellMode::WindowsCmd, opts).await
        }
    }
}

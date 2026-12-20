//! Windows shell routing, PowerShell detection/wrapping, quoting, and `.cmd` batch
//! generation (port of the Windows execution helpers in `src/utils/exec-utils.ts`).

mod cmd_batch;
mod ps_format;
mod ps_parse;
mod runtime;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;

pub use cmd_batch::{build_windows_cmd_batch_script, is_windows_batch_shim_command};
use cmd_batch::{parse_direct_multiline_command, parse_direct_windows_inline_script_command};
use ps_format::parse_explicit_multiline_powershell;
pub use ps_format::{
    build_powershell_utf8_command, encode_powershell_command, format_powershell_command,
    has_newline_inside_quotes, wrap_multiline_powershell_fail_fast,
};
use ps_parse::is_explicit_ps_line;
pub use ps_parse::{
    extract_explicit_windows_powershell_invocation, has_embedded_newline,
    merge_windows_powershell_flags, needs_powershell_on_windows,
    unwrap_trivial_windows_powershell_command,
};
pub use runtime::{
    resolve_explicit_windows_powershell_exec_path, resolve_windows_powershell,
    run_windows_multiline_cmd_batch,
};
#[cfg(windows)]
pub(crate) use runtime::{run_powershell_script, run_windows_shell_command};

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

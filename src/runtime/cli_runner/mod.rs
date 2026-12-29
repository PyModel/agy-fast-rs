//! Port of `src/cli-runner.ts` — direct `--cli` mode runner for Swarm workers,
//! scripts, and non-MCP environments.

use std::io::IsTerminal;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::io::AsyncReadExt;

use crate::utils::fs_utils::detect_utf16_bom;
use crate::utils::utf16::{is_js_whitespace, js_trim};

mod exec;
mod flags;
mod parse;
mod payload;

pub use exec::run_agy_fast_cli;
pub(crate) use exec::{run_agy_fast_cli_with_meta, try_run_sync_cli_with_meta};

pub(super) const MAX_CLI_STDIN_BYTES: usize = 2 * 1024 * 1024;
const IMPLICIT_STDIN_FIRST_BYTE_TIMEOUT_MS: u64 = 500;

static STDIN_READ_TIMED_OUT: AtomicBool = AtomicBool::new(false);

pub(crate) fn take_stdin_read_timed_out() -> bool {
    STDIN_READ_TIMED_OUT.swap(false, Ordering::AcqRel)
}

static INT_FLAG_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\A-?[0-9]+\z").ok());
static BASE64_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9+/_-]+={0,2}\z").ok());
pub(super) static LINE_RANGE_SUFFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r":[0-9]+(?:-[0-9]+)?(?:\s*,\s*[0-9]+(?:-[0-9]+)?)*\z").ok());

// Anchored prefix matcher for real batch_search [git] failures; excludes arbitrary
// "ERROR: ..." lines so healthy `git log --format=%s` subjects still exit 0.
static GIT_QUERY_ERROR_LINE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"\A## Query [0-9]+ \[git\] [^\n]*\nERROR: (?:Path does not exist:|Query 'pattern' must be |multiline must be |enclosing must be |Invalid |Unsupported |Unterminated quote in git query|Empty git query\.|Git (?:query must start with |subcommand ')|Shell operator '|Flag '|Expected commit ref |Positional (?:branch|tag) argument|Mutating |Remote target '|git (?:query timed out|execution error:|exited with code )|fatal:|error:|usage: git |致命错误：|错误：|用法：git )",
    )
    .ok()
});
static SLICE_VALID_BLOCK_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"\n(?:--- L[0-9]+-L[0-9]+ \((?:of [0-9]+|out of bounds; file has [0-9]+ lines)\) ---|unchanged \(L[0-9]+-L[0-9]+ already read in session\))")
        .ok()
});
static SYMBOLS_VALID_BLOCK_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"\n--- \[[^\]]+\] [^\n]+ (?:L[0-9]+-L[0-9]+ \(of [0-9]+\) ---|---\nunchanged \(L[0-9]+-L[0-9]+ already read in session\))")
        .ok()
});
static OUTLINE_OR_SLICE_ERROR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\A## (?:Outline|Skeleton|Symbols): [^\n]*\nERROR: ").ok());
static SYMBOLS_NOT_FOUND_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\A## Symbols: [^\n]*\n--- Symbol '[^\n]+' NOT FOUND ---").ok());
static SLICE_ERROR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\A## Slice: [^\n]*\nERROR: ").ok());
static GIT_SECTION_HEAD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\A## Query [0-9]+ \[git\] ").ok());
static QUERY_ERROR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\A## Query [0-9]+ \[[^\n]*\nERROR: ").ok());
static CHECKS_FAIL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"\AChecks:\s+[0-9]+/[0-9]+\s+passed,\s+(?:[1-9][0-9]*\s+(?:failed|not run|cancelled|skipped))\b",
    )
    .ok()
});
static VERIFY_FAIL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:\A|\n)Verify \[(?:FAIL|TIMEOUT|ERROR)\b").ok());
static OUTLINE_SLICE_HEADING_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^## (?:Outline|Skeleton|Slice|Symbols|Context Pack): ").ok());
static QUERY_HEADING_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^## Query [0-9]+ \[").ok());

/// Canonical tool identifier for `--cli` subcommands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliCanonicalTool {
    BatchSearch,
    QuickOutline,
    ReadSlices,
    ApplyEdits,
    RunChecks,
}

impl CliCanonicalTool {
    /// Return the canonical `MCP` tool name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BatchSearch => "batch_search",
            Self::QuickOutline => "quick_outline",
            Self::ReadSlices => "read_slices",
            Self::ApplyEdits => "apply_edits",
            Self::RunChecks => "run_checks",
        }
    }
}

/// Resolve a `--cli` subcommand name or alias to its canonical tool.
#[must_use]
pub fn resolve_cli_tool_alias(name: Option<&str>) -> Option<CliCanonicalTool> {
    let raw = js_trim(name?);
    // Telemetry also resolves names from older logs. Canonical names need no allocation.
    let lower;
    let name = if raw.as_bytes().iter().any(u8::is_ascii_uppercase) {
        lower = raw.to_ascii_lowercase();
        lower.as_str()
    } else {
        raw
    };
    match name {
        "search" | "batch_search" => Some(CliCanonicalTool::BatchSearch),
        "outline" | "quick_outline" => Some(CliCanonicalTool::QuickOutline),
        "slice" | "slices" | "read_slices" | "pack" => Some(CliCanonicalTool::ReadSlices),
        "edit" | "apply_edits" => Some(CliCanonicalTool::ApplyEdits),
        "check" | "checks" | "run_checks" => Some(CliCanonicalTool::RunChecks),
        _ => None,
    }
}

pub(crate) fn is_pack_alias(name: &str) -> bool {
    js_trim(name).eq_ignore_ascii_case("pack")
}

pub(crate) fn requests_tool_help(tool: CliCanonicalTool, args: &[String]) -> bool {
    // A help flag can also be query data, for example after `--`.
    args.iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
        && parse::parse_tool_flags(tool, args).is_ok_and(|opts| opts.show_help)
}

pub(crate) struct HookArgMeta<'a> {
    pub(crate) value: &'a str,
    pub(crate) starts_quoted: bool,
    pub(crate) has_unquoted_glob: bool,
    pub(crate) has_unquoted_backslash: bool,
    pub(crate) has_outside_dquote_comma: bool,
    pub(crate) outside_dquote_eq_count: usize,
    pub(crate) split_piece_starts_with_dash: bool,
}

fn is_hook_inline_value_flag(tool: CliCanonicalTool, flag: &str) -> bool {
    flags::is_tool_inline_long_flag(tool, flag)
        && flags::tool_flag_arity(tool, flag) == Some(flags::ToolFlagArity::Value)
}

/// Conservative Hook-mode check on already-literalized CLI arguments: returns `true` if `args`
/// requests help (`-h`/`--help`), contains an unknown, empty-inline (`--flag=`), invalid-bool
/// inline, or dangling flag, contains a tracked `,`/`=` split (unquoted, single-quoted, or
/// space-free double-quoted) producing a `-*` piece outside an unshifted flag-position non-empty
/// single-`=` inline `Value` flag, or mixes any tracked cross-shell arg splitter (unquoted glob,
/// tracked `,`, or tracked `=` outside an unshifted flag-position non-empty single-`=` inline
/// `Value` flag) with `-h`/`--help`.
pub(crate) fn hook_args_could_skip_execution(
    tool: CliCanonicalTool,
    args: &[HookArgMeta<'_>],
) -> bool {
    let has_any_help_token = args.iter().any(|tok| matches!(tok.value, "-h" | "--help"));
    let mut has_ambiguous_split = false;
    let mut after_double_dash = false;
    let mut expecting_value = false;

    for tok in args {
        let arg = tok.value;
        let in_flag_position = !after_double_dash && !expecting_value && !has_ambiguous_split;
        let is_single_inline_value_flag = in_flag_position
            && !tok.starts_quoted
            && !tok.has_unquoted_glob
            && !tok.has_outside_dquote_comma
            && tok.outside_dquote_eq_count == 1
            && arg.split_once('=').is_some_and(|(flag, val)| {
                !val.is_empty() && is_hook_inline_value_flag(tool, flag)
            });
        if tok.has_unquoted_glob
            || tok.has_outside_dquote_comma
            || (tok.outside_dquote_eq_count > 0 && !is_single_inline_value_flag)
        {
            has_ambiguous_split = true;
        }
        if tok.split_piece_starts_with_dash && !is_single_inline_value_flag {
            return true;
        }
        if after_double_dash {
            continue;
        }
        if expecting_value {
            expecting_value = false;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        if matches!(arg, "-h" | "--help") {
            return true;
        }
        if let Some((flag, val)) = arg.split_once('=')
            && flags::is_tool_inline_long_flag(tool, flag)
        {
            if val.is_empty()
                || (flags::tool_flag_arity(tool, flag) == Some(flags::ToolFlagArity::Bool)
                    && !matches!(val, "true" | "false"))
            {
                return true;
            }
            continue;
        }
        match flags::tool_flag_arity(tool, arg) {
            Some(flags::ToolFlagArity::Value) => {
                expecting_value = true;
            }
            None if arg.starts_with('-') => {
                return true;
            }
            Some(flags::ToolFlagArity::Bool) | None => {}
        }
    }

    expecting_value || (has_ambiguous_split && has_any_help_token)
}

/// How a guaranteed `--cli` invocation determines its effective working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HookCliCwdSource {
    /// Uses the process launch directory (no `--cwd`, inline JSON `"cwd"`, or `--file`).
    LaunchDir,
    /// Uses an explicit `--cwd` flag or inline `--json`/`--json-b64` `"cwd"` string.
    Explicit(String),
    /// Uses `--file`/`--from-file` without `--cwd`: the external request file may override
    /// `"cwd"` outside the `PostToolUse` payload.
    InputFile,
    /// Uses an explicit `--cwd` / inline payload token containing an unquoted backslash on Unix,
    /// where POSIX shells unescape `\` instead of preserving it literally.
    Ambiguous,
}

/// Pre-execution result for guaranteed `routing-hook` `--cli` commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HookCliExecCheck {
    Aborts,
    Runs { cwd_source: HookCliCwdSource },
}

pub(super) fn trimmed_non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(js_trim).filter(|s| !s.is_empty())
}

pub(super) fn extract_json_cwd(map: &serde_json::Map<String, Value>) -> Option<&str> {
    trimmed_non_empty(map.get("cwd").and_then(Value::as_str))
}

/// Validates guaranteed-hook CLI arguments (returning [`HookCliExecCheck::Aborts`] if the real
/// `--cli` front-door would exit with help or abort during pure in-memory pre-execution
/// validation) and returns how the command resolves its working directory (`--cwd`, else
/// `--file`/`--from-file` opaque input, else inline `--json`/`--json-b64` `"cwd"`, else launch
/// directory), matching `exec.rs`'s precedence.
pub(crate) fn check_guaranteed_cli_exec(
    tool: CliCanonicalTool,
    invoked_as_pack: bool,
    args: &[String],
    arg_meta: &[HookArgMeta<'_>],
) -> HookCliExecCheck {
    let Ok(opts) = parse::parse_tool_flags(tool, args) else {
        return HookCliExecCheck::Aborts;
    };
    if opts.show_help || opts.cwd.as_deref().is_some_and(|c| js_trim(c).is_empty()) {
        return HookCliExecCheck::Aborts;
    }
    let Ok(json_input) = payload::validate_inline_json_input(tool, &opts) else {
        return HookCliExecCheck::Aborts;
    };
    let arg_has_unix_unquoted_bs = |idx: Option<usize>| -> bool {
        !cfg!(windows)
            && idx
                .and_then(|i| arg_meta.get(i))
                .is_some_and(|meta| meta.has_unquoted_backslash)
    };
    let cli_cwd = trimmed_non_empty(opts.cwd.as_deref()).map(str::to_owned);
    let cli_cwd_ambiguous = cli_cwd.is_some() && arg_has_unix_unquoted_bs(opts.cwd_arg_index);
    let json_cwd = json_input
        .as_ref()
        .and_then(extract_json_cwd)
        .map(str::to_owned);
    let json_cwd_ambiguous = json_cwd.is_some()
        && (arg_has_unix_unquoted_bs(opts.json_arg_index)
            || arg_has_unix_unquoted_bs(opts.json_b64_arg_index));
    if opts.input_file.is_some() {
        let cwd_source = if cli_cwd_ambiguous {
            HookCliCwdSource::Ambiguous
        } else {
            cli_cwd.map_or(HookCliCwdSource::InputFile, HookCliCwdSource::Explicit)
        };
        return HookCliExecCheck::Runs { cwd_source };
    }
    if opts.explicit_stdin {
        // Hook mode rejects pipes and input redirections, so `--stdin` cannot receive a payload.
        return HookCliExecCheck::Aborts;
    }
    if payload::build_tool_payload(tool, invoked_as_pack, opts, json_input).is_err() {
        return HookCliExecCheck::Aborts;
    }
    let cwd_source = if let Some(cwd) = cli_cwd {
        if cli_cwd_ambiguous {
            HookCliCwdSource::Ambiguous
        } else {
            HookCliCwdSource::Explicit(cwd)
        }
    } else if let Some(cwd) = json_cwd {
        if json_cwd_ambiguous {
            HookCliCwdSource::Ambiguous
        } else {
            HookCliCwdSource::Explicit(cwd)
        }
    } else {
        HookCliCwdSource::LaunchDir
    };
    HookCliExecCheck::Runs { cwd_source }
}

pub(super) fn unknown_command_hint(cmd: &str) -> Option<&'static str> {
    match js_trim(cmd).to_ascii_lowercase().as_str() {
        "grep" | "rg" | "ripgrep" => {
            Some("Use 'search' instead (e.g. --cli search --regex \"<pattern>\" --path <dir>).")
        }
        "find" => Some("Use 'search' instead (e.g. --cli search --glob \"*.ts\" --path <dir>)."),
        _ => None,
    }
}

/// Format the exact `--cli` usage text (without trailing newline).
#[must_use]
pub fn format_cli_usage() -> String {
    [
        "agy-fast direct CLI mode (for Swarm workers, scripts, and non-MCP environments)",
        "",
        "Usage:",
        "  agy-fast-mcp --cli <command> [options] [args...]",
        "",
        "Commands (aliases):",
        "  outline | quick_outline <file...> [--skeleton] [--mode outline|skeleton] [--cwd <dir>] [--max-chars <N>]",
        "  slice   | read_slices   <path:start-end | path::sym1,sym2...> [--outline <file>] [--symbol <path::sym>] [--pack <q>] [--path <dir>] [--delta --session <id>] [--cwd <dir>] (positional path:s-e, not --lineRanges; --delta is a no-op in one-shot --cli without --session <id>)",
        "  pack                    <query...> [--path <dir>] [--max-chars <N>] [--delta --session <id>] [--cwd <dir>] (shorthand for read_slices {pack})",
        "  search  | batch_search  [--text <p>] [--regex <p>] [--symbol <id>] [--related <file>] [--bm25 <q>] [--impact <sym|@changed|@staged>] [--glob <p>] [--fuzzy <p>] [--git <cmd>]",
        "                          [--pattern|--query <p>] [--type text|regex|symbol|related|bm25|impact|glob|fuzzy|git]",
        "                          [--path|--paths <dir>] [--file-type <t>] [--glob-filter <g>] [--enclosing] [--dedup] [--group-noisy]",
        "                          [--output-mode content|files_with_matches|count] [--sort-by path|mtime]",
        "                          [--context <0..20>] [--max-results <N>] [-i|--ignore-case] [--multiline]",
        "                          (modifiers before a query scope only to that query; trailing modifiers apply to all; repeat --path to expand across paths, max 20 queries)",
        "  check   | run_checks    <cmd...> [--compact|--full] [--output-mode compact|full] [--fail-fast] [--concurrency <N>] [--timeout <sec>] (defaults to --compact)",
        "  edit    | apply_edits   [--best-effort] [--dry-run] [--diff] [--verify <cmd>]",
        "                          [--verify-timeout <sec>] [--max-verify-chars <N>]",
        "                          --path <file> --old <target> --new <replacement> [--replace-all] [--start-line <N>] [--end-line <N>]",
        "                          | --from-file <edits.json> | --json '<json>' | --json-b64 <base64> | --stdin",
        "                          (e.g. --cli edit --path src/a.ts --old 'v1' --new 'v2')",
        "",
        "JSON input (works for every command using the exact MCP tool schema):",
        "  --json '<json>'         Pass tool arguments JSON object (or shorthand array) inline",
        "  --json-b64 <base64>     Pass Base64-encoded UTF-8 JSON payload inline (safe for Windows/PowerShell quoting)",
        "  --file|--from-file <p>  Read tool arguments JSON from a UTF-8 file",
        "  --stdin                 Read tool arguments JSON from stdin (or pipe/heredoc with no positional args)",
        "  --cwd <dir>             Override working directory (defaults to shell CWD)",
        "  --max-chars <N>         Override output character cap (hard UTF-8 ceiling <= 9600 bytes)",
    ]
    .join("\n")
}

pub(super) fn re_is_match(re: Option<&Regex>, text: &str) -> bool {
    re.is_some_and(|r| r.is_match(text))
}

pub(super) fn parse_int_flag(flag: &str, raw: Option<&str>) -> Result<i64, String> {
    let Some(raw_str) = raw else {
        return Err(format!("Expected integer value after {flag}"));
    };
    let trimmed = js_trim(raw_str);
    if !re_is_match(INT_FLAG_RE.as_ref(), trimmed) {
        return Err(format!("Expected integer value after {flag}"));
    }
    trimmed
        .parse::<i64>()
        .map_err(|_| format!("Invalid integer value after {flag}: {raw_str}"))
}

pub(super) async fn read_stdin_text(explicit_stdin: bool) -> Result<String, String> {
    STDIN_READ_TIMED_OUT.store(false, Ordering::Release);
    if !explicit_stdin && std::io::stdin().is_terminal() {
        return Ok(String::new());
    }
    let mut stdin = tokio::io::stdin();
    let mut collected = Vec::new();
    let mut buf = [0u8; 8192];
    let mut first_read = true;

    loop {
        let read_res = if !explicit_stdin && first_read {
            if let Ok(res) = tokio::time::timeout(
                Duration::from_millis(IMPLICIT_STDIN_FIRST_BYTE_TIMEOUT_MS),
                stdin.read(&mut buf),
            )
            .await
            {
                res
            } else {
                STDIN_READ_TIMED_OUT.store(true, Ordering::Release);
                return Ok(String::new());
            }
        } else {
            stdin.read(&mut buf).await
        };
        match read_res {
            Ok(0) => break,
            Ok(n) => {
                first_read = false;
                crate::utils::telemetry::record_external_input(n);
                if collected.len().saturating_add(n) > MAX_CLI_STDIN_BYTES {
                    return Err(format!(
                        "stdin payload exceeds {MAX_CLI_STDIN_BYTES} bytes limit"
                    ));
                }
                if let Some(slice) = buf.get(..n) {
                    collected.extend_from_slice(slice);
                }
            }
            Err(err) => return Err(err.to_string()),
        }
    }

    if let Some(utf16) = detect_utf16_bom(&collected) {
        return Err(format!(
            "stdin payload is encoded as {}; pipe UTF-8 JSON instead.",
            utf16.label()
        ));
    }
    String::from_utf8(collected).map_err(|_| "Invalid UTF-8 bytes in stdin payload.".to_owned())
}

pub(super) fn parse_json_payload(
    raw_text: &str,
    tool: CliCanonicalTool,
) -> Result<Map<String, Value>, String> {
    let parsed: Value = serde_json::from_str(raw_text)
        .map_err(|err| format!("Invalid JSON input for '{}': {err}", tool.as_str()))?;
    match parsed {
        Value::Array(arr) => {
            let mut map = Map::new();
            match tool {
                CliCanonicalTool::BatchSearch => {
                    map.insert("queries".to_owned(), Value::Array(arr));
                }
                CliCanonicalTool::ApplyEdits => {
                    map.insert("edits".to_owned(), Value::Array(arr));
                }
                CliCanonicalTool::QuickOutline => {
                    map.insert("paths".to_owned(), Value::Array(arr));
                }
                CliCanonicalTool::ReadSlices => {
                    if arr.iter().all(Value::is_string) {
                        map.insert("lineRanges".to_owned(), Value::Array(arr));
                    } else {
                        map.insert("slices".to_owned(), Value::Array(arr));
                    }
                }
                CliCanonicalTool::RunChecks => {
                    let cmds = arr
                        .into_iter()
                        .map(|item| {
                            if item.is_string() {
                                json!({ "command": item })
                            } else {
                                item
                            }
                        })
                        .collect();
                    map.insert("commands".to_owned(), Value::Array(cmds));
                }
            }
            Ok(map)
        }
        Value::Object(map) => Ok(map),
        _ => Err(format!(
            "JSON input for '{}' must be an object (or shorthand array).",
            tool.as_str()
        )),
    }
}

pub(super) fn decode_json_base64_payload(
    raw: &str,
    tool: CliCanonicalTool,
) -> Result<Map<String, Value>, String> {
    let cleaned: String = raw.chars().filter(|c| !is_js_whitespace(*c)).collect();
    if cleaned.is_empty() {
        return Err("'--json-b64' payload cannot be empty.".to_owned());
    }
    if cleaned.len() % 4 == 1
        || !re_is_match(BASE64_RE.as_ref(), &cleaned)
        || (cleaned.contains('=') && !cleaned.len().is_multiple_of(4))
    {
        return Err("Invalid base64 payload in '--json-b64'.".to_owned());
    }
    let pad_count = if cleaned.ends_with("==") {
        2
    } else {
        usize::from(cleaned.ends_with('='))
    };
    let normalized = cleaned.replace('-', "+").replace('_', "/");
    let padded = if normalized.len().is_multiple_of(4) {
        normalized
    } else {
        let missing = 4 - (normalized.len() % 4);
        format!("{normalized}{}", "=".repeat(missing))
    };
    let expected_decoded_bytes = (padded.len() * 3 / 4).saturating_sub(pad_count);
    if expected_decoded_bytes > MAX_CLI_STDIN_BYTES {
        return Err(format!(
            "--json-b64 payload exceeds {MAX_CLI_STDIN_BYTES} bytes limit"
        ));
    }
    let engine = GeneralPurpose::new(
        &STANDARD,
        GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
    );
    let buf = engine
        .decode(&padded)
        .map_err(|_| "Invalid base64 payload in '--json-b64'.".to_owned())?;
    if buf.len() > MAX_CLI_STDIN_BYTES {
        return Err(format!(
            "--json-b64 payload exceeds {MAX_CLI_STDIN_BYTES} bytes limit"
        ));
    }
    if let Some(utf16) = detect_utf16_bom(&buf) {
        return Err(format!(
            "--json-b64 payload is encoded as {}; encode UTF-8 JSON instead.",
            utf16.label()
        ));
    }
    let decoded_text = String::from_utf8(buf)
        .map_err(|_| "Invalid UTF-8 bytes inside '--json-b64' payload.".to_owned())?;
    let stripped = decoded_text
        .strip_prefix('\u{feff}')
        .unwrap_or(&decoded_text);
    let trimmed = js_trim(stripped);
    if trimmed.is_empty() {
        return Err("'--json-b64' payload is empty.".to_owned());
    }
    parse_json_payload(trimmed, tool)
}

fn split_sections_by_heading<'a>(text: &'a str, heading_re: Option<&Regex>) -> Vec<&'a str> {
    let Some(re) = heading_re else {
        return Vec::new();
    };
    let starts: Vec<usize> = re.find_iter(text).map(|m| m.start()).collect();
    if starts.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(starts.len());
    for (idx, &start) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(text.len());
        if let Some(slice) = text.get(start..end) {
            out.push(slice);
        }
    }
    out
}

fn is_outline_or_slice_error_section(sec: &str) -> bool {
    if re_is_match(OUTLINE_OR_SLICE_ERROR_RE.as_ref(), sec) {
        return true;
    }
    if re_is_match(SYMBOLS_NOT_FOUND_RE.as_ref(), sec)
        && !re_is_match(SYMBOLS_VALID_BLOCK_RE.as_ref(), sec)
    {
        return true;
    }
    re_is_match(SLICE_ERROR_RE.as_ref(), sec) && !re_is_match(SLICE_VALID_BLOCK_RE.as_ref(), sec)
}

fn is_batch_search_error_section(sec: &str) -> bool {
    if re_is_match(GIT_SECTION_HEAD_RE.as_ref(), sec) {
        return re_is_match(GIT_QUERY_ERROR_LINE_RE.as_ref(), sec);
    }
    re_is_match(QUERY_ERROR_RE.as_ref(), sec)
}

/// Determine whether a `--cli` invocation should exit with status `1`.
pub(crate) fn should_cli_exit_non_zero(
    tool: CliCanonicalTool,
    text: &str,
    is_error: bool,
    all_sections_failed: Option<bool>,
) -> bool {
    if is_error {
        return true;
    }
    match tool {
        CliCanonicalTool::RunChecks => re_is_match(CHECKS_FAIL_RE.as_ref(), text),
        CliCanonicalTool::ApplyEdits => re_is_match(VERIFY_FAIL_RE.as_ref(), text),
        CliCanonicalTool::QuickOutline | CliCanonicalTool::ReadSlices => {
            if let Some(failed) = all_sections_failed {
                return failed;
            }
            let sections = split_sections_by_heading(text, OUTLINE_SLICE_HEADING_RE.as_ref());
            !sections.is_empty()
                && sections
                    .iter()
                    .all(|s| is_outline_or_slice_error_section(s))
        }
        CliCanonicalTool::BatchSearch => {
            let sections = split_sections_by_heading(text, QUERY_HEADING_RE.as_ref());
            !sections.is_empty() && sections.iter().all(|s| is_batch_search_error_section(s))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::flags::{
        ToolFlagArity, is_tool_inline_long_flag, tool_flag_arity, valid_flags_hint,
    };
    use super::parse::parse_tool_flags;
    use super::*;

    #[test]
    fn search_rejects_type_combined_with_explicit_query_flag() {
        let args: Vec<String> = ["--type", "regex", "--text", "foo"]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        let res = parse_tool_flags(CliCanonicalTool::BatchSearch, &args);
        assert!(
            res.is_err(),
            "--type regex --text foo must error, not drop --type"
        );
    }

    #[test]
    fn tool_flag_arity_covers_every_valid_flag_hint_consistently() {
        let extra_aliases = |tool: CliCanonicalTool| -> &'static [&'static str] {
            match tool {
                CliCanonicalTool::BatchSearch => &[
                    "--maxChars",
                    "--fileType",
                    "--globFilter",
                    "--outputMode",
                    "--sortBy",
                    "--context-lines",
                    "--contextLines",
                    "--maxResults",
                    "--ignoreCase",
                    "--groupNoisy",
                ],
                CliCanonicalTool::QuickOutline | CliCanonicalTool::ReadSlices => &["--maxChars"],
                CliCanonicalTool::RunChecks => &[
                    "--maxChars",
                    "--outputMode",
                    "--timeout-sec",
                    "--timeoutSec",
                    "--failFast",
                ],
                CliCanonicalTool::ApplyEdits => &[
                    "--maxChars",
                    "--replaceAll",
                    "--startLine",
                    "--endLine",
                    "--bestEffort",
                    "--dryRun",
                    "--verify-timeout-sec",
                    "--verifyTimeout",
                    "--verifyTimeoutSec",
                    "--maxVerifyChars",
                ],
            }
        };

        for tool in [
            CliCanonicalTool::BatchSearch,
            CliCanonicalTool::QuickOutline,
            CliCanonicalTool::ReadSlices,
            CliCanonicalTool::ApplyEdits,
            CliCanonicalTool::RunChecks,
        ] {
            let flags = valid_flags_hint(tool)
                .split_whitespace()
                .chain(extra_aliases(tool).iter().copied());
            for flag in flags {
                let arity = tool_flag_arity(tool, flag);
                assert!(
                    arity.is_some(),
                    "missing tool_flag_arity entry for {} {flag}",
                    tool.as_str()
                );
                // Verify Value vs Bool arity directly against parse_tool_flags when followed by `--help`:
                // a Value flag consumes `--help` as its value (so show_help stays false or errors on type),
                // while a Bool flag leaves `--help` in flag position (so show_help becomes true, except
                // ApplyEdits hunk-scoped bool flags that require an active --old hunk).
                let args = vec![flag.to_owned(), "--help".to_owned()];
                let parsed = parse_tool_flags(tool, &args);
                match arity {
                    Some(ToolFlagArity::Value) => {
                        assert!(
                            parsed.as_ref().is_err()
                                || parsed.as_ref().is_ok_and(|opts| !opts.show_help),
                            "value flag {} {flag} should consume --help",
                            tool.as_str()
                        );
                    }
                    Some(ToolFlagArity::Bool)
                        if !(tool == CliCanonicalTool::ApplyEdits
                            && matches!(flag, "--replace-all" | "--replaceAll")) =>
                    {
                        assert!(
                            parsed.as_ref().is_ok_and(|opts| opts.show_help),
                            "bool flag {} {flag} should leave --help in flag position: {:?}",
                            tool.as_str(),
                            parsed.err()
                        );
                    }
                    Some(ToolFlagArity::Bool) | None => {}
                }
                if flag.starts_with("--") {
                    let inline_args = vec![format!("{flag}=true")];
                    let inline_parsed = parse_tool_flags(tool, &inline_args);
                    let parser_rejected_unknown = inline_parsed
                        .as_ref()
                        .err()
                        .is_some_and(|err| err.starts_with("Unknown option '"));
                    assert_eq!(
                        is_tool_inline_long_flag(tool, flag),
                        !parser_rejected_unknown,
                        "is_tool_inline_long_flag mismatch for {} {flag}: {:?}",
                        tool.as_str(),
                        inline_parsed.err()
                    );
                }
            }
        }
    }

    fn build_search_queries(args: &[&str]) -> Result<Vec<Value>, String> {
        let raw: Vec<String> = args.iter().map(|&s| s.to_owned()).collect();
        let opts = parse_tool_flags(CliCanonicalTool::BatchSearch, &raw)?;
        let json_input = payload::validate_inline_json_input(CliCanonicalTool::BatchSearch, &opts)?;
        let map =
            payload::build_tool_payload(CliCanonicalTool::BatchSearch, false, opts, json_input)?;
        map.get("queries")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| "missing queries array".to_owned())
    }

    #[test]
    fn search_expands_repeated_pre_query_and_trailing_paths_preserving_modifiers()
    -> Result<(), String> {
        let pre = build_search_queries(&[
            "-i",
            "--context",
            "2",
            "--path",
            "dirA",
            "--paths",
            "dirB",
            "-p",
            "dirA",
            "--text",
            "needle",
        ])?;
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0]["path"], json!("dirA"));
        assert_eq!(pre[1]["path"], json!("dirB"));
        assert_eq!(pre[0]["caseSensitive"], json!(false));
        assert_eq!(pre[1]["caseSensitive"], json!(false));
        assert_eq!(pre[0]["contextLines"], json!(2));
        assert_eq!(pre[1]["contextLines"], json!(2));

        let trailing = build_search_queries(&[
            "--text",
            "alpha",
            "--symbol",
            "Beta",
            "--path",
            "src",
            "--path=tests",
            "--glob-filter",
            "*.rs",
        ])?;
        assert_eq!(trailing.len(), 4);
        let pairs: Vec<(&str, &str, &str)> = trailing
            .iter()
            .map(|q| {
                (
                    q["type"].as_str().unwrap_or(""),
                    q["pattern"].as_str().unwrap_or(""),
                    q["path"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("text", "alpha", "src"),
                ("text", "alpha", "tests"),
                ("symbol", "Beta", "src"),
                ("symbol", "Beta", "tests"),
            ]
        );
        assert!(trailing.iter().all(|q| q["glob"] == json!("*.rs")));
        Ok(())
    }

    #[test]
    fn search_repeated_paths_handle_mixed_scopes_double_dash_and_implicit_type()
    -> Result<(), String> {
        // Mixed: first query is explicitly scoped, second is unscoped and inherits trailing paths.
        let mixed = build_search_queries(&[
            "--path", "dirA", "--text", "foo", "--text", "bar", "--path", "dirB", "--path", "dirC",
        ])?;
        let mixed_pairs: Vec<(&str, &str)> = mixed
            .iter()
            .map(|q| {
                (
                    q["pattern"].as_str().unwrap_or(""),
                    q["path"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            mixed_pairs,
            vec![("foo", "dirA"), ("bar", "dirB"), ("bar", "dirC")]
        );

        // Pre-query + trailing --path on the same query scope expands without duplicating.
        let combined = build_search_queries(&[
            "--path", "dirA", "--text", "foo", "--path", "dirB", "--path", " dirA ",
        ])?;
        assert_eq!(combined.len(), 2);
        assert_eq!(combined[0]["path"], json!("dirA"));
        assert_eq!(combined[1]["path"], json!("dirB"));

        // Implicit positional query with trailing --type applies type to every expanded path.
        let implicit = build_search_queries(&[
            "foo.*bar", "--path", "dirA", "--path", "dirB", "--type", "regex",
        ])?;
        assert_eq!(implicit.len(), 2);
        assert!(implicit.iter().all(|q| q["type"] == json!("regex")));

        // `--` separator forwards repeated paths to every post-`--` pattern.
        let dd = build_search_queries(&["--path", "dirA", "--path", "dirB", "--", "-p1", "-p2"])?;
        assert_eq!(dd.len(), 4);
        assert_eq!(dd[0]["pattern"], json!("-p1"));
        assert_eq!(dd[0]["path"], json!("dirA"));
        assert_eq!(dd[1]["pattern"], json!("-p1"));
        assert_eq!(dd[1]["path"], json!("dirB"));
        assert_eq!(dd[2]["pattern"], json!("-p2"));
        assert_eq!(dd[2]["path"], json!("dirA"));
        assert_eq!(dd[3]["pattern"], json!("-p2"));
        assert_eq!(dd[3]["path"], json!("dirB"));
        Ok(())
    }

    #[test]
    fn search_repeated_paths_enforce_batch_cap_empty_values_and_json_exclusivity() {
        // Exactly 20 expanded queries (10 patterns * 2 paths) succeeds.
        let mut exact_20: Vec<String> = Vec::new();
        for i in 0..10 {
            exact_20.push("--text".to_owned());
            exact_20.push(format!("q{i}"));
        }
        exact_20.extend(
            ["--path", "a", "--path", "b"]
                .into_iter()
                .map(ToOwned::to_owned),
        );
        let exact_refs: Vec<&str> = exact_20.iter().map(String::as_str).collect();
        assert_eq!(build_search_queries(&exact_refs).map(|q| q.len()), Ok(20));

        // 21 expanded queries (1 query * 21 distinct paths) fails cleanly.
        let mut over_21: Vec<String> = Vec::new();
        for i in 0..21 {
            over_21.push("--path".to_owned());
            over_21.push(format!("d{i}"));
        }
        over_21.extend(["--text".to_owned(), "needle".to_owned()]);
        let over_err = parse_tool_flags(CliCanonicalTool::BatchSearch, &over_21);
        assert!(
            over_err
                .as_ref()
                .err()
                .is_some_and(|e| e.contains("21") && e.contains("20")),
            "expected cap error, got: {:?}",
            over_err.as_ref().err()
        );
        let over_meta: Vec<HookArgMeta<'_>> = over_21
            .iter()
            .map(|s| HookArgMeta {
                value: s.as_str(),
                starts_quoted: false,
                has_unquoted_glob: false,
                has_unquoted_backslash: false,
                has_outside_dquote_comma: false,
                outside_dquote_eq_count: 0,
                split_piece_starts_with_dash: false,
            })
            .collect();
        assert_eq!(
            check_guaranteed_cli_exec(CliCanonicalTool::BatchSearch, false, &over_21, &over_meta),
            HookCliExecCheck::Aborts
        );

        // `--help` still succeeds even alongside >20 `--path` flags.
        over_21.push("--help".to_owned());
        assert!(
            parse_tool_flags(CliCanonicalTool::BatchSearch, &over_21)
                .is_ok_and(|opts| opts.show_help)
        );

        // Missing or empty `--path` values fail cleanly.
        for bad in [
            &["--path"][..],
            &["--path=", "--text", "foo"][..],
            &["--path", "", "--text", "foo"][..],
            &["--path", "   ", "--text", "foo"][..],
            &["--path", "dirA", "--path"][..],
        ] {
            let err = build_search_queries(bad);
            assert!(err.is_err(), "expected error for {bad:?}, got {err:?}");
        }

        // Combining `--json` with repeated `--path` still fails as conflicting input sources.
        let conflict =
            build_search_queries(&["--json", r#"{"queries":[]}"#, "--path", "a", "--path", "b"]);
        assert!(
            conflict
                .as_ref()
                .err()
                .is_some_and(|e| e.contains("Cannot combine JSON input")),
            "expected JSON conflict, got: {conflict:?}"
        );

        // Help text documents repeatable `--path`.
        let usage = format_cli_usage();
        assert!(
            usage.contains("repeat --path") && !usage.contains("one --path per query scope"),
            "{usage}"
        );
    }
}

//! Port of `src/cli-runner.ts` — direct `--cli` mode runner for Swarm workers,
//! scripts, and non-MCP environments.

use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::io::AsyncReadExt;

use crate::utils::fs_utils::{detect_utf16_bom, resolve_path};
use crate::utils::utf16::{is_js_whitespace, js_trim};

const MAX_CLI_STDIN_BYTES: usize = 2 * 1024 * 1024;
const IMPLICIT_STDIN_FIRST_BYTE_TIMEOUT_MS: u64 = 500;

static STDIN_READ_TIMED_OUT: AtomicBool = AtomicBool::new(false);

pub(crate) fn take_stdin_read_timed_out() -> bool {
    STDIN_READ_TIMED_OUT.swap(false, Ordering::AcqRel)
}

static INT_FLAG_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\A-?[0-9]+\z").ok());
static BASE64_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9+/_-]+={0,2}\z").ok());
static LINE_RANGE_SUFFIX_RE: LazyLock<Option<Regex>> =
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
    Regex::new(r"\n--- L[0-9]+-L[0-9]+ \((?:of [0-9]+|out of bounds; file has [0-9]+ lines)\) ---")
        .ok()
});
static SYMBOLS_VALID_BLOCK_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\n--- \[[^\]]+\] [^\n]+ L[0-9]+-L[0-9]+ \(of [0-9]+\) ---").ok());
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
    LazyLock::new(|| Regex::new(r"(?m)^## (?:Outline|Skeleton|Slice|Symbols): ").ok());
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
    let raw = name?;
    match js_trim(raw).to_ascii_lowercase().as_str() {
        "search" | "batch_search" => Some(CliCanonicalTool::BatchSearch),
        "outline" | "quick_outline" => Some(CliCanonicalTool::QuickOutline),
        "slice" | "slices" | "read_slices" => Some(CliCanonicalTool::ReadSlices),
        "edit" | "apply_edits" => Some(CliCanonicalTool::ApplyEdits),
        "check" | "checks" | "run_checks" => Some(CliCanonicalTool::RunChecks),
        _ => None,
    }
}

fn unknown_command_hint(cmd: &str) -> Option<&'static str> {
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
        "  slice   | read_slices   <path:start-end | path::sym1,sym2...> [--outline <file>] [--symbol <path::sym>] [--cwd <dir>] (positional path:s-e, not --lineRanges)",
        "  search  | batch_search  [--text <p>] [--regex <p>] [--symbol <id>] [--related <file>] [--glob <p>] [--fuzzy <p>] [--git <cmd>]",
        "                          [--pattern|--query <p>] [--type text|regex|symbol|related|glob|fuzzy|git]",
        "                          [--path|--paths <dir>] [--file-type <t>] [--glob-filter <g>] [--enclosing]",
        "                          [--output-mode content|files_with_matches|count] [--sort-by path|mtime]",
        "                          [--context <0..20>] [--max-results <N>] [-i|--ignore-case] [--multiline]",
        "                          (modifiers before a query scope only to that query; trailing modifiers apply to all; one --path per query scope)",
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
        "  --max-chars <N>         Override output character cap (hard UTF-8 ceiling <= 8800 bytes)",
    ]
    .join("\n")
}

fn re_is_match(re: Option<&Regex>, text: &str) -> bool {
    re.is_some_and(|r| r.is_match(text))
}

fn parse_int_flag(flag: &str, raw: Option<&str>) -> Result<i64, String> {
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

async fn read_stdin_text(explicit_stdin: bool) -> Result<String, String> {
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

fn parse_json_payload(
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

fn decode_json_base64_payload(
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

#[derive(Debug, Clone, Default)]
struct SearchQueryModifiers {
    path: Option<String>,
    file_type: Option<String>,
    glob: Option<String>,
    output_mode: Option<&'static str>,
    sort_by: Option<&'static str>,
    context_lines: Option<i64>,
    max_results: Option<i64>,
    case_sensitive: Option<bool>,
    multiline: Option<bool>,
    enclosing: Option<bool>,
}

impl SearchQueryModifiers {
    const fn is_empty(&self) -> bool {
        self.path.is_none()
            && self.file_type.is_none()
            && self.glob.is_none()
            && self.output_mode.is_none()
            && self.sort_by.is_none()
            && self.context_lines.is_none()
            && self.max_results.is_none()
            && self.case_sensitive.is_none()
            && self.multiline.is_none()
            && self.enclosing.is_none()
    }
}

#[derive(Debug, Clone)]
struct CliSearchQuery {
    query_type: &'static str,
    pattern: String,
    mods: SearchQueryModifiers,
}

impl CliSearchQuery {
    fn new(query_type: &'static str, pattern: String) -> Self {
        Self {
            query_type,
            pattern,
            mods: SearchQueryModifiers::default(),
        }
    }

    fn apply_modifiers(&mut self, mods: &SearchQueryModifiers) {
        if self.mods.path.is_none() {
            self.mods.path.clone_from(&mods.path);
        }
        if self.mods.file_type.is_none() {
            self.mods.file_type.clone_from(&mods.file_type);
        }
        if self.mods.glob.is_none() {
            self.mods.glob.clone_from(&mods.glob);
        }
        if self.mods.output_mode.is_none() {
            self.mods.output_mode = mods.output_mode;
        }
        if self.mods.sort_by.is_none() {
            self.mods.sort_by = mods.sort_by;
        }
        if self.mods.context_lines.is_none() {
            self.mods.context_lines = mods.context_lines;
        }
        if self.mods.max_results.is_none() {
            self.mods.max_results = mods.max_results;
        }
        if self.mods.case_sensitive.is_none() {
            self.mods.case_sensitive = mods.case_sensitive;
        }
        if self.mods.multiline.is_none() {
            self.mods.multiline = mods.multiline;
        }
        if self.mods.enclosing.is_none() {
            self.mods.enclosing = mods.enclosing;
        }
    }

    fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("type".to_owned(), Value::String(self.query_type.to_owned()));
        map.insert("pattern".to_owned(), Value::String(self.pattern.clone()));
        if let Some(ref p) = self.mods.path {
            map.insert("path".to_owned(), Value::String(p.clone()));
        }
        if let Some(ref ft) = self.mods.file_type {
            map.insert("fileType".to_owned(), Value::String(ft.clone()));
        }
        if let Some(ref g) = self.mods.glob {
            map.insert("glob".to_owned(), Value::String(g.clone()));
        }
        if let Some(om) = self.mods.output_mode {
            map.insert("outputMode".to_owned(), Value::String(om.to_owned()));
        }
        if let Some(sb) = self.mods.sort_by {
            map.insert("sortBy".to_owned(), Value::String(sb.to_owned()));
        }
        if let Some(cl) = self.mods.context_lines {
            map.insert("contextLines".to_owned(), json!(cl));
        }
        if let Some(mr) = self.mods.max_results {
            map.insert("maxResults".to_owned(), json!(mr));
        }
        if let Some(cs) = self.mods.case_sensitive {
            map.insert("caseSensitive".to_owned(), Value::Bool(cs));
        }
        if let Some(ml) = self.mods.multiline {
            map.insert("multiline".to_owned(), Value::Bool(ml));
        }
        if let Some(enc) = self.mods.enclosing {
            map.insert("enclosing".to_owned(), Value::Bool(enc));
        }
        Value::Object(map)
    }
}

fn parse_search_query_type(raw: &str) -> Option<&'static str> {
    match js_trim(raw).to_ascii_lowercase().as_str() {
        "text" => Some("text"),
        "regex" => Some("regex"),
        "glob" => Some("glob"),
        "fuzzy" => Some("fuzzy"),
        "git" => Some("git"),
        "symbol" => Some("symbol"),
        "related" => Some("related"),
        _ => None,
    }
}

fn is_batch_search_value_long_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--cwd"
            | "--max-chars"
            | "--json"
            | "--json-b64"
            | "--file"
            | "--from-file"
            | "--text"
            | "--regex"
            | "--symbol"
            | "--related"
            | "--glob"
            | "--fuzzy"
            | "--git"
            | "--pattern"
            | "--query"
            | "--type"
            | "--path"
            | "--paths"
            | "--file-type"
            | "--glob-filter"
            | "--output-mode"
            | "--sort-by"
            | "--context"
            | "--max-results"
    )
}

fn is_value_long_flag(flag: &str) -> bool {
    is_batch_search_value_long_flag(flag)
        || matches!(
            flag,
            "--outline"
                | "--mode"
                | "--concurrency"
                | "--timeout"
                | "--verify"
                | "--verify-timeout"
                | "--max-verify-chars"
                | "--old"
                | "--new"
                | "--start-line"
                | "--end-line"
        )
}

fn is_known_batch_search_flag_token(token: &str) -> bool {
    if matches!(
        token,
        "--" | "-h"
            | "-t"
            | "-r"
            | "-s"
            | "-g"
            | "-f"
            | "-q"
            | "-p"
            | "-C"
            | "-i"
            | "--help"
            | "--ignore-case"
            | "--multiline"
            | "--enclosing"
            | "--stdin"
    ) || is_batch_search_value_long_flag(token)
    {
        return true;
    }
    if token.starts_with("--")
        && let Some((candidate, _)) = token.split_once('=')
        && candidate.len() > 2
        && is_batch_search_value_long_flag(candidate)
    {
        return true;
    }
    false
}

fn get_misused_flag_hint(tool: CliCanonicalTool, flag: &str) -> &'static str {
    let base = if flag.starts_with("--") {
        flag.split_once('=')
            .filter(|(k, _)| k.len() > 2)
            .map_or(flag, |(k, _)| k)
    } else {
        flag
    };
    let lower = base.to_ascii_lowercase();
    match (tool, lower.as_str()) {
        (CliCanonicalTool::BatchSearch, "--queries") => {
            " Pass queries via --text/--regex/--glob/--fuzzy/--git flags (or --symbol/--related) or UTF-8 JSON (--from-file / --json / --stdin)."
        }
        (CliCanonicalTool::BatchSearch, "--rg") => {
            " Use --regex <pattern> (or -r) for regex search, or --text <pattern> for literal search."
        }
        (CliCanonicalTool::BatchSearch, "-e" | "--regexp") => {
            " Use --regex <pattern> (or -r) instead."
        }
        (CliCanonicalTool::BatchSearch, "-n" | "--line-number") => {
            " Line numbers are always included in search output; omit -n/--line-number."
        }
        (CliCanonicalTool::BatchSearch, "-l" | "--files-with-matches") => {
            " Use --output-mode files_with_matches instead."
        }
        (CliCanonicalTool::BatchSearch, "-c" | "--count") => " Use --output-mode count instead.",
        (
            CliCanonicalTool::ReadSlices,
            "--lineranges" | "--line-ranges" | "--slices" | "--range" | "--ranges",
        ) => " Pass ranges as positional args instead (e.g. --cli slice src/a.ts:1-60,90-120).",
        (CliCanonicalTool::ReadSlices, "--outlines") => {
            " Use --outline <file> (repeatable) instead of --outlines."
        }
        (CliCanonicalTool::QuickOutline, "--paths" | "--path" | "-p" | "--files") => {
            " Pass file paths as positional args instead (e.g. --cli outline src/a.ts src/b.ts)."
        }
        (CliCanonicalTool::ApplyEdits, "--edits" | "--hunks") => {
            " Pass edits via UTF-8 JSON using --from-file <edits.json>, --json '<json>', --json-b64 <base64>, or --stdin (or inline --path <file> --old <target> --new <replacement>)."
        }
        (CliCanonicalTool::ApplyEdits, "--target") => {
            " Use --old <target> --new <replacement> after --path <file> (or pass JSON via --from-file / --json / --json-b64 / --stdin)."
        }
        (CliCanonicalTool::ApplyEdits, "--replacement") => {
            " Use --new <replacement> after --old <target> (or pass JSON via --from-file / --json / --json-b64 / --stdin)."
        }
        (CliCanonicalTool::RunChecks, "--commands" | "--cmd" | "--cmds") => {
            " Pass commands as positional args instead (e.g. --cli check --compact \"cmd1\" \"cmd2\")."
        }
        _ => "",
    }
}

const fn valid_flags_hint(tool: CliCanonicalTool) -> &'static str {
    match tool {
        CliCanonicalTool::BatchSearch => {
            "--cwd --text -t --regex -r --symbol -s --related --glob -g --fuzzy -f --git --pattern --query -q --type --path --paths -p --file-type --glob-filter --output-mode --sort-by --context -C --max-results -i --ignore-case --multiline --enclosing --max-chars --json --json-b64 --file --from-file --stdin"
        }
        CliCanonicalTool::QuickOutline => {
            "--cwd --skeleton --mode --max-chars --json --json-b64 --file --from-file --stdin"
        }
        CliCanonicalTool::ReadSlices => {
            "--cwd --outline -o --symbol -s --max-chars --json --json-b64 --file --from-file --stdin"
        }
        CliCanonicalTool::ApplyEdits => {
            "--cwd --path --old --new --replace-all --start-line --end-line --best-effort --dry-run --diff --verify --verify-timeout --max-verify-chars --max-chars --json --json-b64 --file --from-file --stdin"
        }
        CliCanonicalTool::RunChecks => {
            "--cwd --compact --full --output-mode --fail-fast --concurrency --timeout --max-chars --json --json-b64 --file --from-file --stdin"
        }
    }
}

#[derive(Debug, Clone)]
struct InlineEditHunkSpec {
    target: String,
    replacement: String,
    replace_all: bool,
    start_line: Option<i64>,
    end_line: Option<i64>,
}

impl InlineEditHunkSpec {
    fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("target".to_owned(), Value::String(self.target.clone()));
        map.insert(
            "replacement".to_owned(),
            Value::String(self.replacement.clone()),
        );
        if self.replace_all {
            map.insert("replaceAll".to_owned(), Value::Bool(true));
        }
        if let Some(sl) = self.start_line {
            map.insert("startLine".to_owned(), json!(sl));
        }
        if let Some(el) = self.end_line {
            map.insert("endLine".to_owned(), json!(el));
        }
        Value::Object(map)
    }
}

#[derive(Debug, Clone)]
struct InlineEditFileSpec {
    path: String,
    hunks: Vec<InlineEditHunkSpec>,
}

impl InlineEditFileSpec {
    fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "hunks": self.hunks.iter().map(InlineEditHunkSpec::to_json).collect::<Vec<_>>(),
        })
    }
}

struct PendingHunk {
    target: String,
    replacement: Option<String>,
    replace_all: bool,
    start_line: Option<i64>,
    end_line: Option<i64>,
}

#[derive(Default)]
struct ParsedCliOptions {
    show_help: bool,
    cwd: Option<String>,
    max_chars: Option<i64>,
    json_raw: Option<String>,
    json_b64_raw: Option<String>,
    input_file: Option<String>,
    explicit_stdin: bool,
    positionals: Vec<String>,
    // search flags
    search_queries: Vec<CliSearchQuery>,
    implicit_type_query_indices: HashSet<usize>,
    trailing_search_type: Option<&'static str>,
    trailing_search_mods: SearchQueryModifiers,
    // outline flags
    outline_mode: Option<&'static str>,
    // slice flags
    outline_files: Vec<String>,
    symbol_specs: Vec<String>,
    // check flags
    output_mode: Option<&'static str>,
    concurrency: Option<i64>,
    timeout_sec: Option<i64>,
    fail_fast: Option<bool>,
    // edit flags
    inline_edits: Vec<InlineEditFileSpec>,
    best_effort: Option<bool>,
    dry_run: Option<bool>,
    diff: Option<bool>,
    verify: Option<String>,
    verify_timeout_sec: Option<i64>,
    max_verify_chars: Option<i64>,
}

fn flush_pending_hunk(
    pending: &mut Option<PendingHunk>,
    active_hunks: &mut Vec<InlineEditHunkSpec>,
) -> Result<(), String> {
    let Some(hunk) = pending.take() else {
        return Ok(());
    };
    let Some(replacement) = hunk.replacement else {
        return Err("'--old' requires a matching '--new <replacement>'.".to_owned());
    };
    active_hunks.push(InlineEditHunkSpec {
        target: hunk.target,
        replacement,
        replace_all: hunk.replace_all,
        start_line: hunk.start_line,
        end_line: hunk.end_line,
    });
    Ok(())
}

fn flush_active_edit_file(
    pending: &mut Option<PendingHunk>,
    active_path: &mut Option<String>,
    active_hunks: &mut Vec<InlineEditHunkSpec>,
    inline_edits: &mut Vec<InlineEditFileSpec>,
) -> Result<(), String> {
    flush_pending_hunk(pending, active_hunks)?;
    let Some(path) = active_path.take() else {
        return Ok(());
    };
    if active_hunks.is_empty() {
        return Err(format!(
            "'--path {path}' requires at least one '--old <target> --new <replacement>' hunk."
        ));
    }
    let hunks = std::mem::take(active_hunks);
    if let Some(existing) = inline_edits.iter_mut().find(|e| e.path == path) {
        existing.hunks.extend(hunks);
    } else {
        inline_edits.push(InlineEditFileSpec { path, hunks });
    }
    Ok(())
}

fn consume_value(
    raw_args: &[String],
    idx: &mut usize,
    arg: &str,
    inline_value: Option<&str>,
) -> Result<String, String> {
    if let Some(val) = inline_value {
        return Ok(val.to_owned());
    }
    let Some(next) = raw_args.get(*idx + 1) else {
        return Err(format!("Missing value after {arg}"));
    };
    *idx += 1;
    Ok(next.clone())
}

fn consume_search_pattern(
    raw_args: &[String],
    idx: &mut usize,
    arg: &str,
    inline_value: Option<&str>,
    query_type: &'static str,
) -> Result<String, String> {
    if inline_value.is_none()
        && let Some(next) = raw_args.get(*idx + 1).map(String::as_str)
    {
        let after_next = raw_args.get(*idx + 2).map(String::as_str);
        let is_explicit_pattern_flag = matches!(next, "--pattern" | "--query" | "-q");
        let is_inline_pattern_flag = next.starts_with("--pattern=") || next.starts_with("--query=");
        if is_inline_pattern_flag
            || (is_explicit_pattern_flag
                && after_next.is_some_and(|a| !is_known_batch_search_flag_token(a)))
        {
            let dash_dash_escape = if query_type == "text" {
                format!("-- {next}")
            } else {
                format!("--type {query_type} -- {next}")
            };
            return Err(format!(
                "'{arg}' already takes the pattern directly (e.g. {arg} \"<pattern>\"); do not combine it with '{next}'. Use '{arg} \"<pattern>\"' or '--type {query_type} --pattern \"<pattern>\"'. (To search literally for '{next}', pass '--{query_type}={next}' or '{dash_dash_escape}'.)"
            ));
        }
    }
    consume_value(raw_args, idx, arg, inline_value)
}

fn push_scoped_query(
    opts: &mut ParsedCliOptions,
    base_type: &'static str,
    pattern: String,
    explicit: bool,
    pending_mods: &mut SearchQueryModifiers,
    pending_type: &mut Option<&'static str>,
    pending_path_flag: &mut Option<String>,
) {
    let idx = opts.search_queries.len();
    let mut q = CliSearchQuery::new(base_type, pattern);
    q.apply_modifiers(pending_mods);
    opts.search_queries.push(q);
    if !explicit {
        opts.implicit_type_query_indices.insert(idx);
    }
    *pending_mods = SearchQueryModifiers::default();
    *pending_type = None;
    *pending_path_flag = None;
}

fn parse_tool_flags(
    tool: CliCanonicalTool,
    raw_args: &[String],
) -> Result<ParsedCliOptions, String> {
    let mut opts = ParsedCliOptions::default();
    let mut active_edit_path: Option<String> = None;
    let mut active_edit_hunks: Vec<InlineEditHunkSpec> = Vec::new();
    let mut pending_hunk: Option<PendingHunk> = None;

    let mut pending_mods = SearchQueryModifiers::default();
    let mut pending_type: Option<&'static str> = None;
    let mut pending_path_flag: Option<String> = None;
    let mut dash_dash_mods = SearchQueryModifiers::default();
    let mut dash_dash_type: Option<&'static str> = None;
    let mut dash_dash_path_flag: Option<String> = None;
    let mut dash_dash_consumed = false;
    let mut after_double_dash = false;

    let mut i = 0usize;
    while i < raw_args.len() {
        let Some(raw_arg) = raw_args.get(i).map(String::as_str) else {
            break;
        };
        if after_double_dash {
            if tool == CliCanonicalTool::BatchSearch {
                dash_dash_consumed = true;
                let explicit = dash_dash_type.is_some();
                let idx = opts.search_queries.len();
                let mut q =
                    CliSearchQuery::new(dash_dash_type.unwrap_or("text"), raw_arg.to_owned());
                q.apply_modifiers(&dash_dash_mods);
                opts.search_queries.push(q);
                if !explicit {
                    opts.implicit_type_query_indices.insert(idx);
                }
            } else {
                opts.positionals.push(raw_arg.to_owned());
            }
            i += 1;
            continue;
        }
        if raw_arg == "--" {
            after_double_dash = true;
            dash_dash_type = pending_type.take();
            dash_dash_mods = std::mem::take(&mut pending_mods);
            dash_dash_path_flag = pending_path_flag.take();
            i += 1;
            continue;
        }

        let (arg, inline_value) = if raw_arg.starts_with("--")
            && let Some((candidate, val)) = raw_arg.split_once('=')
            && candidate.len() > 2
            && is_value_long_flag(candidate)
        {
            (candidate, Some(val))
        } else {
            (raw_arg, None)
        };

        match arg {
            "--help" | "-h" => {
                opts.show_help = true;
                i += 1;
                continue;
            }
            "--cwd" => {
                opts.cwd = Some(consume_value(raw_args, &mut i, arg, inline_value)?);
                i += 1;
                continue;
            }
            "--max-chars" => {
                let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                opts.max_chars = Some(parse_int_flag(arg, Some(&val))?);
                i += 1;
                continue;
            }
            "--json" => {
                if opts.json_raw.is_some() {
                    return Err("Cannot pass '--json' more than once.".to_owned());
                }
                opts.json_raw = Some(consume_value(raw_args, &mut i, arg, inline_value)?);
                i += 1;
                continue;
            }
            "--json-b64" => {
                if opts.json_b64_raw.is_some() {
                    return Err("Cannot pass '--json-b64' more than once.".to_owned());
                }
                opts.json_b64_raw = Some(consume_value(raw_args, &mut i, arg, inline_value)?);
                i += 1;
                continue;
            }
            "--file" | "--from-file" => {
                if opts.input_file.is_some() {
                    return Err("Cannot pass '--file'/'--from-file' more than once.".to_owned());
                }
                let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                if js_trim(&val).is_empty() {
                    return Err(format!("Missing file path after {arg}"));
                }
                opts.input_file = Some(val);
                i += 1;
                continue;
            }
            "--stdin" => {
                opts.explicit_stdin = true;
                i += 1;
                continue;
            }
            _ => {}
        }

        let handled = match tool {
            CliCanonicalTool::BatchSearch => match arg {
                "--text" | "-t" => {
                    if let Some(prev_type) = pending_type {
                        return Err(format!(
                            "Cannot combine '--type {prev_type}' with '{arg}'. Use '{arg} \"<pattern>\"' directly or '--type {prev_type} --pattern \"<pattern>\"'."
                        ));
                    }
                    let pat = consume_search_pattern(raw_args, &mut i, arg, inline_value, "text")?;
                    push_scoped_query(
                        &mut opts,
                        "text",
                        pat,
                        true,
                        &mut pending_mods,
                        &mut pending_type,
                        &mut pending_path_flag,
                    );
                    true
                }
                "--regex" | "-r" => {
                    if let Some(prev_type) = pending_type {
                        return Err(format!(
                            "Cannot combine '--type {prev_type}' with '{arg}'. Use '{arg} \"<pattern>\"' directly or '--type {prev_type} --pattern \"<pattern>\"'."
                        ));
                    }
                    let pat = consume_search_pattern(raw_args, &mut i, arg, inline_value, "regex")?;
                    push_scoped_query(
                        &mut opts,
                        "regex",
                        pat,
                        true,
                        &mut pending_mods,
                        &mut pending_type,
                        &mut pending_path_flag,
                    );
                    true
                }
                "--symbol" | "-s" => {
                    if let Some(prev_type) = pending_type {
                        return Err(format!(
                            "Cannot combine '--type {prev_type}' with '{arg}'. Use '{arg} \"<pattern>\"' directly or '--type {prev_type} --pattern \"<pattern>\"'."
                        ));
                    }
                    let pat =
                        consume_search_pattern(raw_args, &mut i, arg, inline_value, "symbol")?;
                    push_scoped_query(
                        &mut opts,
                        "symbol",
                        pat,
                        true,
                        &mut pending_mods,
                        &mut pending_type,
                        &mut pending_path_flag,
                    );
                    true
                }
                "--related" => {
                    if let Some(prev_type) = pending_type {
                        return Err(format!(
                            "Cannot combine '--type {prev_type}' with '{arg}'. Use '{arg} \"<pattern>\"' directly or '--type {prev_type} --pattern \"<pattern>\"'."
                        ));
                    }
                    let pat =
                        consume_search_pattern(raw_args, &mut i, arg, inline_value, "related")?;
                    push_scoped_query(
                        &mut opts,
                        "related",
                        pat,
                        true,
                        &mut pending_mods,
                        &mut pending_type,
                        &mut pending_path_flag,
                    );
                    true
                }
                "--glob" | "-g" => {
                    if let Some(prev_type) = pending_type {
                        return Err(format!(
                            "Cannot combine '--type {prev_type}' with '{arg}'. Use '{arg} \"<pattern>\"' directly or '--type {prev_type} --pattern \"<pattern>\"'."
                        ));
                    }
                    let pat = consume_search_pattern(raw_args, &mut i, arg, inline_value, "glob")?;
                    push_scoped_query(
                        &mut opts,
                        "glob",
                        pat,
                        true,
                        &mut pending_mods,
                        &mut pending_type,
                        &mut pending_path_flag,
                    );
                    true
                }
                "--fuzzy" | "-f" => {
                    if let Some(prev_type) = pending_type {
                        return Err(format!(
                            "Cannot combine '--type {prev_type}' with '{arg}'. Use '{arg} \"<pattern>\"' directly or '--type {prev_type} --pattern \"<pattern>\"'."
                        ));
                    }
                    let pat = consume_search_pattern(raw_args, &mut i, arg, inline_value, "fuzzy")?;
                    push_scoped_query(
                        &mut opts,
                        "fuzzy",
                        pat,
                        true,
                        &mut pending_mods,
                        &mut pending_type,
                        &mut pending_path_flag,
                    );
                    true
                }
                "--git" => {
                    if let Some(prev_type) = pending_type {
                        return Err(format!(
                            "Cannot combine '--type {prev_type}' with '{arg}'. Use '{arg} \"<pattern>\"' directly or '--type {prev_type} --pattern \"<pattern>\"'."
                        ));
                    }
                    let pat = consume_search_pattern(raw_args, &mut i, arg, inline_value, "git")?;
                    push_scoped_query(
                        &mut opts,
                        "git",
                        pat,
                        true,
                        &mut pending_mods,
                        &mut pending_type,
                        &mut pending_path_flag,
                    );
                    true
                }
                "--type" => {
                    let raw_type = consume_value(raw_args, &mut i, arg, inline_value)?;
                    let Some(qt) = parse_search_query_type(&raw_type) else {
                        let norm = js_trim(&raw_type).to_ascii_lowercase();
                        return Err(format!(
                            "Invalid --type: {norm} (expected text, regex, symbol, related, glob, fuzzy, or git)"
                        ));
                    };
                    pending_type = Some(qt);
                    true
                }
                "--pattern" | "--query" | "-q" => {
                    let explicit = pending_type.is_some();
                    let qt = pending_type.unwrap_or("text");
                    let pat = consume_value(raw_args, &mut i, arg, inline_value)?;
                    push_scoped_query(
                        &mut opts,
                        qt,
                        pat,
                        explicit,
                        &mut pending_mods,
                        &mut pending_type,
                        &mut pending_path_flag,
                    );
                    true
                }
                "--path" | "--paths" | "-p" => {
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    if let Some(ref existing) = pending_mods.path {
                        return Err(format!(
                            "Cannot pass '{arg}' more than once in the same query scope (already set to '{existing}', got '{val}'). Each query accepts a single path — either repeat the query with its own --path (e.g. --path src --text foo --path data --text foo) or omit --path to search the whole --cwd."
                        ));
                    }
                    pending_mods.path = Some(val);
                    pending_path_flag = Some(arg.to_owned());
                    true
                }
                "--file-type" => {
                    pending_mods.file_type =
                        Some(consume_value(raw_args, &mut i, arg, inline_value)?);
                    true
                }
                "--glob-filter" => {
                    pending_mods.glob = Some(consume_value(raw_args, &mut i, arg, inline_value)?);
                    true
                }
                "--output-mode" => {
                    let raw_mode = consume_value(raw_args, &mut i, arg, inline_value)?;
                    let mode = match js_trim(&raw_mode).to_ascii_lowercase().as_str() {
                        "content" => "content",
                        "files_with_matches" => "files_with_matches",
                        "count" => "count",
                        other => return Err(format!("Invalid --output-mode: {other}")),
                    };
                    pending_mods.output_mode = Some(mode);
                    true
                }
                "--sort-by" => {
                    let raw_sort = consume_value(raw_args, &mut i, arg, inline_value)?;
                    let sort_by = match js_trim(&raw_sort).to_ascii_lowercase().as_str() {
                        "path" => "path",
                        "mtime" => "mtime",
                        other => return Err(format!("Invalid --sort-by: {other}")),
                    };
                    pending_mods.sort_by = Some(sort_by);
                    true
                }
                "--context" | "-C" => {
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    pending_mods.context_lines = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                "--max-results" => {
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    pending_mods.max_results = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                "--ignore-case" | "-i" => {
                    pending_mods.case_sensitive = Some(false);
                    true
                }
                "--multiline" => {
                    pending_mods.multiline = Some(true);
                    true
                }
                "--enclosing" => {
                    pending_mods.enclosing = Some(true);
                    true
                }
                _ => false,
            },
            CliCanonicalTool::QuickOutline => match arg {
                "--skeleton" => {
                    opts.outline_mode = Some("skeleton");
                    true
                }
                "--mode" => {
                    let raw_mode = consume_value(raw_args, &mut i, arg, inline_value)?;
                    let mode = match js_trim(&raw_mode).to_ascii_lowercase().as_str() {
                        "outline" => "outline",
                        "skeleton" => "skeleton",
                        other => {
                            return Err(format!(
                                "Invalid --mode: {other} (expected outline or skeleton)"
                            ));
                        }
                    };
                    opts.outline_mode = Some(mode);
                    true
                }
                _ => false,
            },
            CliCanonicalTool::ReadSlices => match arg {
                "--outline" | "-o" => {
                    opts.outline_files
                        .push(consume_value(raw_args, &mut i, arg, inline_value)?);
                    true
                }
                "--symbol" | "-s" => {
                    opts.symbol_specs
                        .push(consume_value(raw_args, &mut i, arg, inline_value)?);
                    true
                }
                _ => false,
            },
            CliCanonicalTool::RunChecks => match arg {
                "--compact" => {
                    opts.output_mode = Some("compact");
                    true
                }
                "--full" => {
                    opts.output_mode = Some("full");
                    true
                }
                "--output-mode" => {
                    let raw_mode = consume_value(raw_args, &mut i, arg, inline_value)?;
                    let mode = match js_trim(&raw_mode).to_ascii_lowercase().as_str() {
                        "compact" => "compact",
                        "full" => "full",
                        other => return Err(format!("Invalid --output-mode for check: {other}")),
                    };
                    opts.output_mode = Some(mode);
                    true
                }
                "--concurrency" => {
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    opts.concurrency = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                "--timeout" => {
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    opts.timeout_sec = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                "--fail-fast" | "--fail-fast=true" => {
                    opts.fail_fast = Some(true);
                    true
                }
                "--fail-fast=false" => {
                    opts.fail_fast = Some(false);
                    true
                }
                _ => false,
            },
            CliCanonicalTool::ApplyEdits => match arg {
                "--path" => {
                    flush_active_edit_file(
                        &mut pending_hunk,
                        &mut active_edit_path,
                        &mut active_edit_hunks,
                        &mut opts.inline_edits,
                    )?;
                    let file_path = consume_value(raw_args, &mut i, arg, inline_value)?;
                    if js_trim(&file_path).is_empty() {
                        return Err("Missing file path after --path".to_owned());
                    }
                    active_edit_path = Some(file_path);
                    true
                }
                "--old" => {
                    if active_edit_path.is_none() {
                        return Err("'--old' requires a preceding '--path <file>'.".to_owned());
                    }
                    flush_pending_hunk(&mut pending_hunk, &mut active_edit_hunks)?;
                    pending_hunk = Some(PendingHunk {
                        target: consume_value(raw_args, &mut i, arg, inline_value)?,
                        replacement: None,
                        replace_all: false,
                        start_line: None,
                        end_line: None,
                    });
                    true
                }
                "--new" => {
                    let Some(ref mut hunk) = pending_hunk else {
                        return Err("'--new' must follow '--old <target>'.".to_owned());
                    };
                    if hunk.replacement.is_some() {
                        return Err("'--new' must follow '--old <target>'.".to_owned());
                    }
                    hunk.replacement = Some(consume_value(raw_args, &mut i, arg, inline_value)?);
                    true
                }
                "--replace-all" => {
                    let Some(ref mut hunk) = pending_hunk else {
                        return Err(
                            "'--replace-all' requires an active '--old <target>' hunk.".to_owned()
                        );
                    };
                    hunk.replace_all = true;
                    true
                }
                "--start-line" => {
                    let Some(ref mut hunk) = pending_hunk else {
                        return Err(
                            "'--start-line' requires an active '--old <target>' hunk.".to_owned()
                        );
                    };
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    hunk.start_line = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                "--end-line" => {
                    let Some(ref mut hunk) = pending_hunk else {
                        return Err(
                            "'--end-line' requires an active '--old <target>' hunk.".to_owned()
                        );
                    };
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    hunk.end_line = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                "--best-effort" => {
                    opts.best_effort = Some(true);
                    true
                }
                "--dry-run" => {
                    opts.dry_run = Some(true);
                    true
                }
                "--diff" => {
                    opts.diff = Some(true);
                    true
                }
                "--verify" => {
                    opts.verify = Some(consume_value(raw_args, &mut i, arg, inline_value)?);
                    true
                }
                "--verify-timeout" => {
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    opts.verify_timeout_sec = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                "--max-verify-chars" => {
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    opts.max_verify_chars = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                _ => false,
            },
        };

        if handled {
            i += 1;
            continue;
        }

        if arg.starts_with('-') {
            return Err(format!(
                "Unknown option '{raw_arg}' for '{}'.{} Valid flags: {}. Run with '--cli --help' for usage.",
                tool.as_str(),
                get_misused_flag_hint(tool, arg),
                valid_flags_hint(tool),
            ));
        }

        if tool == CliCanonicalTool::BatchSearch {
            let explicit = pending_type.is_some();
            let qt = pending_type.unwrap_or("text");
            push_scoped_query(
                &mut opts,
                qt,
                raw_arg.to_owned(),
                explicit,
                &mut pending_mods,
                &mut pending_type,
                &mut pending_path_flag,
            );
        } else {
            opts.positionals.push(raw_arg.to_owned());
        }
        i += 1;
    }

    if tool == CliCanonicalTool::ApplyEdits && !opts.show_help {
        flush_active_edit_file(
            &mut pending_hunk,
            &mut active_edit_path,
            &mut active_edit_hunks,
            &mut opts.inline_edits,
        )?;
    }

    let use_dash_dash = after_double_dash && !dash_dash_consumed;
    opts.trailing_search_type = if use_dash_dash {
        dash_dash_type
    } else {
        pending_type
    };
    opts.trailing_search_mods = if use_dash_dash {
        dash_dash_mods
    } else {
        pending_mods
    };

    if tool == CliCanonicalTool::BatchSearch
        && let Some(ref trailing_path) = opts.trailing_search_mods.path
        && !opts.search_queries.is_empty()
        && opts.search_queries.iter().all(|q| q.mods.path.is_some())
    {
        let trailing_flag = if use_dash_dash {
            dash_dash_path_flag.as_deref()
        } else {
            pending_path_flag.as_deref()
        }
        .unwrap_or("--path");
        let mut unique_paths: Vec<&str> = Vec::new();
        for q in &opts.search_queries {
            if let Some(p) = q.mods.path.as_deref()
                && !unique_paths.contains(&p)
            {
                unique_paths.push(p);
            }
        }
        let existing_desc = unique_paths
            .iter()
            .map(|p| format!("'{p}'"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "Cannot pass '{trailing_flag}' more than once in the same query scope (already set to {existing_desc}, got '{trailing_path}'). Each query accepts a single path — either repeat the query with its own --path (e.g. --path src --text foo --path data --text foo) or omit --path to search the whole --cwd."
        ));
    }

    Ok(opts)
}

async fn read_input_file_payload(
    input_file: &str,
    cwd_opt: Option<&str>,
    default_cwd: &Path,
    tool: CliCanonicalTool,
) -> Result<Map<String, Value>, String> {
    let trimmed_input = js_trim(input_file);
    let file_base_dir = cwd_opt.map(js_trim).filter(|s| !s.is_empty()).map_or_else(
        || default_cwd.to_path_buf(),
        |c| resolve_path(c, Some(default_cwd)),
    );
    let mut resolved_file = resolve_path(trimmed_input, Some(&file_base_dir));
    let fallback_file = resolve_path(trimmed_input, Some(default_cwd));
    if fallback_file != resolved_file
        && let Err(err) = tokio::fs::metadata(&resolved_file).await
        && err.kind() == std::io::ErrorKind::NotFound
        && tokio::fs::metadata(&fallback_file).await.is_ok()
    {
        resolved_file = fallback_file;
    }

    let pre_stat = tokio::fs::metadata(&resolved_file)
        .await
        .map_err(|err| err.to_string())?;
    if !pre_stat.is_file() {
        return Err(format!("--file path is not a regular file: {input_file}"));
    }
    if pre_stat.len() > u64::try_from(MAX_CLI_STDIN_BYTES).unwrap_or(u64::MAX) {
        return Err(format!(
            "--file payload exceeds {MAX_CLI_STDIN_BYTES} bytes limit"
        ));
    }

    let mut file = tokio::fs::File::open(&resolved_file).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::IsADirectory {
            format!("--file path is not a regular file: {input_file}")
        } else {
            err.to_string()
        }
    })?;
    let st = file.metadata().await.map_err(|err| err.to_string())?;
    if !st.is_file() {
        return Err(format!("--file path is not a regular file: {input_file}"));
    }
    if st.len() > u64::try_from(MAX_CLI_STDIN_BYTES).unwrap_or(u64::MAX) {
        return Err(format!(
            "--file payload exceeds {MAX_CLI_STDIN_BYTES} bytes limit"
        ));
    }

    let mut raw_buf = Vec::new();
    let mut chunk = vec![0u8; 65_536];
    loop {
        let n = file.read(&mut chunk).await.map_err(|err| err.to_string())?;
        if n == 0 {
            break;
        }
        if raw_buf.len().saturating_add(n) > MAX_CLI_STDIN_BYTES {
            return Err(format!(
                "--file payload exceeds {MAX_CLI_STDIN_BYTES} bytes limit"
            ));
        }
        if let Some(slice) = chunk.get(..n) {
            raw_buf.extend_from_slice(slice);
        }
    }

    if let Some(utf16) = detect_utf16_bom(&raw_buf) {
        return Err(format!(
            "--file payload is encoded as {}; save as UTF-8 (e.g. Set-Content -Encoding utf8 in PowerShell): {input_file}",
            utf16.label()
        ));
    }
    let decoded = String::from_utf8(raw_buf)
        .map_err(|_| format!("Invalid UTF-8 bytes in '--file' payload: {input_file}"))?;
    let stripped = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
    let file_text = js_trim(stripped);
    if file_text.is_empty() {
        return Err(format!("--file payload is empty: {input_file}"));
    }
    parse_json_payload(file_text, tool)
}

fn write_stderr_line(msg: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{msg}");
    let _ = stderr.flush();
}

fn emit_cli_result(
    tool: CliCanonicalTool,
    text: &str,
    is_error: bool,
    all_sections_failed: Option<bool>,
) -> u8 {
    {
        let mut stdout = std::io::stdout().lock();
        if text.ends_with('\n') {
            let _ = stdout.write_all(text.as_bytes());
        } else {
            let _ = writeln!(stdout, "{text}");
        }
        let _ = stdout.flush();
    }
    u8::from(should_cli_exit_non_zero(
        tool,
        text,
        is_error,
        all_sections_failed,
    ))
}

fn run_sync_outline_or_slice(
    tool: CliCanonicalTool,
    opts: ParsedCliOptions,
    json_input: Option<Map<String, Value>>,
    effective_cwd: &Path,
) -> Result<(String, bool, Option<bool>), u8> {
    let effective_cwd_str = effective_cwd.to_string_lossy().into_owned();
    match tool {
        CliCanonicalTool::QuickOutline => {
            let mut payload = if let Some(map) = json_input {
                map
            } else {
                if opts.positionals.is_empty() {
                    write_stderr_line(
                        "Error: 'outline' requires one or more file paths (e.g. --cli outline src/a.ts src/b.ts) or JSON input.",
                    );
                    return Err(1);
                }
                let mut map = Map::new();
                map.insert(
                    "paths".to_owned(),
                    Value::Array(opts.positionals.into_iter().map(Value::String).collect()),
                );
                map
            };
            payload.insert("cwd".to_owned(), Value::String(effective_cwd_str));
            if let Some(mode) = opts.outline_mode {
                payload.insert("mode".to_owned(), Value::String(mode.to_owned()));
            }
            if let Some(mc) = opts.max_chars {
                payload.insert("maxChars".to_owned(), json!(mc));
            }
            let res =
                crate::tools::read_slices::run_quick_outline_detailed(&payload, effective_cwd);
            Ok((res.text, res.is_error, Some(res.all_sections_failed)))
        }
        CliCanonicalTool::ReadSlices => {
            let mut payload = if let Some(map) = json_input {
                map
            } else {
                let mut auto_symbols = opts.symbol_specs;
                let mut line_ranges = Vec::new();
                for pos in opts.positionals {
                    let trimmed_pos = js_trim(&pos);
                    if trimmed_pos.contains("::")
                        || (trimmed_pos.contains('#')
                            && !re_is_match(LINE_RANGE_SUFFIX_RE.as_ref(), trimmed_pos))
                    {
                        auto_symbols.push(pos);
                    } else {
                        line_ranges.push(pos);
                    }
                }
                if line_ranges.is_empty()
                    && opts.outline_files.is_empty()
                    && auto_symbols.is_empty()
                {
                    write_stderr_line(
                        "Error: 'slice' requires lineRanges specs (e.g. src/a.ts:1-60), symbol specs (e.g. src/a.ts::fn), --outline <file>, --symbol <path::sym>, or JSON input.",
                    );
                    return Err(1);
                }
                let mut map = Map::new();
                if !opts.outline_files.is_empty() {
                    map.insert(
                        "outlines".to_owned(),
                        Value::Array(opts.outline_files.into_iter().map(Value::String).collect()),
                    );
                }
                if !auto_symbols.is_empty() {
                    map.insert(
                        "symbols".to_owned(),
                        Value::Array(auto_symbols.into_iter().map(Value::String).collect()),
                    );
                }
                if !line_ranges.is_empty() {
                    map.insert(
                        "lineRanges".to_owned(),
                        Value::Array(line_ranges.into_iter().map(Value::String).collect()),
                    );
                }
                map
            };
            payload.insert("cwd".to_owned(), Value::String(effective_cwd_str));
            if let Some(mc) = opts.max_chars {
                payload.insert("maxChars".to_owned(), json!(mc));
            }
            let res = crate::tools::read_slices::run_read_slices_detailed(&payload, effective_cwd);
            Ok((res.text, res.is_error, Some(res.all_sections_failed)))
        }
        _ => Err(1),
    }
}

/// Fast synchronous front-door for `--cli` invocations that need no async runtime
/// (`--help`, parse errors, and shorthand/`--json`/`--json-b64` `outline` / `slice`).
/// Returns `None` when async execution (`search`, `edit`, `check`, `--stdin`, `--from-file`) is needed.
pub(crate) fn try_run_sync_cli(args: &[String]) -> Option<u8> {
    let cmd_arg = args.first().map(String::as_str);
    if matches!(cmd_arg, None | Some("" | "--help" | "-h" | "help")) {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{}", format_cli_usage());
        let _ = stdout.flush();
        return Some(0);
    }
    let cmd_str = cmd_arg?;
    let rest = args.get(1..).unwrap_or(&[]);
    let Some(tool) = resolve_cli_tool_alias(Some(cmd_str)) else {
        let hint = unknown_command_hint(cmd_str).map_or_else(String::new, |h| format!(" {h}"));
        write_stderr_line(&format!(
            "Error: unknown --cli command '{cmd_str}'.{hint} Expected one of: search, outline, slice, edit, check (or --help)."
        ));
        return Some(1);
    };
    let opts = match parse_tool_flags(tool, rest) {
        Ok(opts) => opts,
        Err(msg) => {
            write_stderr_line(&format!("Error: {msg}"));
            return Some(1);
        }
    };
    if opts.show_help {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{}", format_cli_usage());
        let _ = stdout.flush();
        return Some(0);
    }
    if let Some(ref cwd) = opts.cwd
        && js_trim(cwd).is_empty()
    {
        write_stderr_line("Error: '--cwd' must be a non-empty directory path.");
        return Some(1);
    }
    if !matches!(
        tool,
        CliCanonicalTool::QuickOutline | CliCanonicalTool::ReadSlices
    ) {
        return None;
    }
    if opts.input_file.is_some() || opts.explicit_stdin {
        return None;
    }
    let has_shorthand_args = !opts.positionals.is_empty()
        || !opts.outline_files.is_empty()
        || !opts.symbol_specs.is_empty();
    let inline_json_sources =
        usize::from(opts.json_raw.is_some()) + usize::from(opts.json_b64_raw.is_some());
    if !has_shorthand_args && inline_json_sources == 0 {
        return None;
    }
    if inline_json_sources > 1 {
        write_stderr_line(
            "Error: Cannot combine '--json', '--file'/'--from-file', and '--stdin' (or '--json-b64').",
        );
        return Some(1);
    }
    if inline_json_sources > 0 && has_shorthand_args {
        write_stderr_line(
            "Error: Cannot combine JSON input ('--json'/'--json-b64'/'--file'/'--from-file'/'--stdin') with positional arguments or shorthand query/outline/edit flags.",
        );
        return Some(1);
    }
    let json_input = if let Some(ref raw) = opts.json_raw {
        let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        match parse_json_payload(stripped, tool) {
            Ok(v) => Some(v),
            Err(msg) => {
                write_stderr_line(&format!("Error: {msg}"));
                return Some(1);
            }
        }
    } else if let Some(ref raw) = opts.json_b64_raw {
        match decode_json_base64_payload(raw, tool) {
            Ok(v) => Some(v),
            Err(msg) => {
                write_stderr_line(&format!("Error: {msg}"));
                return Some(1);
            }
        }
    } else {
        None
    };
    if let Some(ref map) = json_input
        && let Some(cwd_val) = map.get("cwd")
        && !cwd_val.is_null()
        && !cwd_val.is_string()
    {
        write_stderr_line("Error: 'cwd' in JSON input must be a string.");
        return Some(1);
    }
    let default_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let json_cwd = json_input
        .as_ref()
        .and_then(|m| m.get("cwd"))
        .and_then(Value::as_str)
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let raw_cwd = opts
        .cwd
        .as_deref()
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or(json_cwd);
    let effective_cwd = raw_cwd.as_deref().map_or_else(
        || default_cwd.clone(),
        |c| resolve_path(c, Some(&default_cwd)),
    );
    match run_sync_outline_or_slice(tool, opts, json_input, &effective_cwd) {
        Ok((text, is_error, all_sections_failed)) => {
            Some(emit_cli_result(tool, &text, is_error, all_sections_failed))
        }
        Err(code) => Some(code),
    }
}

/// Execute `agy-fast --cli <args...>` and return the process exit status code.
pub async fn run_agy_fast_cli(args: &[String]) -> u8 {
    let default_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cmd_arg = args.first().map(String::as_str);
    if matches!(cmd_arg, None | Some("" | "--help" | "-h" | "help")) {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{}", format_cli_usage());
        let _ = stdout.flush();
        return 0;
    }

    let Some(cmd_str) = cmd_arg else {
        return 0;
    };
    let rest = args.get(1..).unwrap_or(&[]);
    let Some(tool) = resolve_cli_tool_alias(Some(cmd_str)) else {
        let hint = unknown_command_hint(cmd_str).map_or_else(String::new, |h| format!(" {h}"));
        write_stderr_line(&format!(
            "Error: unknown --cli command '{cmd_str}'.{hint} Expected one of: search, outline, slice, edit, check (or --help)."
        ));
        return 1;
    };

    let opts = match parse_tool_flags(tool, rest) {
        Ok(opts) => opts,
        Err(msg) => {
            write_stderr_line(&format!("Error: {msg}"));
            return 1;
        }
    };

    if opts.show_help {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{}", format_cli_usage());
        let _ = stdout.flush();
        return 0;
    }

    if let Some(ref cwd) = opts.cwd
        && js_trim(cwd).is_empty()
    {
        write_stderr_line("Error: '--cwd' must be a non-empty directory path.");
        return 1;
    }

    let has_shorthand_args = !opts.positionals.is_empty()
        || !opts.search_queries.is_empty()
        || !opts.outline_files.is_empty()
        || opts.trailing_search_type.is_some()
        || !opts.trailing_search_mods.is_empty()
        || !opts.symbol_specs.is_empty()
        || !opts.inline_edits.is_empty();

    let explicit_json_sources = usize::from(opts.json_raw.is_some())
        + usize::from(opts.json_b64_raw.is_some())
        + usize::from(opts.input_file.is_some())
        + usize::from(opts.explicit_stdin);

    let json_input_res: Result<Option<Map<String, Value>>, String> = async {
        if explicit_json_sources > 1 {
            return Err(
                "Cannot combine '--json', '--file'/'--from-file', and '--stdin' (or '--json-b64')."
                    .to_owned(),
            );
        }
        if explicit_json_sources > 0 && has_shorthand_args {
            return Err(
                "Cannot combine JSON input ('--json'/'--json-b64'/'--file'/'--from-file'/'--stdin') with positional arguments or shorthand query/outline/edit flags."
                    .to_owned(),
            );
        }
        if let Some(ref raw) = opts.json_raw {
            let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
            Ok(Some(parse_json_payload(stripped, tool)?))
        } else if let Some(ref raw) = opts.json_b64_raw {
            Ok(Some(decode_json_base64_payload(raw, tool)?))
        } else if let Some(ref file) = opts.input_file {
            Ok(Some(
                read_input_file_payload(file, opts.cwd.as_deref(), &default_cwd, tool).await?,
            ))
        } else if opts.explicit_stdin || !has_shorthand_args {
            let raw_stdin = read_stdin_text(opts.explicit_stdin).await?;
            let stripped = raw_stdin.strip_prefix('\u{feff}').unwrap_or(&raw_stdin);
            let trimmed = js_trim(stripped);
            if !trimmed.is_empty() {
                Ok(Some(parse_json_payload(trimmed, tool)?))
            } else if opts.explicit_stdin {
                Err("'--stdin' was specified but stdin is empty.".to_owned())
            } else {
                Ok(None)
            }
        } else {
            Ok(None)
        }
    }
    .await;

    let json_input = match json_input_res {
        Ok(val) => val,
        Err(msg) => {
            write_stderr_line(&format!("Error: {msg}"));
            return 1;
        }
    };

    if let Some(ref map) = json_input
        && let Some(cwd_val) = map.get("cwd")
        && !cwd_val.is_null()
        && !cwd_val.is_string()
    {
        write_stderr_line("Error: 'cwd' in JSON input must be a string.");
        return 1;
    }

    let json_cwd = json_input
        .as_ref()
        .and_then(|m| m.get("cwd"))
        .and_then(Value::as_str)
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let raw_cwd = opts
        .cwd
        .as_deref()
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or(json_cwd);
    let effective_cwd = raw_cwd.as_deref().map_or_else(
        || default_cwd.clone(),
        |c| resolve_path(c, Some(&default_cwd)),
    );
    let effective_cwd_str = effective_cwd.to_string_lossy().into_owned();

    let (text, is_error, all_sections_failed): (String, bool, Option<bool>) = match tool {
        CliCanonicalTool::BatchSearch => {
            let mut payload = if let Some(map) = json_input {
                map
            } else {
                let mut queries: Vec<CliSearchQuery> = opts
                    .search_queries
                    .into_iter()
                    .enumerate()
                    .map(|(idx, mut q)| {
                        if let Some(tt) = opts.trailing_search_type
                            && opts.implicit_type_query_indices.contains(&idx)
                        {
                            q.query_type = tt;
                        }
                        q
                    })
                    .collect();
                for pat in opts.positionals {
                    queries.push(CliSearchQuery::new(
                        opts.trailing_search_type.unwrap_or("text"),
                        pat,
                    ));
                }
                for q in &mut queries {
                    q.apply_modifiers(&opts.trailing_search_mods);
                }
                if queries.is_empty() {
                    write_stderr_line(
                        "Error: 'search' requires at least one query (--text/--regex/--symbol/--related/--glob/--fuzzy/--git/--pattern, --json, --file, or JSON on stdin).",
                    );
                    return 1;
                }
                let mut map = Map::new();
                map.insert(
                    "queries".to_owned(),
                    Value::Array(queries.iter().map(CliSearchQuery::to_json).collect()),
                );
                map
            };
            payload.insert("cwd".to_owned(), Value::String(effective_cwd_str));
            if let Some(mc) = opts.max_chars {
                payload.insert("maxChars".to_owned(), json!(mc));
            }
            let res = crate::tools::batch_search::run_batch_search(&payload, &effective_cwd).await;
            (res.text, res.is_error, None)
        }
        CliCanonicalTool::QuickOutline | CliCanonicalTool::ReadSlices => {
            match run_sync_outline_or_slice(tool, opts, json_input, &effective_cwd) {
                Ok(res) => res,
                Err(code) => return code,
            }
        }
        CliCanonicalTool::ApplyEdits => {
            if !opts.inline_edits.is_empty()
                && let Some(first_pos) = opts.positionals.first()
            {
                write_stderr_line(&format!(
                    "Error: Unexpected positional argument '{first_pos}' for 'edit'. Pass target file via '--path <file>'."
                ));
                return 1;
            }
            if json_input.is_none() && opts.inline_edits.is_empty() {
                write_stderr_line(
                    "Error: 'edit' requires inline flags (--path <file> --old <target> --new <replacement>) or JSON input via --from-file <edits.json>, --json '<json>', --json-b64 <base64>, or --stdin (e.g. {\"edits\":[...],\"bestEffort\":true}).",
                );
                return 1;
            }
            let effective_max_verify_chars = opts
                .max_verify_chars
                .or_else(|| opts.max_chars.map(|v| v.clamp(300, 7500)));
            let mut payload = if let Some(map) = json_input {
                map
            } else {
                let mut map = Map::new();
                map.insert(
                    "edits".to_owned(),
                    Value::Array(
                        opts.inline_edits
                            .iter()
                            .map(InlineEditFileSpec::to_json)
                            .collect(),
                    ),
                );
                map
            };
            payload.insert("cwd".to_owned(), Value::String(effective_cwd_str));
            if let Some(be) = opts.best_effort {
                payload.insert("bestEffort".to_owned(), Value::Bool(be));
            }
            if let Some(dr) = opts.dry_run {
                payload.insert("dryRun".to_owned(), Value::Bool(dr));
            }
            if let Some(diff) = opts.diff {
                payload.insert("diff".to_owned(), Value::Bool(diff));
            }
            if let Some(verify) = opts.verify {
                payload.insert("verify".to_owned(), Value::String(verify));
            }
            if let Some(vt) = opts.verify_timeout_sec {
                payload.insert("verifyTimeoutSec".to_owned(), json!(vt));
            }
            if let Some(mvc) = effective_max_verify_chars {
                payload.insert("maxVerifyChars".to_owned(), json!(mvc));
            }
            let res = crate::tools::apply_edits::run_apply_edits(&payload, &effective_cwd).await;
            (res.text, res.is_error, None)
        }
        CliCanonicalTool::RunChecks => {
            let mut payload = if let Some(map) = json_input {
                map
            } else {
                if opts.positionals.is_empty() {
                    write_stderr_line(
                        "Error: 'check' requires one or more shell command strings (e.g. --cli check \"npm run typecheck\" \"npm test\") or JSON input.",
                    );
                    return 1;
                }
                let mut map = Map::new();
                map.insert(
                    "commands".to_owned(),
                    Value::Array(
                        opts.positionals
                            .into_iter()
                            .map(|command| json!({ "command": command }))
                            .collect(),
                    ),
                );
                map
            };
            payload.insert("cwd".to_owned(), Value::String(effective_cwd_str));
            if let Some(om) = opts.output_mode {
                payload.insert("outputMode".to_owned(), Value::String(om.to_owned()));
            }
            if let Some(c) = opts.concurrency {
                payload.insert("concurrency".to_owned(), json!(c));
            }
            if let Some(t) = opts.timeout_sec {
                payload.insert("timeoutSec".to_owned(), json!(t));
            }
            if let Some(ff) = opts.fail_fast {
                payload.insert("failFast".to_owned(), Value::Bool(ff));
            }
            if let Some(mc) = opts.max_chars {
                payload.insert("maxChars".to_owned(), json!(mc));
            }
            let res = crate::tools::run_checks::run_checks(&payload, &effective_cwd).await;
            (res.text, res.is_error, None)
        }
    };

    emit_cli_result(tool, &text, is_error, all_sections_failed)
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
}

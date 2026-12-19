//! Port of `src/benchmark-core.ts`.
//!
//! Offline Antigravity transcript JSONL parsing, tool/CLI call classification,
//! logical-op packing metrics, cache-miss attribution, diagnostics, and markdown formatters.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

use base64::Engine;
use indexmap::IndexMap;
use jiff::Timestamp;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::utils::fs_utils::resolve_path;
use crate::utils::symbol_shorthand::split_symbol_shorthand_spec;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscriptToolCall {
    pub id: Option<Value>,
    pub call_id: Option<Value>,
    pub tool_call_id: Option<Value>,
    pub name: Option<String>,
    pub args: Option<Value>,
    pub arguments: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedTranscriptFile {
    pub path: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyzeOptions {
    pub recent: Option<usize>,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub concurrency: Option<usize>,
    pub skipped_files: Vec<SkippedTranscriptFile>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscriptMedia {
    pub mime_type: Option<String>,
    pub uri: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscriptStep {
    pub step_index: Option<Value>,
    pub id: Option<Value>,
    pub call_id: Option<Value>,
    pub tool_call_id: Option<Value>,
    pub source: Option<String>,
    #[serde(rename = "type")]
    pub step_type: Option<String>,
    pub status: Option<String>,
    pub error: Option<Value>,
    pub created_at: Option<String>,
    pub model: Option<String>,
    pub input_tokens: Option<Value>,
    pub cache_read_tokens: Option<Value>,
    pub output_tokens: Option<Value>,
    pub thinking: Option<Value>,
    pub response: Option<Value>,
    pub tool_calls: Option<Vec<TranscriptToolCall>>,
    pub content: Option<Value>,
    pub media: Option<Vec<TranscriptMedia>>,
}

#[derive(Debug, Clone)]
pub struct LoadedSession {
    pub steps: Vec<TranscriptStep>,
    pub full_steps: Option<Vec<TranscriptStep>>,
}

impl LoadedSession {
    #[must_use]
    pub fn new(steps: Vec<TranscriptStep>) -> Self {
        Self {
            steps,
            full_steps: None,
        }
    }

    #[must_use]
    pub fn identity_steps(&self) -> &[TranscriptStep] {
        self.full_steps.as_deref().unwrap_or(&self.steps)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionKind {
    Main,
    Subagent,
    Swarm,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheMissAttribution {
    pub total: u64,
    pub plan_mode_switch: u64,
    pub model_switch: u64,
    pub error_retry: u64,
    pub active_slow_gap: u64,
    pub idle_or_wait_gap: u64,
    pub async_wakeup_fast: u64,
    pub fast_replica_or_prefix_miss: u64,
    pub compaction_resets: u64,
    pub context_dilution_turns: u64,
    pub sustained_collapse_runs: u64,
    pub sustained_collapse_turns: u64,
    pub max_consecutive_misses: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkMetrics {
    pub sessions: u64,
    pub main_sessions: u64,
    pub subagent_sessions: u64,
    pub sessions_with_agy_fast: u64,
    pub sessions_with_snapshot: u64,
    pub llm_turns: u64,
    pub tool_turns: u64,
    pub total_tool_calls: u64,
    pub total_logical_ops: u64,
    pub agy_fast_logical_ops: u64,
    pub avg_agy_fast_packing: f64,
    pub turns_per_10_logical_ops: f64,
    pub single_tool_turn_ratio: f64,
    pub consecutive_single_chains_extra_turns: u64,
    pub active_time_sec: f64,
    pub llm_time_sec: f64,
    pub stream_wait_sec: f64,
    pub tool_exec_time_sec: f64,
    pub total_output_tokens: u64,
    pub effective_tps: f64,
    pub edit_file_calls: u64,
    pub redundant_same_turn_edit_file_calls: u64,
    pub run_command_calls: u64,
    pub readonly_search_run_command_calls: u64,
    pub agy_fast_tool_calls: IndexMap<String, u64>,
    pub agy_eager_calls: u64,
    pub agy_lazy_calls: u64,
    pub agy_cli_calls: u64,
    pub run_checks_full_mode_calls: u64,
    pub run_checks_full_mode_build_test_calls: u64,
    pub run_checks_full_mode_readonly_calls: u64,
    pub run_checks_single_command_calls: u64,
    pub mcp_spill_calls: u64,
    pub agy_truncated_calls: u64,
    pub agy_max_results_capped_calls: u64,
    pub agy_error_calls: u64,
    pub agy_verify_failed_calls: u64,
    pub agy_unpaired_result_calls: u64,
    pub agy_corrupted_arg_calls: u64,
    pub agy_corrupted_arg_wasted_sec: f64,
    pub agy_corrupted_arg_wasted_out_tokens: u64,
    pub swarm_worker_sessions: u64,
    pub swarm_worker_sessions_with_agy_fast: u64,
    pub multi_mcp_turns: u64,
    pub multi_same_mcp_turns: u64,
    pub multi_diff_mcp_turns: u64,
    pub multi_run_command_turns: u64,
    pub media_loaded_count: u64,
    pub user_media_count: u64,
    pub tool_media_count: u64,
    pub multimodal_high_ctx_turns: u64,
    pub multimodal_high_ctx_user_only_turns: u64,
    pub multimodal_high_ctx_tool_turns: u64,
    pub avg_context_tokens: u64,
    pub first_turn_context_avg_tokens: u64,
    pub first_turn_context_median_tokens: u64,
    pub over150k_context_ratio: f64,
    pub over300k_context_ratio: f64,
    pub empty_thinking_summary_ratio: f64,
    pub estimated_thinking_median_tokens: u64,
    pub estimated_thinking_mean_tokens: u64,
    pub empty_summary_with_hidden_thinking_ratio: f64,
    pub solo_ui_progress_turns: u64,
    pub avg_cache_hit_rate: f64,
    pub over60s_gap_ratio: f64,
    pub long_sse60s_turns: u64,
    pub long_sse120s_turns: u64,
    pub network_error_count: u64,
    pub cache_miss_attribution: CacheMissAttribution,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSplitBucket {
    pub overall: BenchmarkMetrics,
    pub with_agy_fast: BenchmarkMetrics,
    pub without_agy_fast: BenchmarkMetrics,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSplitByKind {
    pub main: UsageSplitBucket,
    pub subagent: UsageSplitBucket,
    pub swarm: UsageSplitBucket,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSplitMetrics {
    pub overall: BenchmarkMetrics,
    pub with_agy_fast: BenchmarkMetrics,
    pub without_agy_fast: BenchmarkMetrics,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_session_kind: Option<UsageSplitByKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchmarkDiagnostic {
    pub code: &'static str,
    pub severity: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CompareLabels<'a> {
    pub title: Option<&'a str>,
    pub before: Option<&'a str>,
    pub after: Option<&'a str>,
}

const DEFAULT_TRANSCRIPT_READ_CONCURRENCY: usize = 8;
const MAX_TRANSCRIPT_READ_CONCURRENCY: usize = 32;
const MAX_TRANSCRIPT_LINE_BYTES: usize = 4 * 1024 * 1024;

const BLOCKING_TOOLS: &[&str] = &[
    "ask_question",
    "swarm_wait",
    "schedule",
    "manage_subagents",
    "wait_for_subagents",
];
const UI_PROGRESS_TOOLS: &[&str] = &["update_focus", "update_steps"];
const PLAN_MODE_TOOLS: &[&str] = &["enter_plan_mode", "exit_plan_mode"];
const READONLY_SIMPLE_CMDS: &[&str] = &[
    "rg",
    "grep",
    "egrep",
    "fgrep",
    "ls",
    "tree",
    "wc",
    "head",
    "tail",
    "cat",
    "stat",
    "file",
    "get-childitem",
    "gci",
    "select-string",
    "sls",
    "get-content",
    "gc",
    "test-path",
];
const BENIGN_GLUE_CMDS: &[&str] = &[
    "cd", "true", ":", "echo", "printf", "pwd", "sort", "uniq", "cut", "tr", "nl", "column", "rev",
    "paste", "fold", "basename", "dirname", "less", "more",
];
const FIND_MUTATING_ARGS: &[&str] = &[
    "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf", "-fls",
];
const FD_MUTATING_ARGS: &[&str] = &["-x", "--exec", "-X", "--exec-batch"];
const GIT_GLOBAL_VALUE_FLAGS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--super-prefix",
    "--config-env",
];
const GIT_GLOBAL_BOOL_FLAGS: &[&str] = &[
    "--no-pager",
    "-P",
    "--paginate",
    "-p",
    "--bare",
    "--no-replace-objects",
    "--literal-pathspecs",
    "--glob-pathspecs",
    "--noglob-pathspecs",
    "--icase-pathspecs",
    "--no-optional-locks",
];
const GIT_ALWAYS_READONLY_SUBCMDS: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "rev-parse",
    "ls-files",
    "grep",
    "blame",
    "shortlog",
    "describe",
    "ls-tree",
    "cat-file",
    "rev-list",
    "show-ref",
    "for-each-ref",
    "name-rev",
    "merge-base",
    "check-ignore",
];
const GIT_BRANCH_VALUE_FLAGS: &[&str] = &[
    "--contains",
    "--no-contains",
    "--merged",
    "--no-merged",
    "--points-at",
    "--sort",
    "--format",
];
const KNOWN_SYSTEM_BIN_PREFIXES: &[&str] = &[
    "/bin/",
    "/usr/bin/",
    "/usr/local/bin/",
    "/opt/homebrew/bin/",
];
const ALWAYS_SKIP_DIRS: &[&str] = &["chunks", "node_modules", ".git"];
const BRAIN_SKIP_DIRS: &[&str] = &[
    "scratch",
    "swarm",
    "media",
    ".tempmediaStorage",
    ".user_uploaded",
    "browser_sandbox",
    "browser_evidence",
];
const SYSTEM_GENERATED_SKIP_DIRS: &[&str] = &["steps", "messages", "tasks"];

const CLI_CHECK_VALUE_FLAGS: &[&str] = &[
    "--cwd",
    "--max-chars",
    "--json",
    "--json-b64",
    "--file",
    "--from-file",
    "--output-mode",
    "--concurrency",
    "--timeout",
];
const CLI_SEARCH_QUERY_FLAGS: &[&str] = &[
    "--text",
    "-t",
    "--regex",
    "-r",
    "--symbol",
    "-s",
    "--related",
    "--glob",
    "-g",
    "--fuzzy",
    "-f",
    "--git",
    "--pattern",
    "--query",
    "-q",
];
const CLI_SEARCH_VALUE_FLAGS: &[&str] = &[
    "--text",
    "-t",
    "--regex",
    "-r",
    "--symbol",
    "-s",
    "--related",
    "--glob",
    "-g",
    "--fuzzy",
    "-f",
    "--git",
    "--pattern",
    "--query",
    "-q",
    "--cwd",
    "--max-chars",
    "--json",
    "--json-b64",
    "--file",
    "--from-file",
    "--type",
    "--path",
    "--paths",
    "-p",
    "--file-type",
    "--glob-filter",
    "--output-mode",
    "--sort-by",
    "--context",
    "-C",
    "--max-results",
];
const CLI_EDIT_VALUE_FLAGS: &[&str] = &[
    "--cwd",
    "--max-chars",
    "--json",
    "--json-b64",
    "--file",
    "--from-file",
    "--path",
    "--old",
    "--new",
    "--start-line",
    "--end-line",
    "--verify",
    "--verify-timeout",
    "--max-verify-chars",
];
const CLI_SLICE_VALUE_FLAGS: &[&str] = &[
    "--cwd",
    "--max-chars",
    "--json",
    "--json-b64",
    "--file",
    "--from-file",
    "--outline",
    "-o",
    "--symbol",
    "-s",
];
const CLI_OUTLINE_VALUE_FLAGS: &[&str] = &[
    "--cwd",
    "--max-chars",
    "--json",
    "--json-b64",
    "--file",
    "--from-file",
    "--mode",
];

static NETWORK_DISCONNECT_ERROR_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)broken pipe|stream (?:was )?interrupted|tls handshake timeout|oauth2\.googleapis\.com/token[^\n]*eof|stream reading error|connection reset by peer|\beconnreset\b|context deadline exceeded|i/o timeout|socket hang up|use of closed network connection|\b(?:http2|http/2)[^\n]*(?:goaway|rst_stream)|(?:stream|connection|http|api|network|request|response|transport|proxy|tls|read|write|client|server)[^\n]*(?:unexpected eof|:\s*eof\b)").ok()
});
static PLAN_MODE_NOTICE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\[plan review(?: due)?\]|Plan mode is (?:on|off):").ok());
static NULL_REDIRECT_TARGET_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:/dev/null|nul|\$null)$").ok());
static AGY_FAST_TOOL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?:^|[_:./-])(batch_search|apply_edits|read_slices|quick_outline|run_checks)$")
        .ok()
});
static TRUNCATED_MARKER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"<truncated \d+ bytes>").ok());
static TRUNCATED_STRIP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\r?\n?<truncated \d+ bytes>\r?\n?").ok());
static ENV_NAME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").ok());
static FD_TARGET_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^(?:\d+|-)$").ok());
static GIT_TAG_N_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^-n\d*$").ok());
static BARE_REDIRECT_OP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:\d*(?:>>?|<<-?|<>|<<<|[<>]&)|&>>?)$").ok());
static ANY_REDIRECT_TOKEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:\d*[<>]|&>)").ok());
static ENV_ASSIGN_TOKEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").ok());
static FAST_SERVER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[_:/-])fast$").ok());
static AGY_FAST_SERVER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)agy-fast").ok());
static LINE_RANGE_HEAD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^L?\d+").ok());
static LINE_RANGE_TAIL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r":\d+(?:-\d+)?(?:\s*,\s*\d+(?:-\d+)?)*$").ok());
static RUN_CHECKS_BUILD_TEST_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[\s;&|()])(?:(?:npm|pnpm|yarn|bun)\s+(?:run\s+|exec\s+)?(?:test|build|typecheck|lint|check|smoke|validate|verify|bench\w*|pack\w*)\b|(?:npx|pnpm\s+exec|bunx)\s+(?:tsc|vue-tsc|vitest|jest|mocha|eslint|biome|oxlint|prettier|tsx|playwright|cypress)\b|(?:tsc|vue-tsc|vitest|jest|mocha|pytest|mypy|ruff|eslint|biome|oxlint|flake8|mvn|gradle|\./gradlew|xcodebuild)\b|cargo\s+(?:test|check|build|clippy|fmt)\b|go\s+(?:test|build|vet)\b|swift\s+(?:build|test)\b|dotnet\s+(?:build|test)\b|node\s+(?:--test|--check)\b|make\s+(?:test|check|build)\b)").ok()
});
static B64_VALID_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9+/_-]+={0,2}$").ok());
static SUBAGENT_MESSAGE_SENDER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\[Message\]\s[^\r\n]*\bsender=([^\s\]]+)").ok());
static HOST_METADATA_PREFIX_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:Created At|Completed At):[^\r\n]*(?:\r?\n|$)|\r?\n)+").ok()
});
static HOST_SPILL_FIRST_LINE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:The output was large and was saved to:|(?:The (?:tool's |command's )?|Tool |Command )?output was truncated\b[^\r\n]*output\.txt)").ok()
});
static HOST_SPILL_MULTILINE_HEAD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:The (?:tool's |command's )?|Tool |Command )?output was truncated\b").ok()
});
static AGY_BUDGET_TRUNCATED_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|\n)\.\.\.\s*\[truncated:").ok());
static AGY_MAX_RESULTS_CAPPED_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|\n)\.\.\.\s*\[truncated(?: at \d+|; showing )").ok());
static AGY_ERROR_HEAD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:Encountered error in step execution|Error invalid tool call|Partial edit applied|Atomic edit aborted)\b").ok()
});
static AGY_VERIFY_FAILED_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|\n)Verify \[(?:FAIL\b|TIMEOUT\b|ERROR\b)").ok());
static CLI_EXIT_CODE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^Command exited with code (\d+)\.\s*(?:\r?\n)+(?:Command output:\r?\n)?").ok()
});
static CLI_CHECKS_SUMMARY_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^Checks:\s+\d+/\d+\s+passed,").ok());
static BIN_EXT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\.(?:exe|cmd|bat|ps1)$").ok());

fn re_is_match(re: &LazyLock<Option<Regex>>, text: &str) -> bool {
    re.as_ref().is_some_and(|r| r.is_match(text))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "metric counts are small integers and ratios are displayed to 1-2 decimal places"
)]
fn u64_to_f64(n: u64) -> f64 {
    n as f64
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "token counts are non-negative finite values rounded before casting"
)]
fn non_neg_f64_to_u64(n: f64) -> u64 {
    if !n.is_finite() || n <= 0.0 {
        0
    } else {
        n.round() as u64
    }
}

fn value_to_non_neg_f64(val: Option<&Value>) -> f64 {
    let Some(v) = val else {
        return 0.0;
    };
    let num = match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    if num.is_finite() && num > 0.0 {
        num.min(1e15)
    } else {
        0.0
    }
}

fn value_to_i64_index(val: Option<&Value>) -> Option<i64> {
    let Value::Number(n) = val? else {
        return None;
    };
    n.as_i64()
}

fn value_as_non_empty_str(val: Option<&Value>) -> Option<&str> {
    let s = val?.as_str()?.trim();
    (!s.is_empty()).then_some(s)
}

fn serialize_error_field(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn has_network_disconnect_error(error: Option<&Value>, content: Option<&Value>) -> bool {
    let err_str = serialize_error_field(error);
    let trimmed = err_str.trim();
    let has_meaningful = !trimmed.is_empty() && trimmed != "{}" && trimmed != "[]";
    let target = if has_meaningful {
        err_str
    } else {
        serialize_error_field(content)
    };
    !target.is_empty() && re_is_match(&NETWORK_DISCONNECT_ERROR_RE, &target)
}

#[must_use]
pub fn parse_time_ms(iso: Option<&str>) -> Option<i64> {
    let raw = iso?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(ts) = raw.parse::<Timestamp>() {
        return Some(ts.as_millisecond());
    }
    super::parse_time_filter(raw, super::ParseTimeFilterOptions::default())
}

fn unescape_truncated_json_inner(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars.get(i).copied().unwrap_or('\0');
        if ch == '\\'
            && let Some(&nxt) = chars.get(i + 1)
        {
            if nxt == 'u' && i + 6 <= chars.len() {
                let hex_str: String = chars.get(i + 2..i + 6).into_iter().flatten().collect();
                if let Ok(code) = u32::from_str_radix(&hex_str, 16)
                    && let Some(decoded) = char::from_u32(code)
                {
                    out.push(decoded);
                    i += 6;
                    continue;
                }
            }
            match nxt {
                'n' => {
                    out.push('\n');
                    i += 2;
                    continue;
                }
                'r' => {
                    out.push('\r');
                    i += 2;
                    continue;
                }
                't' => {
                    out.push('\t');
                    i += 2;
                    continue;
                }
                'b' => {
                    out.push('\u{0008}');
                    i += 2;
                    continue;
                }
                'f' => {
                    out.push('\u{000c}');
                    i += 2;
                    continue;
                }
                '"' | '\\' | '/' => {
                    out.push(nxt);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn unwrap_json_string(val: Option<&Value>) -> String {
    let Some(Value::String(s)) = val else {
        return String::new();
    };
    let trimmed = s.trim();
    if trimmed.len() >= 2
        && trimmed.starts_with('"')
        && trimmed.ends_with('"')
        && let Ok(Value::String(parsed)) = serde_json::from_str::<Value>(trimmed)
    {
        return parsed;
    }
    if trimmed.starts_with('"') && re_is_match(&TRUNCATED_MARKER_RE, trimmed) {
        let mut inner = trimmed.strip_prefix('"').unwrap_or(trimmed);
        inner = inner.strip_suffix('"').unwrap_or(inner);
        let without_markers = if let Some(re) = TRUNCATED_STRIP_RE.as_ref() {
            re.replace_all(inner, " ").into_owned()
        } else {
            inner.to_string()
        };
        return unescape_truncated_json_inner(&without_markers);
    }
    s.clone()
}

fn get_call_args(call: &TranscriptToolCall) -> Option<Map<String, Value>> {
    let raw = call.args.as_ref().or(call.arguments.as_ref())?;
    match raw {
        Value::String(s) => match serde_json::from_str::<Value>(s).ok()? {
            Value::Object(map) => Some(map),
            _ => None,
        },
        Value::Object(map) => Some(map.clone()),
        _ => None,
    }
}

fn get_command_string(args: Option<&Map<String, Value>>) -> String {
    let Some(map) = args else {
        return String::new();
    };
    let val = map
        .get("CommandLine")
        .or_else(|| map.get("commandLine"))
        .or_else(|| map.get("command"))
        .or_else(|| map.get("cmd"));
    unwrap_json_string(val)
}

fn get_target_path(args: Option<&Map<String, Value>>) -> String {
    let Some(map) = args else {
        return String::new();
    };
    let val = map
        .get("Path")
        .or_else(|| map.get("path"))
        .or_else(|| map.get("TargetFile"))
        .or_else(|| map.get("targetFile"))
        .or_else(|| map.get("file_path"))
        .or_else(|| map.get("filePath"));
    unwrap_json_string(val)
}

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

fn parse_safe_shell_segments(cmd: &str) -> Option<Vec<Vec<ShellToken>>> {
    let chars: Vec<char> = cmd.chars().collect();
    let len = chars.len();
    let mut segments: Vec<Vec<ShellToken>> = Vec::new();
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
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            i += 1;
            continue;
        }
        if ch == '|' {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            i += if chars.get(i + 1).copied() == Some('|') {
                2
            } else {
                1
            };
            continue;
        }
        if ch == '&' {
            if chars.get(i + 1).copied() == Some('&') {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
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

    if !current.is_empty() {
        segments.push(current);
    }
    Some(segments)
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

fn is_readonly_search_shell(cmd: &str) -> bool {
    if cmd.trim().is_empty() {
        return false;
    }
    let Some(segments) = parse_safe_shell_segments(cmd) else {
        return false;
    };
    if segments.is_empty() {
        return false;
    }
    let mut has_readonly = false;
    for seg in &segments {
        match classify_shell_segment(seg) {
            ShellSegmentKind::Other => return false,
            ShellSegmentKind::ReadonlySearch => has_readonly = true,
            ShellSegmentKind::BenignGlue => {}
        }
    }
    has_readonly
}

enum ParsedJsonlLine {
    Empty,
    Step(Box<TranscriptStep>),
    Malformed,
}

fn parse_transcript_jsonl_line(raw_line: &str) -> ParsedJsonlLine {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return ParsedJsonlLine::Empty;
    }
    if !trimmed.starts_with('{') {
        return ParsedJsonlLine::Malformed;
    }
    match serde_json::from_str::<TranscriptStep>(trimmed) {
        Ok(step) => ParsedJsonlLine::Step(Box::new(step)),
        Err(_) => ParsedJsonlLine::Malformed,
    }
}

#[must_use]
pub fn parse_transcript_jsonl(content: &str) -> Vec<TranscriptStep> {
    let mut steps = Vec::new();
    for line in content.lines() {
        if let ParsedJsonlLine::Step(step) = parse_transcript_jsonl_line(line) {
            steps.push(*step);
        }
    }
    steps
}

fn drain_until_newline<R: BufRead>(reader: &mut R) -> io::Result<()> {
    loop {
        let (consume_len, found) = match reader.fill_buf() {
            Ok([]) => return Ok(()),
            Ok(available) => available
                .iter()
                .position(|&b| b == b'\n')
                .map_or((available.len(), false), |pos| (pos + 1, true)),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        reader.consume(consume_len);
        if found {
            return Ok(());
        }
    }
}

fn parse_transcript_jsonl_file_detailed(
    file_path: &Path,
) -> io::Result<(Vec<TranscriptStep>, u64)> {
    let file = File::open(file_path)?;
    let mut reader = BufReader::new(file);
    let mut steps = Vec::new();
    let mut malformed = 0u64;
    let mut buf = Vec::new();
    let max_read = u64::try_from(MAX_TRANSCRIPT_LINE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    loop {
        buf.clear();
        let bytes_read = reader.by_ref().take(max_read).read_until(b'\n', &mut buf)?;
        if bytes_read == 0 {
            break;
        }
        if buf.len() > MAX_TRANSCRIPT_LINE_BYTES && !buf.ends_with(b"\n") {
            drain_until_newline(&mut reader)?;
            malformed += 1;
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            malformed += 1;
            continue;
        };
        match parse_transcript_jsonl_line(line) {
            ParsedJsonlLine::Step(step) => steps.push(*step),
            ParsedJsonlLine::Malformed => malformed += 1,
            ParsedJsonlLine::Empty => {}
        }
    }
    Ok((steps, malformed))
}

pub fn parse_transcript_jsonl_file(file_path: &Path) -> io::Result<Vec<TranscriptStep>> {
    let (steps, _) = parse_transcript_jsonl_file_detailed(file_path)?;
    Ok(steps)
}

fn map_cli_alias(subcmd: &str) -> Option<&'static str> {
    match subcmd.to_ascii_lowercase().as_str() {
        "search" | "batch_search" => Some("batch_search"),
        "outline" | "quick_outline" => Some("quick_outline"),
        "slice" | "slices" | "read_slices" => Some("read_slices"),
        "edit" | "apply_edits" => Some("apply_edits"),
        "check" | "checks" | "run_checks" => Some("run_checks"),
        _ => None,
    }
}

struct CliSegmentToken {
    value: String,
    starts_quoted: bool,
}

struct AgyFastCliInvocation {
    tool: &'static str,
    args: Vec<String>,
}

fn split_unquoted_shell_segments(cmd: &str) -> Vec<String> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<char> = None;
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars.get(i).copied().unwrap_or('\0');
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

fn tokenize_cli_segment(seg: &str) -> Vec<CliSegmentToken> {
    let chars: Vec<char> = seg.chars().collect();
    let len = chars.len();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < len {
        while i < len && matches!(chars.get(i).copied(), Some(' ' | '\t' | '\r' | '\n')) {
            i += 1;
        }
        if i >= len {
            break;
        }
        let starts_quoted = matches!(chars.get(i).copied(), Some('\'' | '"'));
        let mut value = String::new();
        while i < len {
            let ch = chars.get(i).copied().unwrap_or('\0');
            if matches!(ch, ' ' | '\t' | '\r' | '\n') {
                break;
            }
            if ch == '\'' {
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
                continue;
            }
            if ch == '"' {
                i += 1;
                while i < len && chars.get(i).copied() != Some('"') {
                    if chars.get(i).copied() == Some('\\')
                        && let Some(&nxt) = chars.get(i + 1)
                        && (nxt == '"' || nxt == '\\')
                    {
                        value.push(nxt);
                        i += 2;
                        continue;
                    }
                    if let Some(&c) = chars.get(i) {
                        value.push(c);
                    }
                    i += 1;
                }
                if i < len && chars.get(i).copied() == Some('"') {
                    i += 1;
                }
                continue;
            }
            if ch == '\\'
                && let Some(&nxt) = chars.get(i + 1)
                && matches!(nxt, ' ' | '\t' | '"' | '\'' | '\\')
            {
                value.push(nxt);
                i += 2;
                continue;
            }
            value.push(ch);
            i += 1;
        }
        tokens.push(CliSegmentToken {
            value,
            starts_quoted,
        });
    }
    tokens
}

fn base_name_any_sep(p: &str) -> &str {
    match p.rfind(['/', '\\']) {
        Some(pos) => p.get(pos + 1..).unwrap_or(p),
        None => p,
    }
}

fn strip_bin_ext(name: &str) -> String {
    if let Some(re) = BIN_EXT_RE.as_ref() {
        re.replace(name, "").into_owned()
    } else {
        name.to_string()
    }
}

fn strip_shell_redirections(tokens: &[CliSegmentToken]) -> Vec<String> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0usize;
    while i < tokens.len() {
        if let Some(tok) = tokens.get(i) {
            if !tok.starts_quoted && re_is_match(&ANY_REDIRECT_TOKEN_RE, &tok.value) {
                if re_is_match(&BARE_REDIRECT_OP_RE, &tok.value) {
                    i += 1;
                }
                i += 1;
                continue;
            }
            out.push(tok.value.clone());
        }
        i += 1;
    }
    out
}

fn parse_agy_fast_cli_segment(seg: &str) -> Option<AgyFastCliInvocation> {
    if !seg.contains("--cli") {
        return None;
    }
    let tokens = tokenize_cli_segment(seg);
    if tokens.len() < 3 {
        return None;
    }
    let mut idx = 0usize;
    while let Some(t) = tokens.get(idx) {
        if !t.starts_quoted && re_is_match(&ENV_ASSIGN_TOKEN_RE, &t.value) {
            idx += 1;
            continue;
        }
        if !t.starts_quoted && t.value == "env" {
            idx += 1;
            while let Some(f) = tokens.get(idx)
                && !f.starts_quoted
                && f.value.starts_with('-')
            {
                if matches!(f.value.as_str(), "-u" | "--unset" | "-C" | "--chdir") {
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            continue;
        }
        break;
    }
    let first = tokens.get(idx)?;
    let mut bin_base = strip_bin_ext(base_name_any_sep(&first.value)).to_ascii_lowercase();
    if bin_base == "npx" {
        idx += 1;
        while let Some(f) = tokens.get(idx) {
            if f.value == "-p" || f.value == "--package" {
                idx += 2;
                continue;
            }
            if f.value.starts_with('-') {
                idx += 1;
                continue;
            }
            break;
        }
        let next = tokens.get(idx)?;
        bin_base = strip_bin_ext(base_name_any_sep(&next.value)).to_ascii_lowercase();
    }

    let cli_flag_idx = if bin_base == "node" {
        idx += 1;
        while tokens.get(idx).is_some_and(|t| t.value.starts_with("--")) {
            idx += 1;
        }
        let script = tokens.get(idx)?;
        let script_base = base_name_any_sep(&script.value).to_ascii_lowercase();
        if script_base == "mcp-server.mjs" {
            idx + 1
        } else if script_base == "install.mjs"
            && tokens.get(idx + 1).is_some_and(|t| t.value == "mcp")
        {
            idx + 2
        } else {
            return None;
        }
    } else if bin_base == "agy-fast-mcp" {
        idx + 1
    } else if bin_base == "agy-fast" {
        if tokens.get(idx + 1).is_some_and(|t| t.value == "mcp") {
            idx + 2
        } else {
            idx + 1
        }
    } else {
        return None;
    };

    if tokens.get(cli_flag_idx).map(|t| t.value.as_str()) != Some("--cli") {
        return None;
    }
    let subcmd = tokens.get(cli_flag_idx + 1)?.value.as_str();
    let canonical = map_cli_alias(subcmd)?;
    Some(AgyFastCliInvocation {
        tool: canonical,
        args: strip_shell_redirections(tokens.get(cli_flag_idx + 2..).unwrap_or(&[])),
    })
}

fn extract_agy_fast_cli_invocation(cmd: &str) -> Option<AgyFastCliInvocation> {
    if cmd.is_empty() || !cmd.contains("--cli") {
        return None;
    }
    for seg in split_unquoted_shell_segments(cmd) {
        if let Some(inv) = parse_agy_fast_cli_segment(&seg) {
            return Some(inv);
        }
    }
    None
}

fn match_agy_fast_tool_name(name: &str) -> Option<&'static str> {
    let caps = AGY_FAST_TOOL_RE.as_ref()?.captures(name)?;
    match caps.get(1)?.as_str() {
        "batch_search" => Some("batch_search"),
        "apply_edits" => Some("apply_edits"),
        "read_slices" => Some("read_slices"),
        "quick_outline" => Some("quick_outline"),
        "run_checks" => Some("run_checks"),
        _ => None,
    }
}

fn extract_agy_fast_tool_name(call: &TranscriptToolCall) -> Option<&'static str> {
    let args = get_call_args(call);
    resolve_agy_fast_tool_name(call.name.as_deref().unwrap_or(""), args.as_ref())
}

fn extract_agy_fast_tool_name_with_args(
    call: &TranscriptToolCall,
    outer_args: Option<&Map<String, Value>>,
) -> Option<&'static str> {
    resolve_agy_fast_tool_name(call.name.as_deref().unwrap_or(""), outer_args)
}

fn resolve_agy_fast_tool_name(
    name: &str,
    call_args: Option<&Map<String, Value>>,
) -> Option<&'static str> {
    if name == "call_mcp_tool" {
        let server_name = unwrap_json_string(call_args.and_then(|m| {
            m.get("ServerName")
                .or_else(|| m.get("serverName"))
                .or_else(|| m.get("server_name"))
        }));
        let tool_name = unwrap_json_string(call_args.and_then(|m| {
            m.get("ToolName")
                .or_else(|| m.get("toolName"))
                .or_else(|| m.get("tool_name"))
        }));
        let is_fast_server = server_name.is_empty()
            || re_is_match(&FAST_SERVER_RE, &server_name)
            || re_is_match(&AGY_FAST_SERVER_RE, &server_name);
        return if is_fast_server {
            match_agy_fast_tool_name(&tool_name)
        } else {
            None
        };
    }
    if name == "run_command" {
        return extract_agy_fast_cli_invocation(&get_command_string(call_args)).map(|i| i.tool);
    }
    match_agy_fast_tool_name(name)
}

fn extract_agy_fast_inner_args_with_outer(
    call: &TranscriptToolCall,
    outer: Option<&Map<String, Value>>,
) -> Option<Map<String, Value>> {
    extract_agy_fast_inner_args_from(call.name.as_deref(), outer?.clone())
}

fn extract_agy_fast_inner_args_from(
    name: Option<&str>,
    outer: Map<String, Value>,
) -> Option<Map<String, Value>> {
    if name.unwrap_or("") != "call_mcp_tool" {
        return Some(outer);
    }
    let mut inner = outer
        .get("Arguments")
        .or_else(|| outer.get("arguments"))?
        .clone();
    for _ in 0..2 {
        let Value::String(s) = &inner else {
            break;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(s) else {
            break;
        };
        inner = parsed;
    }
    match inner {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn maybe_parse_json_value(val: &Value) -> Value {
    let mut cur = val.clone();
    for _ in 0..2 {
        let Value::String(s) = &cur else {
            break;
        };
        let trimmed = s.trim();
        let looks_json = trimmed.starts_with('[')
            || trimmed.starts_with('{')
            || (trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"'))
            || matches!(trimmed, "true" | "false" | "null");
        if !looks_json {
            break;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
            return cur;
        };
        if parsed == cur {
            break;
        }
        cur = parsed;
    }
    cur
}

fn count_line_range_spec_ops(spec: &str) -> u64 {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let Some(last_colon) = trimmed.rfind(':') else {
        return 1;
    };
    if last_colon == 0 {
        return 1;
    }
    let range_part = trimmed.get(last_colon + 1..).unwrap_or("").trim();
    if !re_is_match(&LINE_RANGE_HEAD_RE, range_part) {
        return 1;
    }
    let count = range_part
        .split(',')
        .filter(|p| !p.trim().is_empty())
        .count();
    u64::try_from(count).unwrap_or(1).max(1)
}

fn is_cli_symbol_shorthand(spec: &str) -> bool {
    let trimmed = spec.trim();
    trimmed.contains("::") || (trimmed.contains('#') && !re_is_match(&LINE_RANGE_TAIL_RE, trimmed))
}

fn count_symbol_spec_ops(spec: &str) -> u64 {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let Some(split) = split_symbol_shorthand_spec(trimmed) else {
        return 1;
    };
    let count = split
        .names_part
        .split(',')
        .filter(|p| !p.trim().is_empty())
        .count();
    u64::try_from(count).unwrap_or(1).max(1)
}

fn count_apply_edits_ops(inner: &Map<String, Value>, cli_verify: Option<&str>) -> u64 {
    let Some(eds_raw) = inner.get("edits") else {
        return 1;
    };
    let eds = maybe_parse_json_value(eds_raw);
    let mut edit_ops = 0u64;
    if let Value::Array(items) = eds {
        for item in &items {
            let Some(obj) = item.as_object() else {
                return 1;
            };
            let hunks_len = obj
                .get("hunks")
                .map(maybe_parse_json_value)
                .and_then(|h| h.as_array().map(Vec::len))
                .unwrap_or(0);
            edit_ops += u64::try_from(hunks_len).unwrap_or(1).max(1);
        }
    }
    if edit_ops == 0 {
        return 1;
    }
    let dry_run = inner
        .get("dryRun")
        .map(maybe_parse_json_value)
        .is_some_and(|v| v == Value::Bool(true));
    let verify_str = if let Some(cv) = cli_verify {
        cv.trim().to_string()
    } else {
        inner
            .get("verify")
            .map(maybe_parse_json_value)
            .map_or_else(String::new, |v| {
                unwrap_json_string(Some(&v)).trim().to_string()
            })
    };
    edit_ops + u64::from(!dry_run && !verify_str.is_empty())
}

fn count_read_slices_ops(inner: &Map<String, Value>) -> u64 {
    let mut ops = 0u64;
    if let Some(raw) = inner.get("outlines") {
        match maybe_parse_json_value(raw) {
            Value::Array(arr) => {
                for item in &arr {
                    if item.as_str().is_some_and(|s| !s.trim().is_empty()) {
                        ops += 1;
                    }
                }
            }
            Value::String(s) if !s.trim().is_empty() => ops += 1,
            _ => {}
        }
    }
    if let Some(raw) = inner.get("slices")
        && let Value::Array(arr) = maybe_parse_json_value(raw)
    {
        for item in &arr {
            if let Some(s) = item.as_str() {
                ops += count_line_range_spec_ops(s);
            } else if let Some(obj) = item.as_object() {
                let len = obj
                    .get("ranges")
                    .map(maybe_parse_json_value)
                    .and_then(|r| r.as_array().map(Vec::len))
                    .unwrap_or(0);
                ops += u64::try_from(len).unwrap_or(1).max(1);
            }
        }
    }
    if let Some(raw) = inner.get("lineRanges") {
        match maybe_parse_json_value(raw) {
            Value::Array(arr) => {
                for item in &arr {
                    if let Some(s) = item.as_str() {
                        ops += count_line_range_spec_ops(s);
                    }
                }
            }
            Value::String(s) if !s.trim().is_empty() => ops += count_line_range_spec_ops(&s),
            _ => {}
        }
    }
    if let Some(raw) = inner.get("symbols") {
        match maybe_parse_json_value(raw) {
            Value::Array(arr) => {
                for item in &arr {
                    if let Some(s) = item.as_str() {
                        ops += count_symbol_spec_ops(s);
                    } else if let Some(obj) = item.as_object() {
                        let add = match obj.get("names").map(maybe_parse_json_value) {
                            Some(Value::Array(names)) if !names.is_empty() => {
                                u64::try_from(names.len()).unwrap_or(1)
                            }
                            _ => 1,
                        };
                        ops += add;
                    }
                }
            }
            Value::String(s) if !s.trim().is_empty() => ops += count_symbol_spec_ops(&s),
            _ => {}
        }
    }
    ops.max(1)
}

fn count_mcp_logical_ops(
    fast_tool: &str,
    inner: Option<&Map<String, Value>>,
    corrupted: bool,
) -> u64 {
    let (false, Some(map)) = (corrupted, inner) else {
        return 1;
    };
    match fast_tool {
        "batch_search" => map
            .get("queries")
            .map(maybe_parse_json_value)
            .and_then(|v| v.as_array().map(Vec::len))
            .map_or(1, |n| u64::try_from(n).unwrap_or(1).max(1)),
        "apply_edits" => count_apply_edits_ops(map, None),
        "quick_outline" => map
            .get("paths")
            .or_else(|| map.get("outlines"))
            .or_else(|| map.get("files"))
            .map(maybe_parse_json_value)
            .and_then(|v| v.as_array().map(Vec::len))
            .map_or(1, |n| u64::try_from(n).unwrap_or(1).max(1)),
        "read_slices" => count_read_slices_ops(map),
        "run_checks" => map
            .get("commands")
            .map(maybe_parse_json_value)
            .and_then(|v| v.as_array().map(Vec::len))
            .map_or(1, |n| u64::try_from(n).unwrap_or(1).max(1)),
        _ => 1,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunChecksFullModeKind {
    BuildTest,
    ReadonlyInfo,
    Unknown,
}

#[derive(Clone, Copy)]
struct RunChecksInspection {
    is_full_mode: bool,
    full_mode_kind: RunChecksFullModeKind,
    is_single_command: bool,
    command_count: Option<u64>,
}

fn extract_command_text_list(cmds: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for item in cmds {
        let unwrapped = if item.as_str().is_some_and(|s| s.trim().starts_with('{')) {
            maybe_parse_json_value(item)
        } else {
            item.clone()
        };
        if let Some(s) = unwrapped.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        } else if let Some(obj) = unwrapped.as_object()
            && let Some(cmd_val) = obj.get("command").map(maybe_parse_json_value)
        {
            let trimmed = unwrap_json_string(Some(&cmd_val)).trim().to_string();
            if !trimmed.is_empty() {
                out.push(trimmed);
            }
        }
    }
    out
}

fn classify_run_checks_full_mode(
    is_full_mode: bool,
    command_strings: &[String],
) -> RunChecksFullModeKind {
    if !is_full_mode || command_strings.is_empty() {
        return RunChecksFullModeKind::Unknown;
    }
    if command_strings
        .iter()
        .any(|cmd| re_is_match(&RUN_CHECKS_BUILD_TEST_RE, cmd))
    {
        RunChecksFullModeKind::BuildTest
    } else {
        RunChecksFullModeKind::ReadonlyInfo
    }
}

fn inspect_mcp_run_checks(
    inner: Option<&Map<String, Value>>,
    corrupted: bool,
) -> RunChecksInspection {
    let Some(map) = inner else {
        return RunChecksInspection {
            is_full_mode: false,
            full_mode_kind: RunChecksFullModeKind::Unknown,
            is_single_command: false,
            command_count: None,
        };
    };
    let mode_str = map
        .get("outputMode")
        .map(maybe_parse_json_value)
        .map_or_else(String::new, |v| {
            unwrap_json_string(Some(&v)).trim().to_string()
        });
    let is_full_mode = mode_str == "full";
    if corrupted {
        return RunChecksInspection {
            is_full_mode,
            full_mode_kind: RunChecksFullModeKind::Unknown,
            is_single_command: false,
            command_count: None,
        };
    }
    if let Some(cmds_raw) = map.get("commands")
        && let Value::Array(cmds) = maybe_parse_json_value(cmds_raw)
        && !cmds.is_empty()
    {
        let strings = extract_command_text_list(&cmds);
        let count = u64::try_from(cmds.len()).unwrap_or(0);
        return RunChecksInspection {
            is_full_mode,
            full_mode_kind: classify_run_checks_full_mode(is_full_mode, &strings),
            is_single_command: count == 1,
            command_count: Some(count),
        };
    }
    RunChecksInspection {
        is_full_mode,
        full_mode_kind: RunChecksFullModeKind::Unknown,
        is_single_command: false,
        command_count: None,
    }
}

fn split_long_flag<'a>(raw: &'a str, value_flags: &[&str]) -> (&'a str, Option<&'a str>) {
    if raw.starts_with("--")
        && let Some((candidate, val)) = raw.split_once('=')
        && candidate.len() > 2
        && value_flags.contains(&candidate)
    {
        return (candidate, Some(val));
    }
    (raw, None)
}

fn parse_cli_json_input(json_raw: Option<&str>, json_b64_raw: Option<&str>) -> Option<Value> {
    if let Some(raw) = json_raw {
        let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        return serde_json::from_str::<Value>(stripped).ok();
    }
    if let Some(b64) = json_b64_raw {
        let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
        if cleaned.is_empty()
            || cleaned.len() % 4 == 1
            || !re_is_match(&B64_VALID_RE, &cleaned)
            || (cleaned.contains('=') && !cleaned.len().is_multiple_of(4))
        {
            return None;
        }
        let mut normalized = cleaned.replace('-', "+").replace('_', "/");
        while !normalized.len().is_multiple_of(4) {
            normalized.push('=');
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&normalized)
            .ok()?;
        let decoded = String::from_utf8(bytes).ok()?;
        let stripped = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
        return serde_json::from_str::<Value>(stripped).ok();
    }
    None
}

fn inspect_cli_run_checks(args: &[String]) -> RunChecksInspection {
    let mut cli_output_mode: Option<&str> = None;
    let mut json_raw: Option<&str> = None;
    let mut json_b64_raw: Option<&str> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut after_double_dash = false;

    let mut i = 0usize;
    while i < args.len() {
        let raw = args.get(i).map_or("", String::as_str);
        if after_double_dash {
            positional.push(raw.to_string());
            i += 1;
            continue;
        }
        if raw == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if raw == "-h" || raw == "--help" {
            return RunChecksInspection {
                is_full_mode: false,
                full_mode_kind: RunChecksFullModeKind::Unknown,
                is_single_command: false,
                command_count: None,
            };
        }
        let (flag, inline_val) = split_long_flag(raw, CLI_CHECK_VALUE_FLAGS);
        let mut take_val = || {
            if let Some(v) = inline_val {
                Some(v)
            } else {
                i += 1;
                args.get(i).map(String::as_str)
            }
        };
        if flag == "--full" {
            cli_output_mode = Some("full");
        } else if flag == "--compact" {
            cli_output_mode = Some("compact");
        } else if flag == "--output-mode" {
            if let Some(v) = take_val() {
                match v.trim().to_ascii_lowercase().as_str() {
                    "full" => cli_output_mode = Some("full"),
                    "compact" => cli_output_mode = Some("compact"),
                    _ => {}
                }
            }
        } else if flag == "--json" {
            json_raw = take_val();
        } else if flag == "--json-b64" {
            json_b64_raw = take_val();
        } else if CLI_CHECK_VALUE_FLAGS.contains(&flag) {
            let _ = take_val();
        } else if flag != "--stdin" && !flag.starts_with('-') {
            positional.push(raw.to_string());
        }
        i += 1;
    }

    let mut json_output_mode: Option<&str> = None;
    let mut json_cmd_count: Option<u64> = None;
    let mut json_cmd_strings: Vec<String> = Vec::new();
    if let Some(parsed) = parse_cli_json_input(json_raw, json_b64_raw) {
        match parsed {
            Value::Array(arr) if arr.iter().all(|c| c.is_string() || c.is_object()) => {
                json_cmd_count = Some(u64::try_from(arr.len()).unwrap_or(0));
                json_cmd_strings = extract_command_text_list(&arr);
            }
            Value::Object(obj) => {
                if let Some(mode_val) = obj.get("outputMode").map(maybe_parse_json_value) {
                    let s = unwrap_json_string(Some(&mode_val))
                        .trim()
                        .to_ascii_lowercase();
                    if s == "full" {
                        json_output_mode = Some("full");
                    } else if s == "compact" {
                        json_output_mode = Some("compact");
                    }
                }
                if let Some(cmds_raw) = obj.get("commands")
                    && let Value::Array(cmds) = maybe_parse_json_value(cmds_raw)
                    && cmds.iter().all(|c| c.is_string() || c.is_object())
                {
                    json_cmd_count = Some(u64::try_from(cmds.len()).unwrap_or(0));
                    json_cmd_strings = extract_command_text_list(&cmds);
                }
            }
            _ => {}
        }
    }

    let effective_mode = cli_output_mode.or(json_output_mode).unwrap_or("compact");
    let is_full_mode = effective_mode == "full";
    let (cmd_strings, cmd_count) = if let Some(cnt) = json_cmd_count {
        (&json_cmd_strings, Some(cnt))
    } else if !positional.is_empty() {
        (
            &positional,
            Some(u64::try_from(positional.len()).unwrap_or(0)),
        )
    } else {
        (&positional, None)
    };
    RunChecksInspection {
        is_full_mode,
        full_mode_kind: classify_run_checks_full_mode(is_full_mode, cmd_strings),
        is_single_command: cmd_count == Some(1),
        command_count: cmd_count,
    }
}

fn count_cli_logical_ops(
    inv: &AgyFastCliInvocation,
    run_checks_info: Option<RunChecksInspection>,
) -> u64 {
    let args = &inv.args;
    if inv.tool == "run_checks" {
        let info = run_checks_info.unwrap_or_else(|| inspect_cli_run_checks(args));
        return info.command_count.filter(|&c| c > 0).unwrap_or(1);
    }

    if inv.tool == "batch_search" {
        let mut query_count = 0u64;
        let mut json_raw: Option<&str> = None;
        let mut json_b64_raw: Option<&str> = None;
        let mut after_dd = false;
        let mut i = 0usize;
        while i < args.len() {
            let raw = args.get(i).map_or("", String::as_str);
            if after_dd {
                query_count += 1;
                i += 1;
                continue;
            }
            if raw == "--" {
                after_dd = true;
                i += 1;
                continue;
            }
            if raw == "-h" || raw == "--help" {
                return 1;
            }
            let (flag, inline_val) = split_long_flag(raw, CLI_SEARCH_VALUE_FLAGS);
            let mut consume = || {
                if let Some(v) = inline_val {
                    Some(v)
                } else {
                    i += 1;
                    args.get(i).map(String::as_str)
                }
            };
            if flag == "--json" {
                json_raw = consume();
            } else if flag == "--json-b64" {
                json_b64_raw = consume();
            } else if CLI_SEARCH_QUERY_FLAGS.contains(&flag) {
                let _ = consume();
                query_count += 1;
            } else if CLI_SEARCH_VALUE_FLAGS.contains(&flag) {
                let _ = consume();
            } else if !flag.starts_with('-') {
                query_count += 1;
            }
            i += 1;
        }
        if let Some(parsed) = parse_cli_json_input(json_raw, json_b64_raw) {
            match parsed {
                Value::Array(arr) if !arr.is_empty() && arr.iter().all(Value::is_object) => {
                    return u64::try_from(arr.len()).unwrap_or(1);
                }
                Value::Object(obj) => {
                    if let Some(qs_raw) = obj.get("queries")
                        && let Value::Array(qs) = maybe_parse_json_value(qs_raw)
                        && !qs.is_empty()
                        && qs.iter().all(Value::is_object)
                    {
                        return u64::try_from(qs.len()).unwrap_or(1);
                    }
                }
                _ => {}
            }
        }
        return query_count.max(1);
    }

    if inv.tool == "quick_outline" {
        let mut path_count = 0u64;
        let mut json_raw: Option<&str> = None;
        let mut json_b64_raw: Option<&str> = None;
        let mut after_dd = false;
        let mut i = 0usize;
        while i < args.len() {
            let raw = args.get(i).map_or("", String::as_str);
            if after_dd {
                path_count += 1;
                i += 1;
                continue;
            }
            if raw == "--" {
                after_dd = true;
                i += 1;
                continue;
            }
            if raw == "-h" || raw == "--help" {
                return 1;
            }
            let (flag, inline_val) = split_long_flag(raw, CLI_OUTLINE_VALUE_FLAGS);
            let mut consume = || {
                if let Some(v) = inline_val {
                    Some(v)
                } else {
                    i += 1;
                    args.get(i).map(String::as_str)
                }
            };
            if flag == "--json" {
                json_raw = consume();
            } else if flag == "--json-b64" {
                json_b64_raw = consume();
            } else if CLI_OUTLINE_VALUE_FLAGS.contains(&flag) {
                let _ = consume();
            } else if !flag.starts_with('-') {
                path_count += 1;
            }
            i += 1;
        }
        if let Some(parsed) = parse_cli_json_input(json_raw, json_b64_raw) {
            match parsed {
                Value::Array(arr) if !arr.is_empty() && arr.iter().all(Value::is_string) => {
                    return u64::try_from(arr.len()).unwrap_or(1);
                }
                Value::Object(obj) => {
                    let ps_raw = obj
                        .get("paths")
                        .or_else(|| obj.get("outlines"))
                        .or_else(|| obj.get("files"));
                    if let Some(raw) = ps_raw
                        && let Value::Array(ps) = maybe_parse_json_value(raw)
                        && !ps.is_empty()
                        && ps.iter().all(Value::is_string)
                    {
                        return u64::try_from(ps.len()).unwrap_or(1);
                    }
                }
                _ => {}
            }
        }
        return path_count.max(1);
    }

    if inv.tool == "read_slices" {
        let mut ops = 0u64;
        let mut json_raw: Option<&str> = None;
        let mut json_b64_raw: Option<&str> = None;
        let mut after_dd = false;
        let mut i = 0usize;
        while i < args.len() {
            let raw = args.get(i).map_or("", String::as_str);
            if after_dd {
                ops += if is_cli_symbol_shorthand(raw) {
                    count_symbol_spec_ops(raw)
                } else {
                    count_line_range_spec_ops(raw)
                };
                i += 1;
                continue;
            }
            if raw == "--" {
                after_dd = true;
                i += 1;
                continue;
            }
            if raw == "-h" || raw == "--help" {
                return 1;
            }
            let (flag, inline_val) = split_long_flag(raw, CLI_SLICE_VALUE_FLAGS);
            let mut consume = || {
                if let Some(v) = inline_val {
                    Some(v)
                } else {
                    i += 1;
                    args.get(i).map(String::as_str)
                }
            };
            if flag == "--json" {
                json_raw = consume();
            } else if flag == "--json-b64" {
                json_b64_raw = consume();
            } else if flag == "--outline" || flag == "-o" {
                let _ = consume();
                ops += 1;
            } else if flag == "--symbol" || flag == "-s" {
                ops += consume().map_or(1, count_symbol_spec_ops);
            } else if CLI_SLICE_VALUE_FLAGS.contains(&flag) {
                let _ = consume();
            } else if !flag.starts_with('-') {
                ops += if is_cli_symbol_shorthand(raw) {
                    count_symbol_spec_ops(raw)
                } else {
                    count_line_range_spec_ops(raw)
                };
            }
            i += 1;
        }
        if let Some(parsed) = parse_cli_json_input(json_raw, json_b64_raw) {
            match parsed {
                Value::Array(arr) if !arr.is_empty() => {
                    let mut m = Map::new();
                    let key = if arr.iter().all(Value::is_string) {
                        "lineRanges"
                    } else {
                        "slices"
                    };
                    m.insert(key.to_string(), Value::Array(arr));
                    return count_read_slices_ops(&m);
                }
                Value::Object(obj) => return count_read_slices_ops(&obj),
                _ => {}
            }
        }
        return ops.max(1);
    }

    if inv.tool == "apply_edits" {
        let mut json_raw: Option<&str> = None;
        let mut json_b64_raw: Option<&str> = None;
        let mut cli_verify: Option<&str> = None;
        let mut cli_dry_run = false;
        let mut inline_hunks = 0u64;
        let mut after_dd = false;
        let mut i = 0usize;
        while i < args.len() {
            let raw = args.get(i).map_or("", String::as_str);
            if after_dd {
                i += 1;
                continue;
            }
            if raw == "--" {
                after_dd = true;
                i += 1;
                continue;
            }
            if raw == "-h" || raw == "--help" {
                return 1;
            }
            let (flag, inline_val) = split_long_flag(raw, CLI_EDIT_VALUE_FLAGS);
            let mut consume = || {
                if let Some(v) = inline_val {
                    Some(v)
                } else {
                    i += 1;
                    args.get(i).map(String::as_str)
                }
            };
            if flag == "--json" {
                json_raw = consume();
            } else if flag == "--json-b64" {
                json_b64_raw = consume();
            } else if flag == "--old" {
                let _ = consume();
                inline_hunks += 1;
            } else if flag == "--verify" {
                cli_verify = consume();
            } else if flag == "--dry-run" {
                cli_dry_run = true;
            } else if CLI_EDIT_VALUE_FLAGS.contains(&flag) {
                let _ = consume();
            }
            i += 1;
        }
        if let Some(parsed) = parse_cli_json_input(json_raw, json_b64_raw) {
            match parsed {
                Value::Array(arr) => {
                    let mut m = Map::new();
                    m.insert("edits".to_string(), Value::Array(arr));
                    if cli_dry_run {
                        m.insert("dryRun".to_string(), Value::Bool(true));
                    }
                    return count_apply_edits_ops(&m, cli_verify);
                }
                Value::Object(mut obj) => {
                    if cli_dry_run {
                        obj.insert("dryRun".to_string(), Value::Bool(true));
                    }
                    return count_apply_edits_ops(&obj, cli_verify);
                }
                _ => {}
            }
        }
        let has_verify = !cli_dry_run && cli_verify.is_some_and(|v| !v.trim().is_empty());
        return inline_hunks.max(1) + u64::from(has_verify);
    }

    1
}

fn get_canonical_tool_name(call: &TranscriptToolCall) -> String {
    let name = call.name.as_deref().unwrap_or("");
    if name == "run_command" {
        let args = get_call_args(call);
        if let Some(inv) = extract_agy_fast_cli_invocation(&get_command_string(args.as_ref())) {
            return format!("agy-fast-cli:{}", inv.tool);
        }
        return name.to_string();
    }
    if name != "call_mcp_tool" {
        return name.to_string();
    }
    let call_args = get_call_args(call);
    let server_name = unwrap_json_string(call_args.as_ref().and_then(|m| {
        m.get("ServerName")
            .or_else(|| m.get("serverName"))
            .or_else(|| m.get("server_name"))
    }));
    let tool_name = unwrap_json_string(call_args.as_ref().and_then(|m| {
        m.get("ToolName")
            .or_else(|| m.get("toolName"))
            .or_else(|| m.get("tool_name"))
    }));
    if !tool_name.is_empty() {
        return if server_name.is_empty() {
            format!("call_mcp_tool:{tool_name}")
        } else {
            format!("call_mcp_tool:{server_name}/{tool_name}")
        };
    }
    name.to_string()
}

fn has_corrupted_agy_fast_args(inner: Option<&Map<String, Value>>, fast_tool: &str) -> bool {
    let Some(inner) = inner else {
        return false;
    };
    match fast_tool {
        "apply_edits" => {
            let Some(raw) = inner.get("edits") else {
                return false;
            };
            match maybe_parse_json_value(raw) {
                Value::Bool(_) | Value::Null => true,
                Value::Array(eds) => {
                    if eds.is_empty() {
                        return true;
                    }
                    eds.iter().any(|e| {
                        let Some(obj) = e.as_object() else {
                            return true;
                        };
                        if let Some(h_raw) = obj.get("hunks") {
                            let Value::Array(hunks) = maybe_parse_json_value(h_raw) else {
                                return true;
                            };
                            if hunks.iter().any(|h| !h.is_object()) {
                                return true;
                            }
                        }
                        false
                    })
                }
                _ => false,
            }
        }
        "batch_search" => {
            let Some(raw) = inner.get("queries") else {
                return false;
            };
            match maybe_parse_json_value(raw) {
                Value::Bool(_) | Value::Null => true,
                Value::Array(qs) => qs.iter().any(|q| !q.is_object()),
                _ => false,
            }
        }
        "read_slices" => {
            if let Some(raw) = inner.get("outlines") {
                match maybe_parse_json_value(raw) {
                    Value::Bool(_) | Value::Null => return true,
                    Value::Array(arr) if arr.iter().any(|p| !p.is_string()) => return true,
                    _ => {}
                }
            }
            if let Some(raw) = inner.get("lineRanges") {
                match maybe_parse_json_value(raw) {
                    Value::Bool(_) | Value::Null => return true,
                    Value::Array(arr)
                        if arr
                            .iter()
                            .any(|lr| lr.as_str().is_none_or(|s| s.trim().is_empty())) =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
            if let Some(raw) = inner.get("slices") {
                match maybe_parse_json_value(raw) {
                    Value::Bool(_) | Value::Null => return true,
                    Value::Array(arr) => {
                        return arr.iter().any(|s| {
                            if let Some(st) = s.as_str() {
                                return st.trim().is_empty();
                            }
                            let Some(obj) = s.as_object() else {
                                return true;
                            };
                            if let Some(r_raw) = obj.get("ranges") {
                                let Value::Array(ranges) = maybe_parse_json_value(r_raw) else {
                                    return true;
                                };
                                if ranges
                                    .iter()
                                    .any(|r| matches!(r, Value::Bool(_) | Value::Null))
                                {
                                    return true;
                                }
                            }
                            false
                        });
                    }
                    _ => {}
                }
            }
            false
        }
        "quick_outline" => {
            let raw = inner
                .get("paths")
                .or_else(|| inner.get("outlines"))
                .or_else(|| inner.get("files"));
            let Some(r) = raw else {
                return false;
            };
            match maybe_parse_json_value(r) {
                Value::Bool(_) | Value::Null => true,
                Value::Array(ps) => ps.iter().any(|p| !p.is_string()),
                _ => false,
            }
        }
        "run_checks" => {
            let Some(raw) = inner.get("commands") else {
                return false;
            };
            match maybe_parse_json_value(raw) {
                Value::Bool(_) | Value::Null => true,
                Value::Array(cmds) => cmds.iter().any(|c| !c.is_string() && !c.is_object()),
                _ => false,
            }
        }
        _ => false,
    }
}

fn session_has_startup_snapshot(identity_steps: &[TranscriptStep]) -> bool {
    for step in identity_steps {
        let Some(Value::String(content)) = &step.content else {
            continue;
        };
        if !content.contains("[agy-fast startup snapshot]") {
            continue;
        }
        let st = step.step_type.as_deref().unwrap_or("");
        if st == "SYSTEM_MESSAGE" || (st == "USER_INPUT" && content.contains("SessionStart")) {
            return true;
        }
    }
    false
}

pub fn classify_session_kind(steps: &[TranscriptStep]) -> SessionKind {
    let mut has_user_request = false;
    let mut has_swarm_worker_tool = false;
    let mut has_subagent_signal = false;

    for step in steps {
        let st = step.step_type.as_deref().unwrap_or("");
        if st == "USER_INPUT" {
            let text = step.content.as_ref().and_then(Value::as_str).unwrap_or("");
            let has_media = step.media.as_ref().is_some_and(|m| !m.is_empty());
            if text.contains("<USER_REQUEST>") || !text.trim().is_empty() || has_media {
                has_user_request = true;
            }
        }
        if st == "SYSTEM_MESSAGE"
            && let Some(Value::String(content)) = &step.content
            && let Some(caps) = SUBAGENT_MESSAGE_SENDER_RE
                .as_ref()
                .and_then(|re| re.captures(content))
            && let Some(sender) = caps.get(1)
            && !sender.as_str().contains("/task-")
        {
            has_subagent_signal = true;
        }
        if st == "PLANNER_RESPONSE"
            && let Some(calls) = &step.tool_calls
        {
            for tc in calls {
                match tc.name.as_deref().unwrap_or("") {
                    "read_board" | "post_message" | "swarm_wait" => {
                        has_swarm_worker_tool = true;
                    }
                    "send_message" => has_subagent_signal = true,
                    _ => {}
                }
            }
        }
    }

    if has_user_request {
        SessionKind::Main
    } else if has_swarm_worker_tool {
        SessionKind::Swarm
    } else if has_subagent_signal {
        SessionKind::Subagent
    } else {
        SessionKind::Main
    }
}

#[must_use]
pub fn session_uses_agy_fast(steps: &[TranscriptStep]) -> bool {
    for step in steps {
        if step.step_type.as_deref() != Some("PLANNER_RESPONSE") {
            continue;
        }
        if let Some(calls) = &step.tool_calls
            && calls
                .iter()
                .any(|c| extract_agy_fast_tool_name(c).is_some())
        {
            return true;
        }
    }
    false
}

#[must_use]
pub fn filter_steps_by_time(
    steps: &[TranscriptStep],
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> LoadedSession {
    if since_ms.is_none() && until_ms.is_none() {
        return LoadedSession::new(steps.to_vec());
    }
    let mut out = Vec::new();
    for step in steps {
        let Some(ms) = parse_time_ms(step.created_at.as_deref()) else {
            continue;
        };
        if since_ms.is_some_and(|s| ms < s) {
            continue;
        }
        if until_ms.is_some_and(|u| ms > u) {
            continue;
        }
        out.push(step.clone());
    }
    LoadedSession {
        steps: out,
        full_steps: Some(steps.to_vec()),
    }
}

fn strip_host_metadata_prefix(res_text: &str) -> String {
    if let Some(re) = HOST_METADATA_PREFIX_RE.as_ref() {
        re.replace(res_text, "").into_owned()
    } else {
        res_text.to_string()
    }
}

fn is_host_spill_body(body: &str) -> bool {
    let head_lines: Vec<&str> = body.lines().take(3).collect();
    let first_line = head_lines.first().copied().unwrap_or("");
    if re_is_match(&HOST_SPILL_FIRST_LINE_RE, first_line) {
        return true;
    }
    re_is_match(&HOST_SPILL_MULTILINE_HEAD_RE, first_line)
        && head_lines.join("\n").contains("output.txt")
}

fn get_tool_call_id_from_call(call: &TranscriptToolCall) -> Option<String> {
    for val in [&call.tool_call_id, &call.call_id, &call.id] {
        if let Some(s) = value_as_non_empty_str(val.as_ref()) {
            return Some(s.to_string());
        }
    }
    None
}

fn get_tool_call_id_from_step(step: &TranscriptStep) -> Option<String> {
    for val in [&step.tool_call_id, &step.call_id, &step.id] {
        if let Some(s) = value_as_non_empty_str(val.as_ref()) {
            return Some(s.to_string());
        }
    }
    None
}

#[expect(
    clippy::too_many_arguments,
    reason = "matches pairToolCallResult indexing tables without extra wrapper allocation"
)]
fn pair_tool_call_result_idx(
    planner_step: &TranscriptStep,
    call: &TranscriptToolCall,
    call_idx: usize,
    total_calls: usize,
    generic_count: usize,
    generic_by_id: &BTreeMap<String, usize>,
    generic_by_index: &BTreeMap<i64, usize>,
    any_generic_has_tool_call_id: bool,
) -> Option<usize> {
    if let Some(call_id) = get_tool_call_id_from_call(call) {
        if let Some(&idx) = generic_by_id.get(&call_id) {
            return Some(idx);
        }
        if any_generic_has_tool_call_id {
            return None;
        }
    }
    if let Some(planner_idx) = value_to_i64_index(planner_step.step_index.as_ref()) {
        if !generic_by_index.is_empty() {
            let offset = i64::try_from(call_idx).ok()?;
            return generic_by_index.get(&(planner_idx + 1 + offset)).copied();
        }
        return None;
    }
    if planner_step.step_index.is_none()
        && generic_by_index.is_empty()
        && generic_count == total_calls
    {
        return Some(call_idx);
    }
    None
}

fn median_of(arr: &[f64]) -> f64 {
    if arr.is_empty() {
        return 0.0;
    }
    let mut sorted = arr.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted.get(mid).copied().unwrap_or(0.0)
    } else {
        let a = sorted.get(mid - 1).copied().unwrap_or(0.0);
        let b = sorted.get(mid).copied().unwrap_or(0.0);
        f64::midpoint(a, b)
    }
}

fn round2(n: f64) -> f64 {
    if !n.is_finite() {
        return 0.0;
    }
    let rounded = (n * 100.0).round() / 100.0;
    if rounded.is_finite() { rounded } else { 0.0 }
}

fn pct(ratio: f64) -> String {
    format!("{:.1}%", ratio * 100.0)
}

fn format_commas_u64(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(char::from(b));
    }
    out
}

pub fn analyze_transcript_sessions(sessions: &[LoadedSession]) -> BenchmarkMetrics {
    let refs: Vec<&LoadedSession> = sessions.iter().collect();
    analyze_transcript_sessions_refs(&refs)
}

fn analyze_transcript_sessions_refs(sessions: &[&LoadedSession]) -> BenchmarkMetrics {
    let mut valid_sessions = 0u64;
    let mut main_sessions = 0u64;
    let mut subagent_sessions = 0u64;
    let mut sessions_with_agy_fast = 0u64;
    let mut sessions_with_snapshot = 0u64;
    let mut llm_turns = 0u64;
    let mut tool_turns = 0u64;
    let mut single_tool_turns = 0u64;
    let mut total_tool_calls = 0u64;
    let mut total_logical_ops = 0u64;
    let mut agy_fast_logical_ops = 0u64;
    let mut consecutive_single_chains_extra_turns = 0u64;
    let mut active_time_sec = 0.0f64;
    let mut llm_time_sec = 0.0f64;
    let mut stream_wait_sec = 0.0f64;
    let mut tool_exec_time_sec = 0.0f64;
    let mut total_output_tokens = 0.0f64;
    let mut timed_output_tokens = 0.0f64;
    let mut edit_file_calls = 0u64;
    let mut redundant_same_turn_edit_file_calls = 0u64;
    let mut run_command_calls = 0u64;
    let mut readonly_search_run_command_calls = 0u64;
    let mut agy_fast_tool_calls: IndexMap<String, u64> = IndexMap::new();
    for key in [
        "batch_search",
        "apply_edits",
        "read_slices",
        "quick_outline",
        "run_checks",
    ] {
        agy_fast_tool_calls.insert(key.to_string(), 0);
    }
    let mut agy_eager_calls = 0u64;
    let mut agy_lazy_calls = 0u64;
    let mut agy_cli_calls = 0u64;
    let mut run_checks_full_mode_calls = 0u64;
    let mut run_checks_full_mode_build_test_calls = 0u64;
    let mut run_checks_full_mode_readonly_calls = 0u64;
    let mut run_checks_single_command_calls = 0u64;
    let mut mcp_spill_calls = 0u64;
    let mut agy_truncated_calls = 0u64;
    let mut agy_max_results_capped_calls = 0u64;
    let mut agy_error_calls = 0u64;
    let mut agy_verify_failed_calls = 0u64;
    let mut agy_unpaired_result_calls = 0u64;
    let mut agy_corrupted_arg_calls = 0u64;
    let mut agy_corrupted_arg_wasted_sec = 0.0f64;
    let mut agy_corrupted_arg_wasted_out_tokens = 0.0f64;
    let mut swarm_worker_sessions = 0u64;
    let mut swarm_worker_sessions_with_agy_fast = 0u64;
    let mut multi_mcp_turns = 0u64;
    let mut multi_same_mcp_turns = 0u64;
    let mut multi_diff_mcp_turns = 0u64;
    let mut multi_run_command_turns = 0u64;
    let mut media_loaded_count = 0u64;
    let mut user_media_count = 0u64;
    let mut tool_media_count = 0u64;
    let mut multimodal_high_ctx_turns = 0u64;
    let mut multimodal_high_ctx_user_only_turns = 0u64;
    let mut multimodal_high_ctx_tool_turns = 0u64;

    let mut context_sum = 0.0f64;
    let mut context_count = 0u64;
    let mut first_turn_context_samples: Vec<f64> = Vec::new();
    let mut over150k_count = 0u64;
    let mut over300k_count = 0u64;
    let mut thinking_measured_turns = 0u64;
    let mut empty_thinking_summary_turns = 0u64;
    let mut empty_summary_with_hidden200_turns = 0u64;
    let mut estimated_thinking_samples: Vec<f64> = Vec::new();
    let mut solo_ui_progress_turns = 0u64;
    let mut cache_hit_sum = 0.0f64;
    let mut cache_hit_count = 0u64;
    let mut turn_gaps_total = 0u64;
    let mut turn_gaps_over60s = 0u64;
    let mut long_sse60s_turns = 0u64;
    let mut long_sse120s_turns = 0u64;
    let mut network_error_count = 0u64;
    let mut cache_miss = CacheMissAttribution::default();

    for &session in sessions {
        let steps = &session.steps;
        if steps.is_empty() {
            continue;
        }
        let identity_steps = session.identity_steps();
        let session_kind = classify_session_kind(identity_steps);
        let mut has_planner = false;
        let mut first_turn_ctx_recorded = false;
        let mut session_fast_calls = 0u64;
        let mut session_media_count = 0u64;
        let mut session_user_media_count = 0u64;
        let mut session_tool_media_count = 0u64;

        let mut prev_single_tool_name: Option<String> = None;
        let mut prev_planner_ms: Option<i64> = None;
        let mut prev_turn_had_user_input_between = false;
        let mut prev_turn_had_calls = false;

        let mut prev_cache_ctx_tok: Option<f64> = None;
        let mut prev_cache_planner_ms: Option<i64> = None;
        let mut prev_cache_model: Option<String> = None;
        let mut prev_cache_had_calls = false;
        let mut prev_cache_had_blocking_tool = false;
        let mut prev_cache_had_plan_switch = false;
        let mut between_cache_user_input = false;
        let mut between_cache_sys_msg = false;
        let mut between_cache_plan_notice = false;
        let mut between_cache_error = false;
        let mut miss_streak = 0u64;

        let flush_miss_streak = |streak: &mut u64, attr: &mut CacheMissAttribution| {
            if *streak >= 3 {
                attr.sustained_collapse_runs += 1;
                attr.sustained_collapse_turns += *streak;
            }
            *streak = 0;
        };

        for (i, step) in steps.iter().enumerate() {
            let st = step.step_type.as_deref().unwrap_or("");
            if let Some(media) = &step.media
                && !media.is_empty()
            {
                let cnt = u64::try_from(media.len()).unwrap_or(0);
                session_media_count += cnt;
                if st == "USER_INPUT" {
                    session_user_media_count += cnt;
                } else {
                    session_tool_media_count += cnt;
                }
            }
            if st == "USER_INPUT" {
                prev_single_tool_name = None;
                prev_turn_had_user_input_between = true;
                prev_turn_had_calls = false;
                between_cache_user_input = true;
                continue;
            }
            if st == "SYSTEM_MESSAGE" {
                between_cache_sys_msg = true;
                if let Some(Value::String(content)) = &step.content
                    && re_is_match(&PLAN_MODE_NOTICE_RE, content)
                {
                    between_cache_plan_notice = true;
                }
                if !prev_turn_had_calls {
                    prev_single_tool_name = None;
                    prev_turn_had_user_input_between = true;
                }
                continue;
            }
            if st == "ERROR_MESSAGE" {
                between_cache_error = true;
                if has_network_disconnect_error(step.error.as_ref(), step.content.as_ref()) {
                    network_error_count += 1;
                }
                continue;
            }
            if st != "PLANNER_RESPONSE" {
                continue;
            }

            has_planner = true;
            llm_turns += 1;

            let t_planner = parse_time_ms(step.created_at.as_deref());
            if let (Some(prev_ms), Some(cur_ms)) = (prev_planner_ms, t_planner)
                && !prev_turn_had_user_input_between
                && cur_ms >= prev_ms
            {
                let gap_sec = u64_to_f64(u64::try_from(cur_ms - prev_ms).unwrap_or(0)) / 1000.0;
                if gap_sec <= 3600.0 {
                    turn_gaps_total += 1;
                    if gap_sec > 60.0 {
                        turn_gaps_over60s += 1;
                    }
                }
            }
            prev_turn_had_user_input_between = false;
            if t_planner.is_some() {
                prev_planner_ms = t_planner;
            }

            let safe_out_tok = value_to_non_neg_f64(step.output_tokens.as_ref());
            if safe_out_tok > 0.0 {
                total_output_tokens += safe_out_tok;
            }

            let safe_in_tok = value_to_non_neg_f64(step.input_tokens.as_ref());
            let safe_cache_tok = value_to_non_neg_f64(step.cache_read_tokens.as_ref());
            let ctx_tok = safe_in_tok + safe_cache_tok;
            let cur_model = step
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let calls: &[TranscriptToolCall] = step.tool_calls.as_deref().unwrap_or(&[]);

            if safe_out_tok > 0.0 {
                thinking_measured_turns += 1;
                let has_thinking_summary = value_as_non_empty_str(step.thinking.as_ref()).is_some();
                let text_len = match (&step.response, &step.content) {
                    (Some(Value::String(r)), _) => r.encode_utf16().count(),
                    (_, Some(Value::String(c))) => c.encode_utf16().count(),
                    _ => 0,
                };
                let calls_len = if calls.is_empty() {
                    0
                } else {
                    serde_json::to_string(calls).map_or(0, |s| s.encode_utf16().count())
                };
                let visible_chars = u64_to_f64(u64::try_from(text_len + calls_len).unwrap_or(0));
                let est_hidden = (safe_out_tok - visible_chars / 3.5).max(0.0);
                estimated_thinking_samples.push(est_hidden);
                if !has_thinking_summary {
                    empty_thinking_summary_turns += 1;
                    if est_hidden >= 200.0 {
                        empty_summary_with_hidden200_turns += 1;
                    }
                }
            }

            if !calls.is_empty()
                && calls.iter().all(|c| {
                    c.name
                        .as_deref()
                        .is_some_and(|n| UI_PROGRESS_TOOLS.contains(&n))
                })
            {
                solo_ui_progress_turns += 1;
            }

            let step_idx_ok = match &step.step_index {
                Some(Value::Number(n)) => n.as_f64().is_none_or(|v| v <= 4.0),
                _ => true,
            };
            if !first_turn_ctx_recorded
                && session_kind == SessionKind::Main
                && ctx_tok > 0.0
                && step_idx_ok
            {
                first_turn_context_samples.push(ctx_tok);
                first_turn_ctx_recorded = true;
            }

            let has_blocking_tool = calls.iter().any(|c| {
                c.name
                    .as_deref()
                    .is_some_and(|n| BLOCKING_TOOLS.contains(&n))
            });
            let has_plan_mode_tool = calls.iter().any(|c| {
                c.name
                    .as_deref()
                    .is_some_and(|n| PLAN_MODE_TOOLS.contains(&n))
            });

            if ctx_tok > 0.0 {
                context_sum += ctx_tok;
                context_count += 1;
                if ctx_tok >= 150_000.0 {
                    over150k_count += 1;
                }
                if ctx_tok >= 300_000.0 {
                    over300k_count += 1;
                }
                if session_media_count > 0 && ctx_tok >= 180_000.0 {
                    multimodal_high_ctx_turns += 1;
                    if session_tool_media_count > 0 {
                        multimodal_high_ctx_tool_turns += 1;
                    } else if session_user_media_count > 0 {
                        multimodal_high_ctx_user_only_turns += 1;
                    }
                }
                if ctx_tok >= 10_000.0 {
                    cache_hit_sum += safe_cache_tok / ctx_tok;
                    cache_hit_count += 1;
                }

                if let Some(prev_ctx) = prev_cache_ctx_tok {
                    let is_compacted = prev_ctx >= 30_000.0 && ctx_tok < prev_ctx * 0.78;
                    if is_compacted {
                        flush_miss_streak(&mut miss_streak, &mut cache_miss);
                        cache_miss.compaction_resets += 1;
                    } else if prev_ctx >= 10_000.0 && ctx_tok >= 10_000.0 {
                        let hit_rate = safe_cache_tok / ctx_tok;
                        let retained_ratio = safe_cache_tok / prev_ctx;
                        if hit_rate < 0.5 && retained_ratio < 0.75 {
                            cache_miss.total += 1;
                            miss_streak += 1;
                            if miss_streak > cache_miss.max_consecutive_misses {
                                cache_miss.max_consecutive_misses = miss_streak;
                            }
                            let valid_gap_sec = match (prev_cache_planner_ms, t_planner) {
                                (Some(pm), Some(cm)) if cm >= pm => {
                                    Some(u64_to_f64(u64::try_from(cm - pm).unwrap_or(0)) / 1000.0)
                                }
                                _ => None,
                            };
                            if prev_cache_had_plan_switch || between_cache_plan_notice {
                                cache_miss.plan_mode_switch += 1;
                            } else if let (Some(pm), Some(cm)) = (&prev_cache_model, &cur_model)
                                && pm != cm
                            {
                                cache_miss.model_switch += 1;
                            } else if between_cache_error {
                                cache_miss.error_retry += 1;
                            } else if valid_gap_sec.is_some_and(|g| g >= 60.0) {
                                if between_cache_user_input
                                    || !prev_cache_had_calls
                                    || prev_cache_had_blocking_tool
                                {
                                    cache_miss.idle_or_wait_gap += 1;
                                } else {
                                    cache_miss.active_slow_gap += 1;
                                }
                            } else if !prev_cache_had_calls
                                && (between_cache_sys_msg || between_cache_user_input)
                            {
                                cache_miss.async_wakeup_fast += 1;
                            } else {
                                cache_miss.fast_replica_or_prefix_miss += 1;
                            }
                        } else {
                            flush_miss_streak(&mut miss_streak, &mut cache_miss);
                            if hit_rate < 0.5 && retained_ratio >= 0.75 {
                                cache_miss.context_dilution_turns += 1;
                            }
                        }
                    } else {
                        flush_miss_streak(&mut miss_streak, &mut cache_miss);
                    }
                }

                prev_cache_ctx_tok = Some(ctx_tok);
                prev_cache_planner_ms = t_planner;
                prev_cache_model = cur_model;
                prev_cache_had_calls = !calls.is_empty();
                prev_cache_had_blocking_tool = has_blocking_tool;
                prev_cache_had_plan_switch = has_plan_mode_tool;
                between_cache_user_input = false;
                between_cache_sys_msg = false;
                between_cache_plan_notice = false;
                let is_err_status = step.status.as_deref() == Some("ERROR");
                between_cache_error = is_err_status;
                if is_err_status
                    && has_network_disconnect_error(step.error.as_ref(), step.content.as_ref())
                {
                    network_error_count += 1;
                }
            } else if step.status.as_deref() == Some("ERROR") {
                between_cache_error = true;
                if has_network_disconnect_error(step.error.as_ref(), step.content.as_ref()) {
                    network_error_count += 1;
                }
            } else {
                flush_miss_streak(&mut miss_streak, &mut cache_miss);
                prev_cache_ctx_tok = None;
                prev_cache_planner_ms = None;
                prev_cache_model = None;
                prev_cache_had_calls = false;
                prev_cache_had_blocking_tool = false;
                prev_cache_had_plan_switch = false;
                between_cache_user_input = false;
                between_cache_sys_msg = false;
                between_cache_plan_notice = false;
                between_cache_error = false;
            }

            let mut agy_calls_this_turn: Vec<(usize, &TranscriptToolCall, &'static str)> =
                Vec::new();
            let mut turn_corrupted_agy_calls = 0u64;

            if calls.is_empty() {
                prev_single_tool_name = None;
            } else {
                tool_turns += 1;
                total_tool_calls += u64::try_from(calls.len()).unwrap_or(0);

                if calls.len() == 1 {
                    single_tool_turns += 1;
                    let single_name = calls
                        .first()
                        .map(get_canonical_tool_name)
                        .unwrap_or_default();
                    if !single_name.is_empty()
                        && prev_single_tool_name.as_deref() == Some(single_name.as_str())
                    {
                        consecutive_single_chains_extra_turns += 1;
                    }
                    prev_single_tool_name = (!single_name.is_empty()).then_some(single_name);
                } else {
                    prev_single_tool_name = None;
                }

                let mut edited_files_this_turn: BTreeMap<String, u64> = BTreeMap::new();
                let mut agy_tools_this_turn: BTreeMap<&'static str, u64> = BTreeMap::new();
                let mut mcp_calls_this_turn = 0u64;
                let mut run_cmd_calls_this_turn = 0u64;

                for (call_idx, call) in calls.iter().enumerate() {
                    let name = call.name.as_deref().unwrap_or("");
                    let call_args = get_call_args(call);
                    if name == "edit_file" {
                        edit_file_calls += 1;
                        total_logical_ops += 1;
                        let p = get_target_path(call_args.as_ref());
                        if !p.is_empty() {
                            let cnt = edited_files_this_turn.entry(p).or_insert(0);
                            *cnt += 1;
                            if *cnt > 1 {
                                redundant_same_turn_edit_file_calls += 1;
                            }
                        }
                    } else if name == "run_command" {
                        let cmd = get_command_string(call_args.as_ref());
                        if let Some(cli_inv) = extract_agy_fast_cli_invocation(&cmd)
                            && let Some(slot) = agy_fast_tool_calls.get_mut(cli_inv.tool)
                        {
                            *slot += 1;
                            agy_cli_calls += 1;
                            session_fast_calls += 1;
                            mcp_calls_this_turn += 1;
                            *agy_tools_this_turn.entry(cli_inv.tool).or_insert(0) += 1;
                            agy_calls_this_turn.push((call_idx, call, cli_inv.tool));
                            let rc_info = (cli_inv.tool == "run_checks")
                                .then(|| inspect_cli_run_checks(&cli_inv.args));
                            if let Some(info) = rc_info {
                                if info.is_full_mode {
                                    run_checks_full_mode_calls += 1;
                                    match info.full_mode_kind {
                                        RunChecksFullModeKind::BuildTest => {
                                            run_checks_full_mode_build_test_calls += 1;
                                        }
                                        RunChecksFullModeKind::ReadonlyInfo => {
                                            run_checks_full_mode_readonly_calls += 1;
                                        }
                                        RunChecksFullModeKind::Unknown => {}
                                    }
                                }
                                if info.is_single_command {
                                    run_checks_single_command_calls += 1;
                                }
                            }
                            let cli_ops = count_cli_logical_ops(&cli_inv, rc_info);
                            agy_fast_logical_ops += cli_ops;
                            total_logical_ops += cli_ops;
                        } else {
                            run_command_calls += 1;
                            run_cmd_calls_this_turn += 1;
                            total_logical_ops += 1;
                            if is_readonly_search_shell(&cmd) {
                                readonly_search_run_command_calls += 1;
                            }
                        }
                    } else if let Some(fast_tool) =
                        extract_agy_fast_tool_name_with_args(call, call_args.as_ref())
                        && let Some(slot) = agy_fast_tool_calls.get_mut(fast_tool)
                    {
                        *slot += 1;
                        if name == "call_mcp_tool" {
                            agy_lazy_calls += 1;
                        } else {
                            agy_eager_calls += 1;
                        }
                        session_fast_calls += 1;
                        mcp_calls_this_turn += 1;
                        *agy_tools_this_turn.entry(fast_tool).or_insert(0) += 1;
                        agy_calls_this_turn.push((call_idx, call, fast_tool));
                        let inner =
                            extract_agy_fast_inner_args_with_outer(call, call_args.as_ref());
                        let corrupted = has_corrupted_agy_fast_args(inner.as_ref(), fast_tool);
                        if corrupted {
                            agy_corrupted_arg_calls += 1;
                            turn_corrupted_agy_calls += 1;
                        }
                        if fast_tool == "run_checks" {
                            let info = inspect_mcp_run_checks(inner.as_ref(), corrupted);
                            if info.is_full_mode {
                                run_checks_full_mode_calls += 1;
                                match info.full_mode_kind {
                                    RunChecksFullModeKind::BuildTest => {
                                        run_checks_full_mode_build_test_calls += 1;
                                    }
                                    RunChecksFullModeKind::ReadonlyInfo => {
                                        run_checks_full_mode_readonly_calls += 1;
                                    }
                                    RunChecksFullModeKind::Unknown => {}
                                }
                            }
                            if info.is_single_command {
                                run_checks_single_command_calls += 1;
                            }
                        }
                        let ops = count_mcp_logical_ops(fast_tool, inner.as_ref(), corrupted);
                        agy_fast_logical_ops += ops;
                        total_logical_ops += ops;
                    } else {
                        total_logical_ops += 1;
                    }
                }

                if mcp_calls_this_turn >= 2 {
                    multi_mcp_turns += 1;
                    if agy_tools_this_turn.values().any(|&c| c >= 2) {
                        multi_same_mcp_turns += 1;
                    } else {
                        multi_diff_mcp_turns += 1;
                    }
                }
                if run_cmd_calls_this_turn >= 2 {
                    multi_run_command_turns += 1;
                }
            }

            prev_turn_had_calls = !calls.is_empty();

            let mut generic_times: Vec<i64> = Vec::new();
            let mut generic_steps: Vec<&TranscriptStep> = Vec::new();
            let mut next_planner_ms: Option<i64> = None;
            let mut saw_error_before_next_planner = false;

            for nxt in steps.get(i + 1..).unwrap_or(&[]) {
                let nst = nxt.step_type.as_deref().unwrap_or("");
                if nst == "USER_INPUT" || (nst == "SYSTEM_MESSAGE" && calls.is_empty()) {
                    break;
                }
                if nst == "ERROR_MESSAGE" {
                    saw_error_before_next_planner = true;
                    continue;
                }
                if nst == "PLANNER_RESPONSE" {
                    next_planner_ms = parse_time_ms(nxt.created_at.as_deref());
                    break;
                }
                if nst == "GENERIC" {
                    generic_steps.push(nxt);
                    if let Some(gt) = parse_time_ms(nxt.created_at.as_deref()) {
                        generic_times.push(gt);
                    }
                }
            }

            let has_ui_progress_call = calls.iter().any(|c| {
                c.name
                    .as_deref()
                    .is_some_and(|n| UI_PROGRESS_TOOLS.contains(&n))
            });
            let mut ui_progress_generic_indices: BTreeSet<usize> = BTreeSet::new();

            if !agy_calls_this_turn.is_empty()
                || (has_ui_progress_call && !generic_steps.is_empty())
            {
                let mut call_ids: BTreeSet<String> = BTreeSet::new();
                for c in calls {
                    if let Some(cid) = get_tool_call_id_from_call(c) {
                        call_ids.insert(cid);
                    }
                }
                let mut generic_by_id: BTreeMap<String, usize> = BTreeMap::new();
                let mut generic_by_index: BTreeMap<i64, usize> = BTreeMap::new();
                let mut any_explicit = false;
                let mut any_matches = false;
                for (g_idx, gs) in generic_steps.iter().enumerate() {
                    if value_as_non_empty_str(gs.tool_call_id.as_ref()).is_some()
                        || value_as_non_empty_str(gs.call_id.as_ref()).is_some()
                    {
                        any_explicit = true;
                    }
                    if let Some(gid) = get_tool_call_id_from_step(gs) {
                        if call_ids.contains(&gid) {
                            any_matches = true;
                        }
                        generic_by_id.entry(gid).or_insert(g_idx);
                    }
                    if let Some(s_idx) = value_to_i64_index(gs.step_index.as_ref()) {
                        generic_by_index.entry(s_idx).or_insert(g_idx);
                    }
                }
                let any_generic_has_id = any_explicit || any_matches;

                if has_ui_progress_call && !generic_steps.is_empty() {
                    for (call_idx, call) in calls.iter().enumerate() {
                        if !call
                            .name
                            .as_deref()
                            .is_some_and(|n| UI_PROGRESS_TOOLS.contains(&n))
                        {
                            continue;
                        }
                        if let Some(g_idx) = pair_tool_call_result_idx(
                            step,
                            call,
                            call_idx,
                            calls.len(),
                            generic_steps.len(),
                            &generic_by_id,
                            &generic_by_index,
                            any_generic_has_id,
                        ) {
                            ui_progress_generic_indices.insert(g_idx);
                        }
                    }
                }

                for &(call_idx, call, fast_tool) in &agy_calls_this_turn {
                    let Some(g_idx) = pair_tool_call_result_idx(
                        step,
                        call,
                        call_idx,
                        calls.len(),
                        generic_steps.len(),
                        &generic_by_id,
                        &generic_by_index,
                        any_generic_has_id,
                    ) else {
                        agy_unpaired_result_calls += 1;
                        continue;
                    };
                    let Some(&res_step) = generic_steps.get(g_idx) else {
                        agy_unpaired_result_calls += 1;
                        continue;
                    };
                    let res_text = res_step
                        .content
                        .as_ref()
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let raw_body = strip_host_metadata_prefix(res_text);
                    let mut cli_exit_code: Option<i32> = None;
                    let mut body = raw_body.as_str();
                    let is_run_cmd = call.name.as_deref() == Some("run_command");
                    if is_run_cmd
                        && let Some(caps) = CLI_EXIT_CODE_RE
                            .as_ref()
                            .and_then(|re| re.captures(&raw_body))
                        && let (Some(full), Some(code_m)) = (caps.get(0), caps.get(1))
                    {
                        cli_exit_code = code_m.as_str().parse::<i32>().ok();
                        body = raw_body.get(full.end()..).unwrap_or("");
                    }
                    let is_spill = is_host_spill_body(body);
                    if is_spill {
                        mcp_spill_calls += 1;
                    } else {
                        if re_is_match(&AGY_BUDGET_TRUNCATED_RE, body) {
                            agy_truncated_calls += 1;
                        }
                        if re_is_match(&AGY_MAX_RESULTS_CAPPED_RE, body) {
                            agy_max_results_capped_calls += 1;
                        }
                    }
                    let is_verify_failure = fast_tool == "apply_edits"
                        && !is_spill
                        && re_is_match(&AGY_VERIFY_FAILED_RE, body);
                    let is_normal_failed_check = fast_tool == "run_checks"
                        && cli_exit_code.is_some_and(|c| c != 0)
                        && re_is_match(&CLI_CHECKS_SUMMARY_RE, body);
                    let is_cli_error = cli_exit_code.is_some_and(|c| c != 0)
                        && !is_verify_failure
                        && !is_normal_failed_check;
                    let is_error = matches!(res_step.status.as_deref(), Some("ERROR" | "INVALID"))
                        || is_cli_error
                        || re_is_match(&AGY_ERROR_HEAD_RE, body)
                        || (is_run_cmd
                            && !is_verify_failure
                            && !is_normal_failed_check
                            && body.starts_with("Error:"));
                    if is_error {
                        agy_error_calls += 1;
                    } else if is_verify_failure {
                        agy_verify_failed_calls += 1;
                    }
                }
            }

            let mut turn_active_sec = 0.0f64;
            let mut turn_timed = false;
            if let Some(tp) = t_planner
                && !has_blocking_tool
            {
                if !generic_times.is_empty() {
                    let mut exec_generic_times: Vec<i64> = Vec::new();
                    for (g_idx, gs) in generic_steps.iter().enumerate() {
                        if ui_progress_generic_indices.contains(&g_idx) {
                            continue;
                        }
                        if let Some(gt) = parse_time_ms(gs.created_at.as_deref()) {
                            exec_generic_times.push(gt);
                        }
                    }
                    let anchors = if exec_generic_times.is_empty() {
                        &generic_times
                    } else {
                        &exec_generic_times
                    };
                    if let (Some(&first_g), Some(&last_g)) =
                        (anchors.iter().min(), generic_times.iter().max())
                    {
                        let diff_sec = |a: i64, b: i64| -> f64 {
                            if a <= b {
                                0.0
                            } else {
                                u64_to_f64(u64::try_from(a - b).unwrap_or(0)) / 1000.0
                            }
                        };
                        let llm_sec = diff_sec(first_g, tp);
                        let spread_sec = diff_sec(last_g, first_g);
                        let exec_sec = next_planner_ms.map_or(0.0, |nm| diff_sec(nm, last_g));
                        let sse_dur_sec = diff_sec(last_g, tp);
                        if sse_dur_sec <= 600.0 {
                            if sse_dur_sec >= 60.0 {
                                long_sse60s_turns += 1;
                            }
                            if sse_dur_sec >= 120.0 {
                                long_sse120s_turns += 1;
                            }
                        }
                        if llm_sec <= 600.0 {
                            llm_time_sec += llm_sec;
                            active_time_sec += llm_sec;
                            turn_active_sec += llm_sec;
                        }
                        if spread_sec <= 600.0 {
                            stream_wait_sec += spread_sec;
                            active_time_sec += spread_sec;
                            turn_active_sec += spread_sec;
                        }
                        if exec_sec <= 600.0 {
                            tool_exec_time_sec += exec_sec;
                            active_time_sec += exec_sec;
                            turn_active_sec += exec_sec;
                        }
                        if llm_sec <= 600.0 && spread_sec <= 600.0 {
                            turn_timed = true;
                        }
                    }
                } else if let Some(nm) = next_planner_ms
                    && !saw_error_before_next_planner
                    && step.status.as_deref() != Some("ERROR")
                    && calls.is_empty()
                    && generic_steps.is_empty()
                {
                    let span_sec = if nm <= tp {
                        0.0
                    } else {
                        u64_to_f64(u64::try_from(nm - tp).unwrap_or(0)) / 1000.0
                    };
                    if span_sec <= 600.0 {
                        if span_sec >= 60.0 {
                            long_sse60s_turns += 1;
                        }
                        if span_sec >= 120.0 {
                            long_sse120s_turns += 1;
                        }
                        llm_time_sec += span_sec;
                        active_time_sec += span_sec;
                        turn_active_sec += span_sec;
                        turn_timed = true;
                    }
                }
            }

            if turn_timed && safe_out_tok > 0.0 {
                timed_output_tokens += safe_out_tok;
            }
            if turn_corrupted_agy_calls > 0 {
                agy_corrupted_arg_wasted_sec += turn_active_sec;
                if safe_out_tok > 0.0 {
                    agy_corrupted_arg_wasted_out_tokens += safe_out_tok;
                }
            }
        }

        flush_miss_streak(&mut miss_streak, &mut cache_miss);

        if has_planner {
            valid_sessions += 1;
            media_loaded_count += session_media_count;
            user_media_count += session_user_media_count;
            tool_media_count += session_tool_media_count;
            if session_fast_calls > 0 {
                sessions_with_agy_fast += 1;
            }
            if session_has_startup_snapshot(identity_steps) {
                sessions_with_snapshot += 1;
            }
            match session_kind {
                SessionKind::Swarm => {
                    swarm_worker_sessions += 1;
                    if session_fast_calls > 0 {
                        swarm_worker_sessions_with_agy_fast += 1;
                    }
                }
                SessionKind::Subagent => subagent_sessions += 1,
                SessionKind::Main => main_sessions += 1,
            }
        }
    }

    let fast_total: u64 = agy_fast_tool_calls.values().copied().sum();
    let first_turn_context_avg_tokens = if first_turn_context_samples.is_empty() {
        0
    } else {
        let sum: f64 = first_turn_context_samples.iter().sum();
        let len = u64_to_f64(u64::try_from(first_turn_context_samples.len()).unwrap_or(1));
        non_neg_f64_to_u64(sum / len)
    };
    let first_turn_context_median_tokens =
        non_neg_f64_to_u64(median_of(&first_turn_context_samples));
    let estimated_thinking_median_tokens =
        non_neg_f64_to_u64(median_of(&estimated_thinking_samples));
    let estimated_thinking_mean_tokens = if estimated_thinking_samples.is_empty() {
        0
    } else {
        let sum: f64 = estimated_thinking_samples.iter().sum();
        let len = u64_to_f64(u64::try_from(estimated_thinking_samples.len()).unwrap_or(1));
        non_neg_f64_to_u64(sum / len)
    };

    BenchmarkMetrics {
        sessions: valid_sessions,
        main_sessions,
        subagent_sessions,
        sessions_with_agy_fast,
        sessions_with_snapshot,
        llm_turns,
        tool_turns,
        total_tool_calls,
        total_logical_ops,
        agy_fast_logical_ops,
        avg_agy_fast_packing: if fast_total > 0 {
            round2(u64_to_f64(agy_fast_logical_ops) / u64_to_f64(fast_total))
        } else {
            0.0
        },
        turns_per_10_logical_ops: if total_logical_ops > 0 {
            round2((u64_to_f64(llm_turns) / u64_to_f64(total_logical_ops)) * 10.0)
        } else {
            0.0
        },
        single_tool_turn_ratio: if tool_turns > 0 {
            u64_to_f64(single_tool_turns) / u64_to_f64(tool_turns)
        } else {
            0.0
        },
        consecutive_single_chains_extra_turns,
        active_time_sec: round2(active_time_sec),
        llm_time_sec: round2(llm_time_sec),
        stream_wait_sec: round2(stream_wait_sec),
        tool_exec_time_sec: round2(tool_exec_time_sec),
        total_output_tokens: non_neg_f64_to_u64(total_output_tokens),
        effective_tps: if active_time_sec > 0.0 {
            round2(timed_output_tokens / active_time_sec)
        } else {
            0.0
        },
        edit_file_calls,
        redundant_same_turn_edit_file_calls,
        run_command_calls,
        readonly_search_run_command_calls,
        agy_fast_tool_calls,
        agy_eager_calls,
        agy_lazy_calls,
        agy_cli_calls,
        run_checks_full_mode_calls,
        run_checks_full_mode_build_test_calls,
        run_checks_full_mode_readonly_calls,
        run_checks_single_command_calls,
        mcp_spill_calls,
        agy_truncated_calls,
        agy_max_results_capped_calls,
        agy_error_calls,
        agy_verify_failed_calls,
        agy_unpaired_result_calls,
        agy_corrupted_arg_calls,
        agy_corrupted_arg_wasted_sec: round2(agy_corrupted_arg_wasted_sec),
        agy_corrupted_arg_wasted_out_tokens: non_neg_f64_to_u64(
            agy_corrupted_arg_wasted_out_tokens,
        ),
        swarm_worker_sessions,
        swarm_worker_sessions_with_agy_fast,
        multi_mcp_turns,
        multi_same_mcp_turns,
        multi_diff_mcp_turns,
        multi_run_command_turns,
        media_loaded_count,
        user_media_count,
        tool_media_count,
        multimodal_high_ctx_turns,
        multimodal_high_ctx_user_only_turns,
        multimodal_high_ctx_tool_turns,
        avg_context_tokens: if context_count > 0 {
            non_neg_f64_to_u64(context_sum / u64_to_f64(context_count))
        } else {
            0
        },
        first_turn_context_avg_tokens,
        first_turn_context_median_tokens,
        over150k_context_ratio: if context_count > 0 {
            u64_to_f64(over150k_count) / u64_to_f64(context_count)
        } else {
            0.0
        },
        over300k_context_ratio: if context_count > 0 {
            u64_to_f64(over300k_count) / u64_to_f64(context_count)
        } else {
            0.0
        },
        empty_thinking_summary_ratio: if thinking_measured_turns > 0 {
            u64_to_f64(empty_thinking_summary_turns) / u64_to_f64(thinking_measured_turns)
        } else {
            0.0
        },
        estimated_thinking_median_tokens,
        estimated_thinking_mean_tokens,
        empty_summary_with_hidden_thinking_ratio: if empty_thinking_summary_turns > 0 {
            u64_to_f64(empty_summary_with_hidden200_turns)
                / u64_to_f64(empty_thinking_summary_turns)
        } else {
            0.0
        },
        solo_ui_progress_turns,
        avg_cache_hit_rate: if cache_hit_count > 0 {
            cache_hit_sum / u64_to_f64(cache_hit_count)
        } else {
            0.0
        },
        over60s_gap_ratio: if turn_gaps_total > 0 {
            u64_to_f64(turn_gaps_over60s) / u64_to_f64(turn_gaps_total)
        } else {
            0.0
        },
        long_sse60s_turns,
        long_sse120s_turns,
        network_error_count,
        cache_miss_attribution: cache_miss,
    }
}

fn is_jsonl_path(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "jsonl")
}

fn is_brain_path(target: &Path) -> bool {
    target.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s == ".system_generated" || s == "brain"
    })
}

fn extract_io_code(err: &io::Error) -> Option<String> {
    if err.kind() == io::ErrorKind::PermissionDenied {
        #[cfg(unix)]
        {
            match err.raw_os_error() {
                Some(13) => return Some("EACCES".to_string()),
                Some(1) => return Some("EPERM".to_string()),
                _ => {}
            }
        }
        return Some("EACCES".to_string());
    }
    if err.kind() == io::ErrorKind::NotFound {
        return Some("ENOENT".to_string());
    }
    None
}

fn make_skipped_entry(file_path: &str, err: &io::Error) -> SkippedTranscriptFile {
    let code = extract_io_code(err);
    let msg = err.to_string();
    let reason = if let Some(c) = &code
        && !msg.contains(c.as_str())
    {
        format!("{c}: {msg}")
    } else {
        msg
    };
    SkippedTranscriptFile {
        path: file_path.to_string(),
        reason,
        code,
    }
}

struct WalkState<'a> {
    found: Vec<String>,
    seen_real_files: BTreeSet<String>,
    visited_real_dirs: BTreeSet<String>,
    seen_skipped_paths: BTreeSet<String>,
    skipped: &'a mut Vec<SkippedTranscriptFile>,
}

impl WalkState<'_> {
    fn record_permission_error(&mut self, target: &Path, err: &io::Error) {
        let code = extract_io_code(err);
        if !matches!(code.as_deref(), Some("EACCES" | "EPERM")) {
            return;
        }
        let target_str = target.to_string_lossy().into_owned();
        let resolved = resolve_path(&target_str, None)
            .to_string_lossy()
            .into_owned();
        if self.seen_skipped_paths.insert(resolved) {
            self.skipped.push(make_skipped_entry(&target_str, err));
        }
    }

    fn record_file(&mut self, file_path: &Path, root_canon: &Path) {
        let real_path = match fs::canonicalize(file_path) {
            Ok(p) => p,
            Err(err) => {
                self.record_permission_error(file_path, &err);
                return;
            }
        };
        if !real_path.starts_with(root_canon) {
            return;
        }
        let file_str = file_path.to_string_lossy().into_owned();
        let key = real_path.to_string_lossy().into_owned();
        if self.seen_real_files.insert(key) {
            self.found.push(file_str);
        }
    }

    fn walk(&mut self, target: &Path, root_canon: &Path, depth: usize, in_brain_layout: bool) {
        if depth > 10 {
            return;
        }
        let stat = match fs::metadata(target) {
            Ok(s) => s,
            Err(err) => {
                self.record_permission_error(target, &err);
                return;
            }
        };
        if stat.is_file() {
            if is_jsonl_path(target) {
                self.record_file(target, root_canon);
            }
            return;
        }
        if !stat.is_dir() {
            return;
        }

        let real_dir_path = match fs::canonicalize(target) {
            Ok(p) => p,
            Err(err) => {
                self.record_permission_error(target, &err);
                return;
            }
        };
        if !real_dir_path.starts_with(root_canon) {
            return;
        }
        let real_dir = real_dir_path.to_string_lossy().into_owned();
        if !self.visited_real_dirs.insert(real_dir) {
            return;
        }

        let entries = match fs::read_dir(target) {
            Ok(e) => e,
            Err(err) => {
                self.record_permission_error(target, &err);
                return;
            }
        };

        let mut resolved_entries: Vec<(String, std::path::PathBuf, bool, bool)> = Vec::new();
        for entry_res in entries {
            let Ok(entry) = entry_res else {
                continue;
            };
            let full_path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                resolved_entries.push((name, full_path, true, false));
            } else if ft.is_file() {
                resolved_entries.push((name, full_path, false, true));
            } else if ft.is_symlink() {
                let target_canon = match fs::canonicalize(&full_path) {
                    Ok(c) => c,
                    Err(err) => {
                        self.record_permission_error(&full_path, &err);
                        continue;
                    }
                };
                if !target_canon.starts_with(root_canon) {
                    continue;
                }
                match fs::metadata(&target_canon) {
                    Ok(link_stat) => {
                        resolved_entries.push((
                            name,
                            full_path,
                            link_stat.is_dir(),
                            link_stat.is_file(),
                        ));
                    }
                    Err(err) => self.record_permission_error(&full_path, &err),
                }
            }
        }

        let has_system_generated_child = resolved_entries
            .iter()
            .any(|(n, _, is_dir, _)| *is_dir && n == ".system_generated");
        let is_system_generated_dir = target.file_name().is_some_and(|n| n == ".system_generated");
        let brain_context = in_brain_layout
            || is_system_generated_dir
            || has_system_generated_child
            || is_brain_path(target);

        let has_full = resolved_entries
            .iter()
            .any(|(n, _, _, is_file)| *is_file && n == "transcript_full.jsonl");
        let has_basic = resolved_entries
            .iter()
            .any(|(n, _, _, is_file)| *is_file && n == "transcript.jsonl");
        if has_full {
            self.record_file(&target.join("transcript_full.jsonl"), root_canon);
        } else if has_basic {
            self.record_file(&target.join("transcript.jsonl"), root_canon);
        }

        for (name, full_path, is_dir, is_file) in resolved_entries {
            if is_dir {
                if ALWAYS_SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                if brain_context && BRAIN_SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                if has_system_generated_child && name != ".system_generated" {
                    continue;
                }
                if is_system_generated_dir && SYSTEM_GENERATED_SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                self.walk(&full_path, root_canon, depth + 1, brain_context);
            } else if is_file
                && is_jsonl_path(&full_path)
                && name != "transcript_full.jsonl"
                && name != "transcript.jsonl"
                && !brain_context
                && !has_full
                && !has_basic
            {
                self.record_file(&full_path, root_canon);
            }
        }
    }
}

pub fn collect_transcript_files(
    inputs: &[String],
    skipped: &mut Vec<SkippedTranscriptFile>,
) -> Vec<String> {
    let mut state = WalkState {
        found: Vec::new(),
        seen_real_files: BTreeSet::new(),
        visited_real_dirs: BTreeSet::new(),
        seen_skipped_paths: BTreeSet::new(),
        skipped,
    };
    for inp in inputs {
        let resolved = resolve_path(inp, None);
        let root_canon = match fs::canonicalize(&resolved) {
            Ok(p) => p,
            Err(err) => {
                state.record_permission_error(&resolved, &err);
                continue;
            }
        };
        state.walk(&resolved, &root_canon, 0, false);
    }
    state.found.sort();
    state.found
}

fn normalize_read_concurrency(concurrency: Option<usize>) -> Result<usize, String> {
    let Some(c) = concurrency else {
        return Ok(DEFAULT_TRANSCRIPT_READ_CONCURRENCY);
    };
    if c < 1 {
        return Err("concurrency must be a positive integer".to_string());
    }
    Ok(c.min(MAX_TRANSCRIPT_READ_CONCURRENCY))
}

fn sort_files_by_recent_mtime(
    files: &[String],
    skipped: &mut Vec<SkippedTranscriptFile>,
) -> Vec<String> {
    let mut with_mtime: Vec<(String, u128)> = Vec::with_capacity(files.len());
    for file in files {
        match fs::metadata(file).and_then(|m| m.modified()) {
            Ok(mtime) => {
                let ns = mtime.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
                with_mtime.push((file.clone(), ns));
            }
            Err(err) => skipped.push(make_skipped_entry(file, &err)),
        }
    }
    with_mtime.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    with_mtime.into_iter().map(|(f, _)| f).collect()
}

enum LoadedOutcome {
    Session(LoadedSession),
    Empty,
    Skipped(SkippedTranscriptFile),
}

const MTIME_PREFILTER_SKEW_MARGIN_MS: i64 = 60_000;

fn file_mtime_predates_since(file: &str, since_ms: i64) -> bool {
    let Ok(mtime) = fs::metadata(file).and_then(|m| m.modified()) else {
        return false;
    };
    let Ok(dur) = mtime.duration_since(UNIX_EPOCH) else {
        return false;
    };
    let Ok(mtime_ms) = i64::try_from(dur.as_millis()) else {
        return false;
    };
    mtime_ms.saturating_add(MTIME_PREFILTER_SKEW_MARGIN_MS) < since_ms
}

fn load_single_transcript_file(
    file: &str,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> LoadedOutcome {
    if let Some(since) = since_ms
        && file_mtime_predates_since(file, since)
    {
        return LoadedOutcome::Empty;
    }
    let (raw_steps, malformed) = match parse_transcript_jsonl_file_detailed(Path::new(file)) {
        Ok(res) => res,
        Err(err) => return LoadedOutcome::Skipped(make_skipped_entry(file, &err)),
    };
    if raw_steps.is_empty() && malformed > 0 {
        let suffix = if malformed == 1 { "" } else { "s" };
        return LoadedOutcome::Skipped(SkippedTranscriptFile {
            path: file.to_string(),
            reason: format!("corrupted JSONL (0 valid steps, {malformed} malformed line{suffix})"),
            code: None,
        });
    }
    let session = filter_steps_by_time(&raw_steps, since_ms, until_ms);
    if !session
        .steps
        .iter()
        .any(|s| s.step_type.as_deref() == Some("PLANNER_RESPONSE"))
    {
        return LoadedOutcome::Empty;
    }
    LoadedOutcome::Session(session)
}

pub fn load_sessions_from_files(
    ordered_files: &[String],
    options: &mut AnalyzeOptions,
) -> Result<Vec<LoadedSession>, String> {
    let concurrency = normalize_read_concurrency(options.concurrency)?;
    let mut sessions = Vec::new();
    if concurrency <= 1 || ordered_files.len() <= 1 {
        for file in ordered_files {
            if let Some(limit) = options.recent
                && sessions.len() >= limit
            {
                break;
            }
            match load_single_transcript_file(file, options.since_ms, options.until_ms) {
                LoadedOutcome::Session(s) => sessions.push(s),
                LoadedOutcome::Skipped(sk) => options.skipped_files.push(sk),
                LoadedOutcome::Empty => {}
            }
        }
        return Ok(sessions);
    }

    let since_ms = options.since_ms;
    let until_ms = options.until_ms;
    let batch_size = if let Some(limit) = options.recent {
        concurrency.max(limit).min(ordered_files.len())
    } else {
        ordered_files.len()
    };

    let mut offset = 0usize;
    while offset < ordered_files.len() {
        if let Some(limit) = options.recent
            && sessions.len() >= limit
        {
            break;
        }
        let remaining_needed = options.recent.map_or(batch_size, |lim| {
            lim.saturating_sub(sessions.len()).max(concurrency)
        });
        let end = (offset + remaining_needed).min(ordered_files.len());
        let slice = &ordered_files[offset..end];
        let worker_count = concurrency.min(slice.len());
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let results: Vec<std::sync::Mutex<Option<LoadedOutcome>>> = (0..slice.len())
            .map(|_| std::sync::Mutex::new(None))
            .collect();

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    loop {
                        let i = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(file) = slice.get(i) else {
                            break;
                        };
                        let outcome = load_single_transcript_file(file, since_ms, until_ms);
                        if let Some(slot) = results.get(i)
                            && let Ok(mut guard) = slot.lock()
                        {
                            *guard = Some(outcome);
                        }
                    }
                });
            }
        });

        for slot in results {
            if let Some(limit) = options.recent
                && sessions.len() >= limit
            {
                break;
            }
            let outcome = slot.into_inner().ok().flatten();
            match outcome {
                Some(LoadedOutcome::Session(s)) => sessions.push(s),
                Some(LoadedOutcome::Skipped(sk)) => options.skipped_files.push(sk),
                Some(LoadedOutcome::Empty) | None => {}
            }
        }
        offset = end;
    }
    Ok(sessions)
}

fn load_filtered_sessions(
    inputs: &[String],
    options: &mut AnalyzeOptions,
) -> Result<Vec<LoadedSession>, String> {
    if options.recent == Some(0) {
        return Err("recent must be a positive integer".to_string());
    }
    if let (Some(s), Some(u)) = (options.since_ms, options.until_ms)
        && s > u
    {
        return Err("sinceMs must be less than or equal to untilMs".to_string());
    }
    let _ = normalize_read_concurrency(options.concurrency)?;
    let files = collect_transcript_files(inputs, &mut options.skipped_files);
    let ordered = if options.recent.is_some() {
        sort_files_by_recent_mtime(&files, &mut options.skipped_files)
    } else {
        files
    };
    load_sessions_from_files(&ordered, options)
}

pub fn analyze_paths(
    inputs: &[String],
    options: &mut AnalyzeOptions,
) -> Result<BenchmarkMetrics, String> {
    let sessions = load_filtered_sessions(inputs, options)?;
    Ok(analyze_transcript_sessions(&sessions))
}

fn split_sessions_by_usage(sessions: &[&LoadedSession]) -> UsageSplitBucket {
    let mut with_fast = Vec::new();
    let mut without_fast = Vec::new();
    for &s in sessions {
        if session_uses_agy_fast(&s.steps) {
            with_fast.push(s);
        } else {
            without_fast.push(s);
        }
    }
    UsageSplitBucket {
        overall: analyze_transcript_sessions_refs(sessions),
        with_agy_fast: analyze_transcript_sessions_refs(&with_fast),
        without_agy_fast: analyze_transcript_sessions_refs(&without_fast),
    }
}

pub fn analyze_paths_by_usage(
    inputs: &[String],
    options: &mut AnalyzeOptions,
) -> Result<UsageSplitMetrics, String> {
    let sessions = load_filtered_sessions(inputs, options)?;
    let all_refs: Vec<&LoadedSession> = sessions.iter().collect();
    let mut main_list = Vec::new();
    let mut subagent_list = Vec::new();
    let mut swarm_list = Vec::new();
    for &s in &all_refs {
        match classify_session_kind(s.identity_steps()) {
            SessionKind::Swarm => swarm_list.push(s),
            SessionKind::Subagent => subagent_list.push(s),
            SessionKind::Main => main_list.push(s),
        }
    }
    let top = split_sessions_by_usage(&all_refs);
    Ok(UsageSplitMetrics {
        overall: top.overall,
        with_agy_fast: top.with_agy_fast,
        without_agy_fast: top.without_agy_fast,
        by_session_kind: Some(UsageSplitByKind {
            main: split_sessions_by_usage(&main_list),
            subagent: split_sessions_by_usage(&subagent_list),
            swarm: split_sessions_by_usage(&swarm_list),
        }),
    })
}

#[must_use]
pub fn evaluate_benchmark_diagnostics(
    m: &BenchmarkMetrics,
    coverage_metrics: Option<&BenchmarkMetrics>,
) -> Vec<BenchmarkDiagnostic> {
    let mut diagnostics = Vec::new();
    if m.edit_file_calls >= 4
        && m.redundant_same_turn_edit_file_calls >= 3
        && u64_to_f64(m.redundant_same_turn_edit_file_calls) / u64_to_f64(m.edit_file_calls) >= 0.25
    {
        let rate =
            u64_to_f64(m.redundant_same_turn_edit_file_calls) / u64_to_f64(m.edit_file_calls);
        diagnostics.push(BenchmarkDiagnostic {
            code: "redundant-edit-file",
            severity: "warn",
            message: format!(
                "Redundant same-turn edit_file calls: {}/{} ({}); batch multi-hunk/multi-file edits into apply_edits (or --cli edit in Swarm workers).",
                m.redundant_same_turn_edit_file_calls,
                m.edit_file_calls,
                pct(rate)
            ),
        });
    }
    let rc_total = m
        .agy_fast_tool_calls
        .get("run_checks")
        .copied()
        .unwrap_or(0);
    if rc_total >= 4
        && m.run_checks_full_mode_build_test_calls >= 3
        && u64_to_f64(m.run_checks_full_mode_build_test_calls) / u64_to_f64(rc_total) >= 0.35
    {
        let rate = u64_to_f64(m.run_checks_full_mode_build_test_calls) / u64_to_f64(rc_total);
        diagnostics.push(BenchmarkDiagnostic {
            code: "run-checks-full-overuse",
            severity: "warn",
            message: format!(
                "run_checks full-mode on build/test checks: {}/{rc_total} ({}); omit outputMode to default to \"compact\" unless inspecting exit-0 warnings.",
                m.run_checks_full_mode_build_test_calls,
                pct(rate)
            ),
        });
    }
    if rc_total >= 4
        && m.run_checks_single_command_calls >= 3
        && u64_to_f64(m.run_checks_single_command_calls) / u64_to_f64(rc_total) >= 0.5
    {
        let rate = u64_to_f64(m.run_checks_single_command_calls) / u64_to_f64(rc_total);
        diagnostics.push(BenchmarkDiagnostic {
            code: "run-checks-single-cmd",
            severity: "warn",
            message: format!(
                "Single-command run_checks calls: {}/{rc_total} ({}); route standalone single commands and stdout probes to run_command.",
                m.run_checks_single_command_calls,
                pct(rate)
            ),
        });
    }
    let cov = coverage_metrics.unwrap_or(m);
    if cov.swarm_worker_sessions >= 3
        && cov
            .swarm_worker_sessions
            .saturating_sub(cov.swarm_worker_sessions_with_agy_fast)
            >= 2
        && u64_to_f64(cov.swarm_worker_sessions_with_agy_fast)
            / u64_to_f64(cov.swarm_worker_sessions)
            < 0.5
    {
        let rate = u64_to_f64(cov.swarm_worker_sessions_with_agy_fast)
            / u64_to_f64(cov.swarm_worker_sessions);
        diagnostics.push(BenchmarkDiagnostic {
            code: "swarm-low-coverage",
            severity: "warn",
            message: format!(
                "Swarm worker agy-fast coverage is {}/{} ({}); include agy-fast swarm-brief --cli guidance in coordinator briefs.",
                cov.swarm_worker_sessions_with_agy_fast,
                cov.swarm_worker_sessions,
                pct(rate)
            ),
        });
    }
    diagnostics
}

#[must_use]
pub fn format_diagnostics_markdown(diagnostics: &[BenchmarkDiagnostic]) -> String {
    if diagnostics.is_empty() {
        return String::new();
    }
    let mut lines = vec!["## Actionable Diagnostics".to_string(), String::new()];
    for d in diagnostics {
        lines.push(format!("- [{}] {}", d.severity, d.message));
    }
    lines.join("\n")
}

fn format_run_checks_hygiene_cell(m: &BenchmarkMetrics) -> String {
    let rc = m
        .agy_fast_tool_calls
        .get("run_checks")
        .copied()
        .unwrap_or(0);
    if rc == 0 {
        return "-".to_string();
    }
    let has_full_split = m.run_checks_full_mode_calls > 0
        && (m.run_checks_full_mode_build_test_calls > 0
            || m.run_checks_full_mode_readonly_calls > 0);
    let full_pct = pct(u64_to_f64(m.run_checks_full_mode_calls) / u64_to_f64(rc));
    let full_detail = if has_full_split {
        format!(
            "{full_pct}; check:{}, info:{}",
            m.run_checks_full_mode_build_test_calls, m.run_checks_full_mode_readonly_calls
        )
    } else {
        full_pct
    };
    let single_pct = pct(u64_to_f64(m.run_checks_single_command_calls) / u64_to_f64(rc));
    format!(
        "{}/{rc} ({full_detail}) / {}/{rc} ({single_pct})",
        m.run_checks_full_mode_calls, m.run_checks_single_command_calls
    )
}

fn format_logical_ops_cell(m: &BenchmarkMetrics) -> String {
    let fast_total: u64 = m.agy_fast_tool_calls.values().copied().sum();
    if fast_total > 0 {
        format!(
            "{} (agy-fast: {}, {:.2}x avg)",
            m.total_logical_ops, m.agy_fast_logical_ops, m.avg_agy_fast_packing
        )
    } else {
        m.total_logical_ops.to_string()
    }
}

fn format_cache_miss_rows(a: &CacheMissAttribution) -> Vec<String> {
    let mut rows = Vec::new();
    if a.total > 0 || a.compaction_resets > 0 || a.context_dilution_turns > 0 {
        let mut extras = Vec::new();
        if a.model_switch > 0 {
            extras.push(format!("model:{}", a.model_switch));
        }
        if a.compaction_resets > 0 {
            extras.push(format!("compact:{}", a.compaction_resets));
        }
        if a.context_dilution_turns > 0 {
            extras.push(format!("dilute:{}", a.context_dilution_turns));
        }
        let extra_suffix = if extras.is_empty() {
            String::new()
        } else {
            format!("; {}", extras.join(", "))
        };
        rows.push(format!(
            "| Prompt Cache misses (active>=60s / idle>=60s / plan / err / async<60s / fast-other) | {} ({} / {} / {} / {} / {} / {}{extra_suffix}) |",
            a.total,
            a.active_slow_gap,
            a.idle_or_wait_gap,
            a.plan_mode_switch,
            a.error_retry,
            a.async_wakeup_fast,
            a.fast_replica_or_prefix_miss,
        ));
    }
    if a.sustained_collapse_runs > 0 {
        rows.push(format!(
            "| Sustained cache collapse (>=3 consecutive misses) | {} runs ({} turns, max streak: {}) |",
            a.sustained_collapse_runs, a.sustained_collapse_turns, a.max_consecutive_misses
        ));
    }
    rows
}

fn format_delta(before: f64, after: f64) -> String {
    if !before.is_finite() || !after.is_finite() {
        return "n/a".to_string();
    }
    if before == 0.0 {
        return if after == 0.0 {
            "0.0%".to_string()
        } else {
            "n/a".to_string()
        };
    }
    let d = ((after - before) / before) * 100.0;
    if !d.is_finite() {
        return "n/a".to_string();
    }
    let sign = if d >= 0.0 { "+" } else { "" };
    format!("{sign}{d:.1}%")
}

fn tool_cnt(m: &BenchmarkMetrics, name: &str) -> u64 {
    m.agy_fast_tool_calls.get(name).copied().unwrap_or(0)
}

#[must_use]
pub fn format_metrics_markdown(m: &BenchmarkMetrics) -> String {
    let fast_total: u64 = m.agy_fast_tool_calls.values().copied().sum();
    let rc_total = tool_cnt(m, "run_checks");
    let edit_redundancy = if m.edit_file_calls > 0 {
        pct(u64_to_f64(m.redundant_same_turn_edit_file_calls) / u64_to_f64(m.edit_file_calls))
    } else {
        "0.0%".to_string()
    };
    let readonly_shell_ratio = if m.run_command_calls > 0 {
        pct(u64_to_f64(m.readonly_search_run_command_calls) / u64_to_f64(m.run_command_calls))
    } else {
        "0.0%".to_string()
    };
    let multimodal_cell = if m.media_loaded_count > 0 {
        format!(
            "{} (tool:{}, user-only:{}; {} media: user:{}, tool:{})",
            m.multimodal_high_ctx_turns,
            m.multimodal_high_ctx_tool_turns,
            m.multimodal_high_ctx_user_only_turns,
            m.media_loaded_count,
            m.user_media_count,
            m.tool_media_count
        )
    } else {
        format!(
            "{} ({} media)",
            m.multimodal_high_ctx_turns, m.media_loaded_count
        )
    };
    let cli_suffix = if m.agy_cli_calls > 0 {
        format!(", cli:{}", m.agy_cli_calls)
    } else {
        String::new()
    };

    let mut rows = vec![
        "# agy-fast Transcript Benchmark".to_string(),
        String::new(),
        "| Metric | Value |".to_string(),
        "| :--- | ---: |".to_string(),
        format!("| Sessions | {} |", m.sessions),
    ];
    if m.subagent_sessions > 0 || m.swarm_worker_sessions > 0 {
        rows.push(format!(
            "| Session types (main / subagent / swarm) | {} / {} / {} |",
            m.main_sessions, m.subagent_sessions, m.swarm_worker_sessions
        ));
    }
    rows.extend([
        format!(
            "| Sessions using agy-fast | {}/{} (snapshot: {}) |",
            m.sessions_with_agy_fast, m.sessions, m.sessions_with_snapshot
        ),
        format!("| LLM turns | {} |", m.llm_turns),
        format!("| Tool calls | {} |", m.total_tool_calls),
        format!(
            "| Logical ops (agy-fast avg packing) | {} |",
            format_logical_ops_cell(m)
        ),
        format!(
            "| LLM turns / 10 logical ops | {:.2} |",
            m.turns_per_10_logical_ops
        ),
        format!("| Active time (s) | {:.1} |", m.active_time_sec),
        format!("| LLM wait & decode (s) | {:.1} |", m.llm_time_sec),
        format!(
            "| Multi-tool stream buffer wait (s) | {:.1} |",
            m.stream_wait_sec
        ),
        format!("| Tool execution time (s) | {:.1} |", m.tool_exec_time_sec),
        format!("| Effective throughput (tok/s) | {:.1} |", m.effective_tps),
        format!(
            "| Single-tool turn ratio | {} |",
            pct(m.single_tool_turn_ratio)
        ),
        format!(
            "| Consecutive same-tool extra turns | {} |",
            m.consecutive_single_chains_extra_turns
        ),
        format!(
            "| Redundant same-turn edit_file ratio | {edit_redundancy} ({}/{}) |",
            m.redundant_same_turn_edit_file_calls, m.edit_file_calls
        ),
        format!(
            "| Read-only search shell ratio | {readonly_shell_ratio} ({}/{}) |",
            m.readonly_search_run_command_calls, m.run_command_calls
        ),
        format!(
            "| Average context size (tokens) | {} |",
            format_commas_u64(m.avg_context_tokens)
        ),
    ]);
    if m.first_turn_context_median_tokens > 0 {
        rows.push(format!(
            "| Turn-1 main baseline context (med / avg tokens) | {} / {} |",
            format_commas_u64(m.first_turn_context_median_tokens),
            format_commas_u64(m.first_turn_context_avg_tokens)
        ));
    }
    rows.push(format!(
        "| Turns >= 150k context | {} |",
        pct(m.over150k_context_ratio)
    ));
    if m.over300k_context_ratio > 0.0 {
        rows.push(format!(
            "| Turns >= 300k context | {} |",
            pct(m.over300k_context_ratio)
        ));
    }
    if m.estimated_thinking_mean_tokens > 0 {
        rows.push(format!(
            "| Thinking visibility vs. depth (empty-summary / est-hidden med/mean / empty>=200t) | {} / {}/{} tok / {} |",
            pct(m.empty_thinking_summary_ratio),
            m.estimated_thinking_median_tokens,
            m.estimated_thinking_mean_tokens,
            pct(m.empty_summary_with_hidden_thinking_ratio)
        ));
    }
    if m.solo_ui_progress_turns > 0 {
        rows.push(format!(
            "| Solo UI-progress turns (update_focus/update_steps) | {} |",
            m.solo_ui_progress_turns
        ));
    }
    rows.push(format!(
        "| Average Prompt Cache hit rate | {} |",
        pct(m.avg_cache_hit_rate)
    ));
    rows.push(format!(
        "| Turn gaps > 60s | {} |",
        pct(m.over60s_gap_ratio)
    ));
    if m.long_sse60s_turns > 0 {
        rows.push(format!(
            "| Long SSE turns (>=60s / >=120s) | {} / {} |",
            m.long_sse60s_turns, m.long_sse120s_turns
        ));
    }
    if m.network_error_count > 0 {
        rows.push(format!(
            "| Network/SSE disconnect errors | {} |",
            m.network_error_count
        ));
    }
    rows.extend(format_cache_miss_rows(&m.cache_miss_attribution));
    rows.push(format!(
        "| agy-fast tool calls | {fast_total} (search:{}, edit:{}, slice:{}, outline:{}, check:{rc_total}; eager:{}, lazy:{}{cli_suffix}) |",
        tool_cnt(m, "batch_search"),
        tool_cnt(m, "apply_edits"),
        tool_cnt(m, "read_slices"),
        tool_cnt(m, "quick_outline"),
        m.agy_eager_calls,
        m.agy_lazy_calls,
    ));
    rows.push(format!(
        "| agy-fast health (spills / budget-truncs / max-results / errs / verify-fails) | {} / {} / {} / {} / {} |",
        m.mcp_spill_calls,
        m.agy_truncated_calls,
        m.agy_max_results_capped_calls,
        m.agy_error_calls,
        m.agy_verify_failed_calls
    ));
    if rc_total > 0 {
        rows.push(format!(
            "| run_checks hygiene (full-mode / single-cmd) | {} |",
            format_run_checks_hygiene_cell(m)
        ));
    }
    if m.agy_unpaired_result_calls > 0 {
        rows.push(format!(
            "| agy-fast unpaired results | {} |",
            m.agy_unpaired_result_calls
        ));
    }
    if m.agy_corrupted_arg_calls > 0 {
        rows.push(format!(
            "| agy-fast corrupted-arg calls | {} (wasted {:.1}s, {} out tok) |",
            m.agy_corrupted_arg_calls,
            m.agy_corrupted_arg_wasted_sec,
            format_commas_u64(m.agy_corrupted_arg_wasted_out_tokens)
        ));
    }
    if m.swarm_worker_sessions > 0 {
        rows.push(format!(
            "| Swarm worker coverage | {}/{} using agy-fast |",
            m.swarm_worker_sessions_with_agy_fast, m.swarm_worker_sessions
        ));
    }
    rows.push(format!(
        "| Parallel batching leaks (same-MCP (diff-MCP) / multi-run_command) | {} ({}) / {} |",
        m.multi_same_mcp_turns, m.multi_diff_mcp_turns, m.multi_run_command_turns
    ));
    rows.push(format!(
        "| Multimodal >=180k turns (media loaded) | {multimodal_cell} |"
    ));

    let diag = format_diagnostics_markdown(&evaluate_benchmark_diagnostics(m, None));
    if !diag.is_empty() {
        rows.push(String::new());
        rows.push(diag);
    }
    rows.join("\n")
}

#[must_use]
pub fn format_compare_markdown(
    before: &BenchmarkMetrics,
    after: &BenchmarkMetrics,
    labels: &CompareLabels<'_>,
) -> String {
    let title = labels
        .title
        .filter(|s| !s.is_empty())
        .unwrap_or("# agy-fast A/B Comparison");
    let before_col = labels.before.filter(|s| !s.is_empty()).unwrap_or("Before");
    let after_col = labels.after.filter(|s| !s.is_empty()).unwrap_or("After");
    let show_rc = tool_cnt(before, "run_checks") > 0 || tool_cnt(after, "run_checks") > 0;
    let fmt_mm = |m: &BenchmarkMetrics| -> String {
        if m.media_loaded_count > 0 {
            format!(
                "{} (tool:{}, user:{}; u{}/t{})",
                m.multimodal_high_ctx_turns,
                m.multimodal_high_ctx_tool_turns,
                m.multimodal_high_ctx_user_only_turns,
                m.user_media_count,
                m.tool_media_count
            )
        } else {
            m.multimodal_high_ctx_turns.to_string()
        }
    };

    let mut rows = vec![
        title.to_string(),
        String::new(),
        format!("| Metric | {before_col} | {after_col} | Change |"),
        "| :--- | ---: | ---: | ---: |".to_string(),
        format!(
            "| Sessions | {} | {} | - |",
            before.sessions, after.sessions
        ),
        format!(
            "| LLM turns | {} | {} | {} |",
            before.llm_turns,
            after.llm_turns,
            format_delta(u64_to_f64(before.llm_turns), u64_to_f64(after.llm_turns))
        ),
        format!(
            "| Tool calls | {} | {} | {} |",
            before.total_tool_calls,
            after.total_tool_calls,
            format_delta(
                u64_to_f64(before.total_tool_calls),
                u64_to_f64(after.total_tool_calls)
            )
        ),
        format!(
            "| Logical ops (agy-fast avg packing) | {} | {} | {} |",
            format_logical_ops_cell(before),
            format_logical_ops_cell(after),
            format_delta(
                u64_to_f64(before.total_logical_ops),
                u64_to_f64(after.total_logical_ops)
            )
        ),
        format!(
            "| LLM turns / 10 logical ops | {:.2} | {:.2} | {} |",
            before.turns_per_10_logical_ops,
            after.turns_per_10_logical_ops,
            format_delta(
                before.turns_per_10_logical_ops,
                after.turns_per_10_logical_ops
            )
        ),
        format!(
            "| Active time (s) | {:.1} | {:.1} | {} |",
            before.active_time_sec,
            after.active_time_sec,
            format_delta(before.active_time_sec, after.active_time_sec)
        ),
        format!(
            "| Tool execution time (s) | {:.1} | {:.1} | {} |",
            before.tool_exec_time_sec,
            after.tool_exec_time_sec,
            format_delta(before.tool_exec_time_sec, after.tool_exec_time_sec)
        ),
        format!(
            "| Effective throughput (tok/s) | {:.1} | {:.1} | {} |",
            before.effective_tps,
            after.effective_tps,
            format_delta(before.effective_tps, after.effective_tps)
        ),
        format!(
            "| Single-tool turn ratio | {} | {} | {} |",
            pct(before.single_tool_turn_ratio),
            pct(after.single_tool_turn_ratio),
            format_delta(before.single_tool_turn_ratio, after.single_tool_turn_ratio)
        ),
        format!(
            "| Average context (tokens) | {} | {} | {} |",
            before.avg_context_tokens,
            after.avg_context_tokens,
            format_delta(
                u64_to_f64(before.avg_context_tokens),
                u64_to_f64(after.avg_context_tokens)
            )
        ),
    ];
    if before.first_turn_context_median_tokens > 0 || after.first_turn_context_median_tokens > 0 {
        rows.push(format!(
            "| Turn-1 main baseline (med tokens) | {} | {} | {} |",
            before.first_turn_context_median_tokens,
            after.first_turn_context_median_tokens,
            format_delta(
                u64_to_f64(before.first_turn_context_median_tokens),
                u64_to_f64(after.first_turn_context_median_tokens)
            )
        ));
    }
    if before.over300k_context_ratio > 0.0 || after.over300k_context_ratio > 0.0 {
        rows.push(format!(
            "| Turns >= 300k context | {} | {} | {} |",
            pct(before.over300k_context_ratio),
            pct(after.over300k_context_ratio),
            format_delta(before.over300k_context_ratio, after.over300k_context_ratio)
        ));
    }
    if before.estimated_thinking_mean_tokens > 0 || after.estimated_thinking_mean_tokens > 0 {
        rows.push(format!(
            "| Empty thinking summary % | {} | {} | {} |",
            pct(before.empty_thinking_summary_ratio),
            pct(after.empty_thinking_summary_ratio),
            format_delta(
                before.empty_thinking_summary_ratio,
                after.empty_thinking_summary_ratio
            )
        ));
        rows.push(format!(
            "| Est. hidden thinking (med / mean tok) | {} / {} | {} / {} | {} |",
            before.estimated_thinking_median_tokens,
            before.estimated_thinking_mean_tokens,
            after.estimated_thinking_median_tokens,
            after.estimated_thinking_mean_tokens,
            format_delta(
                u64_to_f64(before.estimated_thinking_mean_tokens),
                u64_to_f64(after.estimated_thinking_mean_tokens)
            )
        ));
    }
    if before.solo_ui_progress_turns > 0 || after.solo_ui_progress_turns > 0 {
        rows.push(format!(
            "| Solo UI-progress turns | {} | {} | {} |",
            before.solo_ui_progress_turns,
            after.solo_ui_progress_turns,
            format_delta(
                u64_to_f64(before.solo_ui_progress_turns),
                u64_to_f64(after.solo_ui_progress_turns)
            )
        ));
    }
    rows.push(format!(
        "| Prompt Cache hit rate | {} | {} | {} |",
        pct(before.avg_cache_hit_rate),
        pct(after.avg_cache_hit_rate),
        format_delta(before.avg_cache_hit_rate, after.avg_cache_hit_rate)
    ));
    rows.push(format!(
        "| Turn gaps > 60s | {} | {} | {} |",
        pct(before.over60s_gap_ratio),
        pct(after.over60s_gap_ratio),
        format_delta(before.over60s_gap_ratio, after.over60s_gap_ratio)
    ));
    if before.long_sse60s_turns > 0 || after.long_sse60s_turns > 0 {
        rows.push(format!(
            "| Long SSE turns (>=60s / >=120s) | {} / {} | {} / {} | {} / {} |",
            before.long_sse60s_turns,
            before.long_sse120s_turns,
            after.long_sse60s_turns,
            after.long_sse120s_turns,
            format_delta(
                u64_to_f64(before.long_sse60s_turns),
                u64_to_f64(after.long_sse60s_turns)
            ),
            format_delta(
                u64_to_f64(before.long_sse120s_turns),
                u64_to_f64(after.long_sse120s_turns)
            ),
        ));
    }
    if before.network_error_count > 0 || after.network_error_count > 0 {
        rows.push(format!(
            "| Network/SSE disconnect errors | {} | {} | {} |",
            before.network_error_count,
            after.network_error_count,
            format_delta(
                u64_to_f64(before.network_error_count),
                u64_to_f64(after.network_error_count)
            )
        ));
    }
    if before.cache_miss_attribution.total > 0 || after.cache_miss_attribution.total > 0 {
        rows.push(format!(
            "| Prompt Cache misses (non-compact) | {} | {} | {} |",
            before.cache_miss_attribution.total,
            after.cache_miss_attribution.total,
            format_delta(
                u64_to_f64(before.cache_miss_attribution.total),
                u64_to_f64(after.cache_miss_attribution.total)
            )
        ));
    }
    if before.cache_miss_attribution.sustained_collapse_runs > 0
        || after.cache_miss_attribution.sustained_collapse_runs > 0
    {
        rows.push(format!(
            "| Sustained cache collapse (>=3 misses) | {} runs ({}t) | {} runs ({}t) | - |",
            before.cache_miss_attribution.sustained_collapse_runs,
            before.cache_miss_attribution.sustained_collapse_turns,
            after.cache_miss_attribution.sustained_collapse_runs,
            after.cache_miss_attribution.sustained_collapse_turns
        ));
    }
    rows.extend([
        format!(
            "| agy-fast MCP spills (output.txt) | {} | {} | {} |",
            before.mcp_spill_calls,
            after.mcp_spill_calls,
            format_delta(
                u64_to_f64(before.mcp_spill_calls),
                u64_to_f64(after.mcp_spill_calls)
            )
        ),
        format!(
            "| agy-fast budget truncations | {} | {} | {} |",
            before.agy_truncated_calls,
            after.agy_truncated_calls,
            format_delta(
                u64_to_f64(before.agy_truncated_calls),
                u64_to_f64(after.agy_truncated_calls)
            )
        ),
        format!(
            "| agy-fast maxResults caps | {} | {} | {} |",
            before.agy_max_results_capped_calls,
            after.agy_max_results_capped_calls,
            format_delta(
                u64_to_f64(before.agy_max_results_capped_calls),
                u64_to_f64(after.agy_max_results_capped_calls)
            )
        ),
        format!(
            "| agy-fast tool errors | {} | {} | {} |",
            before.agy_error_calls,
            after.agy_error_calls,
            format_delta(
                u64_to_f64(before.agy_error_calls),
                u64_to_f64(after.agy_error_calls)
            )
        ),
        format!(
            "| agy-fast verify failures | {} | {} | {} |",
            before.agy_verify_failed_calls,
            after.agy_verify_failed_calls,
            format_delta(
                u64_to_f64(before.agy_verify_failed_calls),
                u64_to_f64(after.agy_verify_failed_calls)
            )
        ),
    ]);
    if show_rc {
        rows.push(format!(
            "| run_checks hygiene (full-mode / single-cmd) | {} | {} | - |",
            format_run_checks_hygiene_cell(before),
            format_run_checks_hygiene_cell(after)
        ));
    }
    if before.agy_cli_calls > 0 || after.agy_cli_calls > 0 {
        rows.push(format!(
            "| agy-fast dispatch (eager / lazy / cli) | {} / {} / {} | {} / {} / {} | - |",
            before.agy_eager_calls,
            before.agy_lazy_calls,
            before.agy_cli_calls,
            after.agy_eager_calls,
            after.agy_lazy_calls,
            after.agy_cli_calls
        ));
    } else {
        rows.push(format!(
            "| agy-fast dispatch (eager / lazy) | {} / {} | {} / {} | - |",
            before.agy_eager_calls,
            before.agy_lazy_calls,
            after.agy_eager_calls,
            after.agy_lazy_calls
        ));
    }
    rows.push(format!(
        "| Parallel leaks (same-MCP (diff-MCP) / multi-run_command) | {} ({}) / {} | {} ({}) / {} | - |",
        before.multi_same_mcp_turns,
        before.multi_diff_mcp_turns,
        before.multi_run_command_turns,
        after.multi_same_mcp_turns,
        after.multi_diff_mcp_turns,
        after.multi_run_command_turns
    ));
    rows.push(format!(
        "| Multimodal >=180k turns | {} | {} | {} |",
        fmt_mm(before),
        fmt_mm(after),
        format_delta(
            u64_to_f64(before.multimodal_high_ctx_turns),
            u64_to_f64(after.multimodal_high_ctx_turns)
        )
    ));
    rows.join("\n")
}

#[must_use]
pub fn format_usage_split_markdown(split: &UsageSplitMetrics) -> String {
    let overall = &split.overall;
    let wo = &split.without_agy_fast;
    let wf = &split.with_agy_fast;
    let edit_red = |m: &BenchmarkMetrics| -> f64 {
        if m.edit_file_calls > 0 {
            u64_to_f64(m.redundant_same_turn_edit_file_calls) / u64_to_f64(m.edit_file_calls)
        } else {
            0.0
        }
    };
    let ro_shell = |m: &BenchmarkMetrics| -> f64 {
        if m.run_command_calls > 0 {
            u64_to_f64(m.readonly_search_run_command_calls) / u64_to_f64(m.run_command_calls)
        } else {
            0.0
        }
    };
    let fast_sum = |m: &BenchmarkMetrics| -> u64 { m.agy_fast_tool_calls.values().copied().sum() };
    let has_mixed = overall.subagent_sessions > 0 || overall.swarm_worker_sessions > 0;
    let fmt_kinds = |m: &BenchmarkMetrics| -> String {
        format!(
            "{} / {} / {}",
            m.main_sessions, m.subagent_sessions, m.swarm_worker_sessions
        )
    };
    let fmt_mm = |m: &BenchmarkMetrics| -> String {
        if m.media_loaded_count > 0 {
            format!(
                "{} (tool:{}, user:{}; u{}/t{})",
                m.multimodal_high_ctx_turns,
                m.multimodal_high_ctx_tool_turns,
                m.multimodal_high_ctx_user_only_turns,
                m.user_media_count,
                m.tool_media_count
            )
        } else {
            format!("{} ({})", m.multimodal_high_ctx_turns, m.media_loaded_count)
        }
    };
    let top_delta = |before: f64, after: f64| -> String {
        if wo.sessions > 0 && wf.sessions > 0 {
            format_delta(before, after)
        } else {
            "-".to_string()
        }
    };

    let mut lines = vec![
        "# agy-fast Usage Split Benchmark".to_string(),
        String::new(),
        "| Metric | Overall | Without agy-fast | With agy-fast | With vs Without |".to_string(),
        "| :--- | ---: | ---: | ---: | ---: |".to_string(),
        format!(
            "| Sessions | {} | {} | {} | - |",
            overall.sessions, wo.sessions, wf.sessions
        ),
    ];
    if has_mixed {
        lines.push(format!(
            "| Session types (main / subagent / swarm) | {} | {} | {} | - |",
            fmt_kinds(overall),
            fmt_kinds(wo),
            fmt_kinds(wf)
        ));
    }
    lines.extend([
        format!(
            "| Sessions with snapshot | {} | {} | {} | - |",
            overall.sessions_with_snapshot, wo.sessions_with_snapshot, wf.sessions_with_snapshot
        ),
        format!(
            "| LLM turns | {} | {} | {} | - |",
            overall.llm_turns, wo.llm_turns, wf.llm_turns
        ),
        format!(
            "| Tool calls | {} | {} | {} | - |",
            overall.total_tool_calls, wo.total_tool_calls, wf.total_tool_calls
        ),
        format!(
            "| Logical ops (agy-fast avg packing) | {} | {} | {} | - |",
            format_logical_ops_cell(overall),
            wo.total_logical_ops,
            format_logical_ops_cell(wf)
        ),
        format!(
            "| LLM turns / 10 logical ops | {:.2} | {:.2} | {:.2} | {} |",
            overall.turns_per_10_logical_ops,
            wo.turns_per_10_logical_ops,
            wf.turns_per_10_logical_ops,
            top_delta(wo.turns_per_10_logical_ops, wf.turns_per_10_logical_ops)
        ),
        format!(
            "| Active time (s) | {:.1} | {:.1} | {:.1} | - |",
            overall.active_time_sec, wo.active_time_sec, wf.active_time_sec
        ),
        format!(
            "| Multi-tool stream wait (s) | {:.1} | {:.1} | {:.1} | - |",
            overall.stream_wait_sec, wo.stream_wait_sec, wf.stream_wait_sec
        ),
        format!(
            "| Effective throughput (tok/s) | {:.1} | {:.1} | {:.1} | {} |",
            overall.effective_tps,
            wo.effective_tps,
            wf.effective_tps,
            top_delta(wo.effective_tps, wf.effective_tps)
        ),
        format!(
            "| Single-tool turn ratio | {} | {} | {} | {} |",
            pct(overall.single_tool_turn_ratio),
            pct(wo.single_tool_turn_ratio),
            pct(wf.single_tool_turn_ratio),
            top_delta(wo.single_tool_turn_ratio, wf.single_tool_turn_ratio)
        ),
        format!(
            "| Redundant same-turn edit_file ratio | {} | {} | {} | {} |",
            pct(edit_red(overall)),
            pct(edit_red(wo)),
            pct(edit_red(wf)),
            top_delta(edit_red(wo), edit_red(wf))
        ),
        format!(
            "| Read-only search shell ratio | {} | {} | {} | {} |",
            pct(ro_shell(overall)),
            pct(ro_shell(wo)),
            pct(ro_shell(wf)),
            top_delta(ro_shell(wo), ro_shell(wf))
        ),
        format!(
            "| Average context (tokens) | {} | {} | {} | {} |",
            format_commas_u64(overall.avg_context_tokens),
            format_commas_u64(wo.avg_context_tokens),
            format_commas_u64(wf.avg_context_tokens),
            top_delta(
                u64_to_f64(wo.avg_context_tokens),
                u64_to_f64(wf.avg_context_tokens)
            )
        ),
    ]);
    if overall.over300k_context_ratio > 0.0 {
        lines.push(format!(
            "| Turns >= 300k context | {} | {} | {} | {} |",
            pct(overall.over300k_context_ratio),
            pct(wo.over300k_context_ratio),
            pct(wf.over300k_context_ratio),
            top_delta(wo.over300k_context_ratio, wf.over300k_context_ratio)
        ));
    }
    lines.push(format!(
        "| Prompt Cache hit rate | {} | {} | {} | {} |",
        pct(overall.avg_cache_hit_rate),
        pct(wo.avg_cache_hit_rate),
        pct(wf.avg_cache_hit_rate),
        top_delta(wo.avg_cache_hit_rate, wf.avg_cache_hit_rate)
    ));
    lines.push(format!(
        "| Turn gaps > 60s | {} | {} | {} | {} |",
        pct(overall.over60s_gap_ratio),
        pct(wo.over60s_gap_ratio),
        pct(wf.over60s_gap_ratio),
        top_delta(wo.over60s_gap_ratio, wf.over60s_gap_ratio)
    ));
    if overall.long_sse60s_turns > 0 {
        lines.push(format!(
            "| Long SSE turns (>=60s / >=120s) | {} / {} | {} / {} | {} / {} | - |",
            overall.long_sse60s_turns,
            overall.long_sse120s_turns,
            wo.long_sse60s_turns,
            wo.long_sse120s_turns,
            wf.long_sse60s_turns,
            wf.long_sse120s_turns
        ));
    }
    if overall.network_error_count > 0 {
        lines.push(format!(
            "| Network/SSE disconnect errors | {} | {} | {} | - |",
            overall.network_error_count, wo.network_error_count, wf.network_error_count
        ));
    }
    if overall.cache_miss_attribution.total > 0 {
        lines.push(format!(
            "| Prompt Cache misses (non-compact) | {} | {} | {} | {} |",
            overall.cache_miss_attribution.total,
            wo.cache_miss_attribution.total,
            wf.cache_miss_attribution.total,
            top_delta(
                u64_to_f64(wo.cache_miss_attribution.total),
                u64_to_f64(wf.cache_miss_attribution.total)
            )
        ));
    }
    if overall.cache_miss_attribution.sustained_collapse_runs > 0 {
        lines.push(format!(
            "| Sustained cache collapse (>=3 misses) | {} runs ({}t) | {} runs ({}t) | {} runs ({}t) | - |",
            overall.cache_miss_attribution.sustained_collapse_runs,
            overall.cache_miss_attribution.sustained_collapse_turns,
            wo.cache_miss_attribution.sustained_collapse_runs,
            wo.cache_miss_attribution.sustained_collapse_turns,
            wf.cache_miss_attribution.sustained_collapse_runs,
            wf.cache_miss_attribution.sustained_collapse_turns
        ));
    }
    let ov_cli = if overall.agy_cli_calls > 0 {
        format!(", cli:{}", overall.agy_cli_calls)
    } else {
        String::new()
    };
    let wf_cli = if wf.agy_cli_calls > 0 {
        format!(", cli:{}", wf.agy_cli_calls)
    } else {
        String::new()
    };
    lines.push(format!(
        "| agy-fast tool calls | {} (eager:{}, lazy:{}{ov_cli}) | 0 | {} (search:{}, edit:{}, slice:{}, outline:{}, check:{}; eager:{}, lazy:{}{wf_cli}) | - |",
        fast_sum(overall),
        overall.agy_eager_calls,
        overall.agy_lazy_calls,
        fast_sum(wf),
        tool_cnt(wf, "batch_search"),
        tool_cnt(wf, "apply_edits"),
        tool_cnt(wf, "read_slices"),
        tool_cnt(wf, "quick_outline"),
        tool_cnt(wf, "run_checks"),
        wf.agy_eager_calls,
        wf.agy_lazy_calls,
    ));
    lines.push(format!(
        "| agy-fast health (spills / budget-truncs / max-results / errs / verify-fails) | {} / {} / {} / {} / {} | 0 / 0 / 0 / 0 / 0 | {} / {} / {} / {} / {} | - |",
        overall.mcp_spill_calls,
        overall.agy_truncated_calls,
        overall.agy_max_results_capped_calls,
        overall.agy_error_calls,
        overall.agy_verify_failed_calls,
        wf.mcp_spill_calls,
        wf.agy_truncated_calls,
        wf.agy_max_results_capped_calls,
        wf.agy_error_calls,
        wf.agy_verify_failed_calls
    ));
    if tool_cnt(overall, "run_checks") > 0 {
        lines.push(format!(
            "| run_checks hygiene (full-mode / single-cmd) | {} | - | {} | - |",
            format_run_checks_hygiene_cell(overall),
            format_run_checks_hygiene_cell(wf)
        ));
    }
    if overall.agy_unpaired_result_calls > 0 {
        lines.push(format!(
            "| agy-fast unpaired results | {} | 0 | {} | - |",
            overall.agy_unpaired_result_calls, wf.agy_unpaired_result_calls
        ));
    }
    if overall.agy_corrupted_arg_calls > 0 {
        lines.push(format!(
            "| agy-fast corrupted-arg calls | {} ({:.1}s) | 0 | {} ({:.1}s) | - |",
            overall.agy_corrupted_arg_calls,
            overall.agy_corrupted_arg_wasted_sec,
            wf.agy_corrupted_arg_calls,
            wf.agy_corrupted_arg_wasted_sec
        ));
    }
    if overall.swarm_worker_sessions > 0 {
        lines.push(format!(
            "| Swarm worker sessions | {} | {} | {} | - |",
            overall.swarm_worker_sessions, wo.swarm_worker_sessions, wf.swarm_worker_sessions
        ));
    }
    lines.push(format!(
        "| Parallel leaks (same-MCP (diff-MCP) / multi-run_command) | {} ({}) / {} | {} ({}) / {} | {} ({}) / {} | - |",
        overall.multi_same_mcp_turns,
        overall.multi_diff_mcp_turns,
        overall.multi_run_command_turns,
        wo.multi_same_mcp_turns,
        wo.multi_diff_mcp_turns,
        wo.multi_run_command_turns,
        wf.multi_same_mcp_turns,
        wf.multi_diff_mcp_turns,
        wf.multi_run_command_turns
    ));
    lines.push(format!(
        "| Multimodal >=180k turns (media) | {} | {} | {} | - |",
        fmt_mm(overall),
        fmt_mm(wo),
        fmt_mm(wf)
    ));

    if has_mixed && let Some(by_kind) = &split.by_session_kind {
        for (heading, bucket) in [
            ("## Main Sessions Only (Apples-to-Apples)", &by_kind.main),
            ("## Subagent Sessions Only", &by_kind.subagent),
            ("## Swarm Worker Sessions Only", &by_kind.swarm),
        ] {
            if bucket.overall.sessions == 0 {
                continue;
            }
            let ko = &bucket.overall;
            let kwo = &bucket.without_agy_fast;
            let kwf = &bucket.with_agy_fast;
            let delta = |b: f64, a: f64| -> String {
                if kwo.sessions > 0 && kwf.sessions > 0 {
                    format_delta(b, a)
                } else {
                    "-".to_string()
                }
            };
            lines.extend([
                String::new(),
                heading.to_string(),
                String::new(),
                "| Metric | Overall | Without agy-fast | With agy-fast | With vs Without |"
                    .to_string(),
                "| :--- | ---: | ---: | ---: | ---: |".to_string(),
                format!(
                    "| Sessions | {} | {} | {} | - |",
                    ko.sessions, kwo.sessions, kwf.sessions
                ),
                format!(
                    "| LLM turns | {} | {} | {} | - |",
                    ko.llm_turns, kwo.llm_turns, kwf.llm_turns
                ),
                format!(
                    "| Logical ops (agy-fast avg packing) | {} | {} | {} | - |",
                    format_logical_ops_cell(ko),
                    kwo.total_logical_ops,
                    format_logical_ops_cell(kwf)
                ),
                format!(
                    "| LLM turns / 10 logical ops | {:.2} | {:.2} | {:.2} | {} |",
                    ko.turns_per_10_logical_ops,
                    kwo.turns_per_10_logical_ops,
                    kwf.turns_per_10_logical_ops,
                    delta(kwo.turns_per_10_logical_ops, kwf.turns_per_10_logical_ops)
                ),
                format!(
                    "| Effective throughput (tok/s) | {:.1} | {:.1} | {:.1} | {} |",
                    ko.effective_tps,
                    kwo.effective_tps,
                    kwf.effective_tps,
                    delta(kwo.effective_tps, kwf.effective_tps)
                ),
                format!(
                    "| Average context (tokens) | {} | {} | {} | {} |",
                    format_commas_u64(ko.avg_context_tokens),
                    format_commas_u64(kwo.avg_context_tokens),
                    format_commas_u64(kwf.avg_context_tokens),
                    delta(
                        u64_to_f64(kwo.avg_context_tokens),
                        u64_to_f64(kwf.avg_context_tokens)
                    )
                ),
                format!(
                    "| Prompt Cache hit rate | {} | {} | {} | {} |",
                    pct(ko.avg_cache_hit_rate),
                    pct(kwo.avg_cache_hit_rate),
                    pct(kwf.avg_cache_hit_rate),
                    delta(kwo.avg_cache_hit_rate, kwf.avg_cache_hit_rate)
                ),
                format!(
                    "| Turn gaps > 60s | {} | {} | {} | {} |",
                    pct(ko.over60s_gap_ratio),
                    pct(kwo.over60s_gap_ratio),
                    pct(kwf.over60s_gap_ratio),
                    delta(kwo.over60s_gap_ratio, kwf.over60s_gap_ratio)
                ),
            ]);
        }
    }

    if wf.sessions > 0 {
        let wf_diag =
            format_diagnostics_markdown(&evaluate_benchmark_diagnostics(wf, Some(overall)));
        if !wf_diag.is_empty() {
            lines.push(String::new());
            lines.push(wf_diag);
        }
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzes_basic_jsonl_session() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let file = dir.path().join("transcript.jsonl");
        let content = [
            r#"{"step_index":0,"type":"SYSTEM_MESSAGE","content":"[agy-fast startup snapshot]","created_at":"2026-11-19T10:00:00.000Z"}"#,
            r#"{"step_index":1,"type":"USER_INPUT","content":"<USER_REQUEST>hi</USER_REQUEST>","created_at":"2026-11-19T10:00:01.000Z"}"#,
            r#"{"step_index":2,"type":"PLANNER_RESPONSE","created_at":"2026-11-19T10:00:02.000Z","input_tokens":5000,"cache_read_tokens":15000,"output_tokens":300,"tool_calls":[{"id":"c1","name":"mcp_agy-fast_fast_batch_search","args":{"queries":[{"type":"text","pattern":"foo"},{"type":"text","pattern":"bar"}]}}]}"#,
            r#"{"step_index":3,"type":"GENERIC","tool_call_id":"c1","created_at":"2026-11-19T10:00:05.000Z","content":"ok"}"#,
        ]
        .join("\n");
        fs::write(&file, content).map_err(|e| e.to_string())?;

        let mut opts = AnalyzeOptions::default();
        let metrics = analyze_paths(&[dir.path().to_string_lossy().into_owned()], &mut opts)?;
        assert_eq!(metrics.sessions, 1);
        assert_eq!(metrics.sessions_with_agy_fast, 1);
        assert_eq!(metrics.sessions_with_snapshot, 1);
        assert_eq!(metrics.agy_eager_calls, 1);
        assert_eq!(metrics.agy_fast_logical_ops, 2);
        assert_eq!(metrics.total_logical_ops, 2);
        assert!(format_metrics_markdown(&metrics).contains("# agy-fast Transcript Benchmark"));

        let split =
            analyze_paths_by_usage(&[dir.path().to_string_lossy().into_owned()], &mut opts)?;
        assert_eq!(split.with_agy_fast.sessions, 1);
        assert_eq!(split.without_agy_fast.sessions, 0);
        assert!(format_usage_split_markdown(&split).contains("# agy-fast Usage Split Benchmark"));
        assert!(
            format_compare_markdown(&metrics, &metrics, &CompareLabels::default()).contains("0.0%")
        );
        Ok(())
    }

    #[test]
    fn readonly_shell_and_cli_detection() {
        assert!(is_readonly_search_shell(
            "rg foo src/ | head -n 20 2>/dev/null"
        ));
        assert!(!is_readonly_search_shell("sed -i 's/a/b/' file.txt"));
        assert!(!is_readonly_search_shell("rg foo > out.txt"));

        let inv =
            extract_agy_fast_cli_invocation("agy-fast-mcp --cli search --text foo --text bar");
        assert!(inv.is_some());
        if let Some(i) = inv {
            assert_eq!(i.tool, "batch_search");
            assert_eq!(count_cli_logical_ops(&i, None), 2);
        }
    }

    #[test]
    fn skips_oversized_jsonl_line_without_aborting_file() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let file = dir.path().join("oversized.jsonl");
        let oversized = "x".repeat(MAX_TRANSCRIPT_LINE_BYTES + 128);
        let valid = r#"{"step_index":0,"type":"PLANNER_RESPONSE","input_tokens":10}"#;
        fs::write(&file, format!("{oversized}\n{valid}\n")).map_err(|e| e.to_string())?;

        let (steps, malformed) =
            parse_transcript_jsonl_file_detailed(&file).map_err(|e| e.to_string())?;
        assert_eq!(malformed, 1);
        assert_eq!(steps.len(), 1);
        Ok(())
    }

    #[test]
    fn guards_non_finite_and_extreme_metric_floats() {
        assert_eq!(
            value_to_non_neg_f64(Some(&serde_json::json!(1e20))).to_bits(),
            1e15_f64.to_bits()
        );
        assert_eq!(
            value_to_non_neg_f64(Some(&serde_json::json!("NaN"))).to_bits(),
            0.0_f64.to_bits()
        );
        assert_eq!(
            value_to_non_neg_f64(Some(&serde_json::json!("inf"))).to_bits(),
            0.0_f64.to_bits()
        );
        assert_eq!(
            value_to_non_neg_f64(Some(&serde_json::json!(-5.0))).to_bits(),
            0.0_f64.to_bits()
        );
        assert_eq!(round2(f64::NAN).to_bits(), 0.0_f64.to_bits());
        assert_eq!(round2(f64::INFINITY).to_bits(), 0.0_f64.to_bits());
        assert_eq!(round2(f64::MAX).to_bits(), 0.0_f64.to_bits());
        assert!((round2(1.236) - 1.24).abs() < 1e-12);
        assert_eq!(format_delta(f64::NAN, 10.0), "n/a");
        assert_eq!(format_delta(10.0, f64::INFINITY), "n/a");
        assert_eq!(format_delta(f64::MIN_POSITIVE, f64::MAX), "n/a");
    }

    #[cfg(unix)]
    #[test]
    fn walk_confines_symlinks_to_input_root() -> Result<(), String> {
        let outer = tempfile::tempdir().map_err(|e| e.to_string())?;
        let root = outer.path().join("root");
        let sub = root.join("sub");
        let outside = outer.path().join("outside");
        fs::create_dir_all(&sub).map_err(|e| e.to_string())?;
        fs::create_dir_all(&outside).map_err(|e| e.to_string())?;

        let inside_file = sub.join("transcript.jsonl");
        let outside_file = outside.join("secret.jsonl");
        fs::write(&inside_file, "{}\n").map_err(|e| e.to_string())?;
        fs::write(&outside_file, "{}\n").map_err(|e| e.to_string())?;

        std::os::unix::fs::symlink(&outside_file, root.join("escape.jsonl"))
            .map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(&outside, root.join("escape_dir")).map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(root.join("missing.jsonl"), root.join("broken.jsonl"))
            .map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(&inside_file, root.join("inside_link.jsonl"))
            .map_err(|e| e.to_string())?;

        let mut skipped = Vec::new();
        let found = collect_transcript_files(&[root.to_string_lossy().into_owned()], &mut skipped);
        assert_eq!(found.len(), 1);
        assert!(!found.iter().any(|p| p.contains("escape")));
        assert!(!found.iter().any(|p| p.contains("secret")));
        Ok(())
    }
}

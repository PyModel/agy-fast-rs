use std::sync::LazyLock;

use indexmap::IndexMap;
use jiff::Timestamp;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::session_identity::IdentityScan;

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

/// Steps selected for analysis, plus the identity of the whole session.
///
/// A time filter can drop the opening request, so identity always covers every step.
#[derive(Debug, Clone)]
pub struct LoadedSession {
    pub steps: Vec<TranscriptStep>,
    pub identity: SessionIdentity,
}

impl LoadedSession {
    /// Build a [`LoadedSession`] from already-parsed steps.
    ///
    /// Prefer [`super::load_transcript_jsonl`] or [`super::load_transcript_jsonl_file`] when
    /// loading raw JSONL so malformed, oversized, or non-UTF-8 lines before the first
    /// `PLANNER_RESPONSE` keep `startup_model` unestablished.
    #[must_use]
    pub fn new(steps: Vec<TranscriptStep>) -> Self {
        let mut scan = IdentityScan::default();
        for step in &steps {
            scan.observe(step);
        }
        Self {
            identity: scan.finish(),
            steps,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIdentity {
    pub kind: SessionKind,
    pub has_startup_snapshot: bool,
    /// Canonical model from the transcript's very first `PLANNER_RESPONSE` (before time-window
    /// filtering), or `None` when unknown or unestablished.
    pub startup_model: Option<String>,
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
    /// Subset of `model_switch` where the model changed mid-turn without an intervening `USER_INPUT`
    /// (Orchestrator Planner↔Executor handoffs or automatic mid-turn switches).
    #[serde(default)]
    pub orchestrator_handoff: u64,
    /// Subset of `model_switch` where the model changed across a `USER_INPUT` turn boundary.
    #[serde(default)]
    pub manual_model_switch: u64,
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
    #[serde(default)]
    pub total_input_tokens: u64,
    #[serde(default)]
    pub total_cache_read_tokens: u64,
    pub total_output_tokens: u64,
    #[serde(default)]
    pub total_estimated_thinking_tokens: u64,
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
    #[serde(default)]
    pub agy_spill_calls: u64,
    pub agy_truncated_calls: u64,
    pub agy_max_results_capped_calls: u64,
    pub agy_error_calls: u64,
    pub agy_verify_failed_calls: u64,
    pub agy_unpaired_result_calls: u64,
    pub agy_corrupted_arg_calls: u64,
    pub agy_corrupted_arg_wasted_sec: f64,
    pub agy_corrupted_arg_wasted_out_tokens: u64,
    /// Time of the latest corrupted call. A call without a time counts as `i64::MAX`.
    #[serde(skip)]
    pub agy_corrupted_arg_last_ms: Option<i64>,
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

pub(super) const DEFAULT_TRANSCRIPT_READ_CONCURRENCY: usize = 8;
pub(super) const MAX_TRANSCRIPT_READ_CONCURRENCY: usize = 32;
pub(super) const MAX_TRANSCRIPT_LINE_BYTES: usize = 4 * 1024 * 1024;

pub(super) const BLOCKING_TOOLS: &[&str] = &[
    "ask_question",
    "swarm_wait",
    "schedule",
    "manage_subagents",
    "wait_for_subagents",
];
pub(super) const UI_PROGRESS_TOOLS: &[&str] = &["update_focus", "update_steps"];
pub(super) const PLAN_MODE_TOOLS: &[&str] = &["enter_plan_mode", "exit_plan_mode"];
pub(super) const READONLY_SIMPLE_CMDS: &[&str] = &[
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
pub(super) const BENIGN_GLUE_CMDS: &[&str] = &[
    "cd", "true", ":", "echo", "printf", "pwd", "sort", "uniq", "cut", "tr", "nl", "column", "rev",
    "paste", "fold", "basename", "dirname", "less", "more",
];
pub(super) const FIND_MUTATING_ARGS: &[&str] = &[
    "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf", "-fls",
];
pub(super) const FD_MUTATING_ARGS: &[&str] = &["-x", "--exec", "-X", "--exec-batch"];
pub(super) const GIT_GLOBAL_VALUE_FLAGS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--super-prefix",
    "--config-env",
];
pub(super) const GIT_GLOBAL_BOOL_FLAGS: &[&str] = &[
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
pub(super) const GIT_ALWAYS_READONLY_SUBCMDS: &[&str] = &[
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
pub(super) const GIT_BRANCH_VALUE_FLAGS: &[&str] = &[
    "--contains",
    "--no-contains",
    "--merged",
    "--no-merged",
    "--points-at",
    "--sort",
    "--format",
];
pub(super) const KNOWN_SYSTEM_BIN_PREFIXES: &[&str] = &[
    "/bin/",
    "/usr/bin/",
    "/usr/local/bin/",
    "/opt/homebrew/bin/",
];
pub(super) const ALWAYS_SKIP_DIRS: &[&str] = &["chunks", "node_modules", ".git"];
pub(super) const BRAIN_SKIP_DIRS: &[&str] = &[
    "scratch",
    "swarm",
    "media",
    ".tempmediaStorage",
    ".user_uploaded",
    "browser_sandbox",
    "browser_evidence",
];
pub(super) const SYSTEM_GENERATED_SKIP_DIRS: &[&str] = &["steps", "messages", "tasks"];

pub(super) const CLI_CHECK_VALUE_FLAGS: &[&str] = &[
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
pub(super) const CLI_SEARCH_QUERY_FLAGS: &[&str] = &[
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
pub(super) const CLI_SEARCH_VALUE_FLAGS: &[&str] = &[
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
pub(super) const CLI_EDIT_VALUE_FLAGS: &[&str] = &[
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
pub(super) const CLI_SLICE_VALUE_FLAGS: &[&str] = &[
    "--session",
    "-p",
    "--pack",
    "--path",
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
pub(super) const CLI_OUTLINE_VALUE_FLAGS: &[&str] = &[
    "--cwd",
    "--max-chars",
    "--json",
    "--json-b64",
    "--file",
    "--from-file",
    "--mode",
];

pub(super) static NETWORK_DISCONNECT_ERROR_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)broken pipe|stream (?:was )?interrupted|tls handshake timeout|oauth2\.googleapis\.com/token[^\n]*eof|stream reading error|connection reset by peer|\beconnreset\b|context deadline exceeded|i/o timeout|socket hang up|use of closed network connection|\b(?:http2|http/2)[^\n]*(?:goaway|rst_stream)|(?:stream|connection|http|api|network|request|response|transport|proxy|tls|read|write|client|server)[^\n]*(?:unexpected eof|:\s*eof\b)").ok()
});
pub(super) static PLAN_MODE_NOTICE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\[plan review(?: due)?\]|Plan mode is (?:on|off):").ok());
pub(super) static NULL_REDIRECT_TARGET_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:/dev/null|nul|\$null)$").ok());
pub(super) static AGY_FAST_TOOL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?:^|[_:./-])(batch_search|apply_edits|read_slices|quick_outline|run_checks)$")
        .ok()
});
pub(super) static TRUNCATED_MARKER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"<truncated \d+ bytes>").ok());
pub(super) static TRUNCATED_STRIP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\r?\n?<truncated \d+ bytes>\r?\n?").ok());
pub(super) static ENV_NAME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").ok());
pub(super) static FD_TARGET_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:\d+|-)$").ok());
pub(super) static GIT_TAG_N_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^-n\d*$").ok());
pub(super) static ENV_ASSIGN_TOKEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").ok());
pub(super) static FAST_SERVER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[_:/-])fast$").ok());
pub(super) static AGY_FAST_SERVER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)agy-fast").ok());
pub(super) static LINE_RANGE_HEAD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^L?\d+").ok());
pub(super) static LINE_RANGE_TAIL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r":\d+(?:-\d+)?(?:\s*,\s*\d+(?:-\d+)?)*$").ok());
pub(super) static RUN_CHECKS_BUILD_TEST_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[\s;&|()])(?:(?:npm|pnpm|yarn|bun)\s+(?:run\s+|exec\s+)?(?:test|build|typecheck|lint|check|smoke|validate|verify|bench\w*|pack\w*)\b|(?:npx|pnpm\s+exec|bunx)\s+(?:tsc|vue-tsc|vitest|jest|mocha|eslint|biome|oxlint|prettier|tsx|playwright|cypress)\b|(?:tsc|vue-tsc|vitest|jest|mocha|pytest|mypy|ruff|eslint|biome|oxlint|flake8|mvn|gradle|\./gradlew|xcodebuild)\b|cargo\s+(?:test|check|build|clippy|fmt)\b|go\s+(?:test|build|vet)\b|swift\s+(?:build|test)\b|dotnet\s+(?:build|test)\b|node\s+(?:--test|--check)\b|make\s+(?:test|check|build)\b)").ok()
});
pub(super) static B64_VALID_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9+/_-]+={0,2}$").ok());
pub(super) static SUBAGENT_MESSAGE_SENDER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\[Message\]\s[^\r\n]*\bsender=([^\s\]]+)").ok());
pub(super) static HOST_METADATA_PREFIX_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:Created At|Completed At):[^\r\n]*(?:\r?\n|$)|\r?\n)+").ok()
});
pub(super) static HOST_SPILL_FIRST_LINE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:The output was large and was saved to:|(?:The (?:tool's |command's )?|Tool |Command )?output was truncated\b[^\r\n]*output\.txt)").ok()
});
pub(super) static HOST_SPILL_MULTILINE_HEAD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:The (?:tool's |command's )?|Tool |Command )?output was truncated\b").ok()
});
pub(super) static AGY_SPILL_FOOTER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?:^|\n)\.\.\.\s*\[(?:Full output saved:|Output saved \(capped at )").ok()
});
pub(super) static AGY_BUDGET_TRUNCATED_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|\n)\.\.\.\s*\[truncated:").ok());
pub(super) static AGY_MAX_RESULTS_CAPPED_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|\n)\.\.\.\s*\[truncated(?: at \d+|; showing )").ok());
pub(super) static AGY_ERROR_HEAD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:Encountered error in step execution|Error invalid tool call|Partial edit applied|Atomic edit aborted)\b").ok()
});
pub(super) static AGY_VERIFY_FAILED_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|\n)Verify \[(?:FAIL\b|TIMEOUT\b|ERROR\b)").ok());
pub(super) static CLI_EXIT_CODE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^Command exited with code (\d+)\.\s*(?:\r?\n)+(?:Command output:\r?\n)?").ok()
});
pub(super) static CLI_CHECKS_SUMMARY_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^Checks:\s+\d+/\d+\s+passed,").ok());
pub(super) static BIN_EXT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\.(?:exe|cmd|bat|ps1)$").ok());

pub(super) fn re_is_match(re: &LazyLock<Option<Regex>>, text: &str) -> bool {
    re.as_ref().is_some_and(|r| r.is_match(text))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "metric counts are small integers and ratios are displayed to 1-2 decimal places"
)]
pub(super) fn u64_to_f64(n: u64) -> f64 {
    n as f64
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "token counts are non-negative finite values rounded before casting"
)]
pub(super) fn non_neg_f64_to_u64(n: f64) -> u64 {
    if !n.is_finite() || n <= 0.0 {
        0
    } else {
        n.round() as u64
    }
}

pub(super) fn value_to_non_neg_f64(val: Option<&Value>) -> f64 {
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

pub(super) fn value_to_i64_index(val: Option<&Value>) -> Option<i64> {
    let Value::Number(n) = val? else {
        return None;
    };
    n.as_i64()
}

pub(super) fn value_as_non_empty_str(val: Option<&Value>) -> Option<&str> {
    let s = val?.as_str()?.trim();
    (!s.is_empty()).then_some(s)
}

pub(super) fn serialize_error_field(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

pub(super) fn has_network_disconnect_error(error: Option<&Value>, content: Option<&Value>) -> bool {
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
    crate::phase2::benchmark::parse_time_filter(
        raw,
        crate::phase2::benchmark::ParseTimeFilterOptions::default(),
    )
}

/// Like [`parse_time_ms`], but returns `None` for clock-dependent relative values
/// (such as `"now"`, `"today"`, `"yesterday"`, or `"1d"`) whose resolved epoch changes over time.
#[must_use]
pub(crate) fn parse_absolute_time_ms(iso: Option<&str>) -> Option<i64> {
    let raw = iso?.trim();
    if raw.is_empty() || crate::phase2::benchmark::is_clock_dependent_time_expr(raw) {
        return None;
    }
    if let Ok(ts) = raw.parse::<Timestamp>() {
        return Some(ts.as_millisecond());
    }
    crate::phase2::benchmark::parse_time_filter(
        raw,
        crate::phase2::benchmark::ParseTimeFilterOptions::default(),
    )
}

pub(super) fn unescape_truncated_json_inner(input: &str) -> String {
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

pub(super) fn unwrap_json_string(val: Option<&Value>) -> String {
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

pub(super) fn get_call_args(call: &TranscriptToolCall) -> Option<Map<String, Value>> {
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

pub(super) fn get_command_string(args: Option<&Map<String, Value>>) -> String {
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

pub(super) fn get_target_path(args: Option<&Map<String, Value>>) -> String {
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

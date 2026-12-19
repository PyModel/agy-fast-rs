//! Port of `src/tools/batch-search.ts`.

pub mod content;
pub mod format;
pub mod git;
pub mod glob_fuzzy;
pub mod smart;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde_json::{Map, Value};
use tokio::task::JoinSet;

use crate::protocol::mcp::McpToolResult;
use crate::utils::arg_validation::{
    CorruptedItem, EXAMPLE_BATCH_SEARCH, ParsedArrayResult, format_corrupted_array_error,
    is_plain_object, parse_maybe_json_array, with_validation_example,
};
use crate::utils::fs_utils::{DirCache, WalkResult, resolve_path};
use crate::utils::gitignore::{DEFAULT_MAX_IGNORE_CACHE_ENTRIES, IgnoreCache};
use crate::utils::output_filter::{
    DEFAULT_INLINE_MAX_BYTES, TruncateMode, compute_water_fill_budgets, fit_sections_to_byte_budget,
};
use crate::utils::spill::{ReserveSpillOptions, SpillToolName, reserve_spill};
use crate::utils::utf16::{js_trim, utf16_len};
use crate::utils::workspace_cache::format_did_you_mean_suffix_sync;

use self::content::{
    ContentSearchResult, FileMatches, MAX_CONTEXT_LINES, PERMISSION_DENIED_WARNING,
    format_matched_file_header, is_fusable_directory_content_query, run_content_search_in_process,
    run_fused_content_searches_in_process, should_include_hidden,
};
use self::format::{BudgetedContentParams, format_budgeted_content_section, format_file_matches};
use self::git::run_git_query;
use self::glob_fuzzy::{has_glob_fallback_candidate, run_fuzzy_query, run_glob_query};
use self::smart::{
    CustomFitFn, SymbolModeOpts, build_enclosing_section, build_symbol_regex_pattern,
    build_symbol_section, run_related_query,
};

const DEFAULT_BATCH_SEARCH_CALL_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_WALK_TIMEOUT_MS: u64 = 12_000;
const DEFAULT_WALK_MAX_DIRS: usize = 20_000;
const DEFAULT_DIR_CACHE_MAX_ENTRIES: usize = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchQueryType {
    Text,
    Regex,
    Glob,
    Fuzzy,
    Git,
    Symbol,
    Related,
}

impl SearchQueryType {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "text" => Some(Self::Text),
            "regex" => Some(Self::Regex),
            "glob" => Some(Self::Glob),
            "fuzzy" => Some(Self::Fuzzy),
            "git" => Some(Self::Git),
            "symbol" => Some(Self::Symbol),
            "related" => Some(Self::Related),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputMode {
    #[default]
    Content,
    FilesWithMatches,
    Count,
}

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub query_type: SearchQueryType,
    pub pattern: String,
    pub path: Option<String>,
    pub cwd: Option<String>,
    pub glob: Option<String>,
    pub file_type: Option<String>,
    pub multiline: Option<bool>,
    pub enclosing: Option<bool>,
    pub output_mode: OutputMode,
    pub sort_by: Option<String>,
    pub case_sensitive: Option<bool>,
    pub context_lines: Option<Value>,
    pub max_results: Option<Value>,
}

type BatchWalkKey = (PathBuf, bool);
type BatchWalkCell = Arc<OnceLock<WalkResult>>;

/// Single-flight per-call directory walk cache coalescing concurrent walks targeting the same
/// `(root, include_hidden)` across parallel queries within one `batch_search` invocation.
#[derive(Default)]
pub(crate) struct BatchWalkCache {
    entries: Mutex<HashMap<BatchWalkKey, BatchWalkCell>>,
}

impl BatchWalkCache {
    pub(crate) fn get_or_walk<F>(&self, root: &Path, include_hidden: bool, walk_fn: F) -> WalkResult
    where
        F: FnOnce() -> WalkResult,
    {
        let cell = {
            let mut guard = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(
                guard
                    .entry((root.to_path_buf(), include_hidden))
                    .or_insert_with(|| Arc::new(OnceLock::new())),
            )
        };
        cell.get_or_init(walk_fn).clone()
    }
}

#[derive(Clone)]
pub(crate) struct QueryBudgetContext {
    pub call_deadline: Instant,
    pub walk_timeout_ms: u64,
    pub walk_max_dirs: usize,
    pub dir_cache: Option<Arc<DirCache>>,
    pub ignore_cache: Option<Arc<IgnoreCache>>,
    pub walk_cache: Option<Arc<BatchWalkCache>>,
}

impl QueryBudgetContext {
    pub(crate) fn remaining_ms(&self) -> u64 {
        let now = Instant::now();
        if now >= self.call_deadline {
            0
        } else {
            u64::try_from(self.call_deadline.duration_since(now).as_millis()).unwrap_or(u64::MAX)
        }
    }

    pub(crate) fn effective_walk_timeout_ms(&self) -> u64 {
        self.walk_timeout_ms.min(self.remaining_ms())
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "bounds-checked JS Math.trunc clamp"
)]
pub(crate) fn clamp_usize_opt(
    val: Option<&Value>,
    min: usize,
    max: usize,
    fallback: usize,
) -> usize {
    let Some(v) = val else {
        return fallback;
    };
    let num: f64 = match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => {
            let trimmed = js_trim(s);
            if trimmed.is_empty() {
                return fallback;
            }
            trimmed.parse::<f64>().unwrap_or(f64::NAN)
        }
        _ => return fallback,
    };
    if !num.is_finite() {
        return fallback;
    }
    let trunc = num.trunc();
    if trunc <= 0.0 {
        return min;
    }
    if trunc >= max as f64 {
        return max;
    }
    (trunc as usize).clamp(min, max)
}

fn value_as_js_string(val: Option<&Value>) -> String {
    match val {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn non_null<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    map.get(key).filter(|v| !v.is_null())
}

fn non_null_non_empty_str<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    map.get(key)
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
}

struct ExecutedContentResult {
    files: Vec<FileMatches>,
    total_matches: usize,
    truncated: bool,
    context_lines: usize,
    permission_denied: bool,
}

struct ExecutedQuerySection {
    text: String,
    header: String,
    schema_error: bool,
    custom_fit: Option<CustomFitFn>,
    content_result: Option<ExecutedContentResult>,
}

fn wrap_custom_fit_with_perm_note(
    custom_fit: Option<CustomFitFn>,
    perm_note: &'static str,
) -> Option<CustomFitFn> {
    let fit = custom_fit?;
    if perm_note.is_empty() {
        return Some(fit);
    }
    let note_chars = utf16_len(perm_note);
    let note_bytes = perm_note.len();
    Some(Box::new(move |char_budget: usize, byte_budget: usize| {
        if char_budget <= note_chars || byte_budget <= note_bytes {
            return fit(char_budget, byte_budget);
        }
        fit(char_budget - note_chars, byte_budget - note_bytes)
            .map(|fitted| format!("{fitted}{perm_note}"))
    }))
}

fn schema_err(header: String, msg: &str) -> ExecutedQuerySection {
    let full = with_validation_example(msg, EXAMPLE_BATCH_SEARCH);
    ExecutedQuerySection {
        text: format!("{header}\nERROR: {full}"),
        header,
        schema_error: true,
        custom_fit: None,
        content_result: None,
    }
}

fn runtime_err(header: String, msg: &str) -> ExecutedQuerySection {
    ExecutedQuerySection {
        text: format!("{header}\nERROR: {msg}"),
        header,
        schema_error: false,
        custom_fit: None,
        content_result: None,
    }
}

fn parse_optional_string(
    map: &Map<String, Value>,
    key: &str,
    err_msg: &'static str,
) -> Result<Option<String>, &'static str> {
    match non_null(map, key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(err_msg),
    }
}

fn parse_optional_bool(
    map: &Map<String, Value>,
    key: &str,
    err_msg: &'static str,
) -> Result<Option<bool>, &'static str> {
    match non_null(map, key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(err_msg),
    }
}

struct ParsedQuery {
    index: usize,
    header: String,
    query: SearchQuery,
    effective_path: Option<String>,
    search_root: PathBuf,
}

fn parse_raw_query(
    raw_query: &Map<String, Value>,
    index: usize,
    base_cwd: &Path,
) -> Result<ParsedQuery, ExecutedQuerySection> {
    let path_str = non_null(raw_query, "path")
        .and_then(Value::as_str)
        .map(js_trim)
        .filter(|s| !s.is_empty());
    let cwd_str = non_null(raw_query, "cwd")
        .and_then(Value::as_str)
        .map(js_trim)
        .filter(|s| !s.is_empty());
    let effective_path = path_str.or(cwd_str);

    let type_disp = value_as_js_string(raw_query.get("type"));
    let pat_disp = value_as_js_string(raw_query.get("pattern"));
    let header = match effective_path {
        Some(ep) => format!("## Query {} [{type_disp}] {pat_disp} (in {ep})", index + 1),
        None => format!("## Query {} [{type_disp}] {pat_disp}", index + 1),
    };

    let Some(pattern) = raw_query
        .get("pattern")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return Err(schema_err(
            header,
            "Query 'pattern' must be a non-empty string",
        ));
    };

    let path = match parse_optional_string(raw_query, "path", "Query 'path' must be a string path")
    {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(header, msg)),
    };
    let cwd = match parse_optional_string(raw_query, "cwd", "Query 'cwd' must be a string path") {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(header, msg)),
    };
    let glob = match parse_optional_string(raw_query, "glob", "Query 'glob' must be a string") {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(header, msg)),
    };
    let file_type = match parse_optional_string(raw_query, "fileType", "fileType must be a string")
    {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(header, msg)),
    };
    let multiline = match parse_optional_bool(raw_query, "multiline", "multiline must be a boolean")
    {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(header, msg)),
    };
    let enclosing = match parse_optional_bool(raw_query, "enclosing", "enclosing must be a boolean")
    {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(header, msg)),
    };
    let case_sensitive = match parse_optional_bool(
        raw_query,
        "caseSensitive",
        "caseSensitive must be a boolean",
    ) {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(header, msg)),
    };

    let output_mode = match non_null_non_empty_str(raw_query, "outputMode") {
        None => OutputMode::Content,
        Some(Value::String(s)) => match s.as_str() {
            "content" => OutputMode::Content,
            "files_with_matches" => OutputMode::FilesWithMatches,
            "count" => OutputMode::Count,
            _ => return Err(schema_err(header, "Invalid outputMode")),
        },
        Some(_) => return Err(schema_err(header, "Invalid outputMode")),
    };

    let sort_by = match non_null_non_empty_str(raw_query, "sortBy") {
        None => None,
        Some(Value::String(s)) if s == "path" || s == "mtime" => Some(s.clone()),
        Some(_) => return Err(schema_err(header, "Invalid sortBy")),
    };

    let Some(query_type) = raw_query
        .get("type")
        .and_then(Value::as_str)
        .and_then(SearchQueryType::parse)
    else {
        return Err(schema_err(
            header,
            &format!("Unsupported query type: {type_disp}"),
        ));
    };

    if query_type == SearchQueryType::Symbol && js_trim(&pattern).is_empty() {
        return Err(schema_err(
            header,
            "Symbol 'pattern' must be a non-empty identifier",
        ));
    }

    let query = SearchQuery {
        query_type,
        pattern,
        path,
        cwd,
        glob,
        file_type,
        multiline,
        enclosing,
        output_mode,
        sort_by,
        case_sensitive,
        context_lines: non_null(raw_query, "contextLines").cloned(),
        max_results: non_null(raw_query, "maxResults").cloned(),
    };

    let search_root: PathBuf = match effective_path {
        Some(ep) => resolve_path(ep, Some(base_cwd)),
        None => base_cwd.to_path_buf(),
    };

    Ok(ParsedQuery {
        index,
        header,
        query,
        effective_path: effective_path.map(str::to_string),
        search_root,
    })
}

struct ContentQueryMeta {
    sym_name: String,
    requested_max: usize,
    summary_mode: bool,
}

fn prepare_content_exec_query(query: &SearchQuery) -> (SearchQuery, ContentQueryMeta) {
    let is_symbol = query.query_type == SearchQueryType::Symbol;
    let sym_name = if is_symbol {
        js_trim(&query.pattern).to_string()
    } else {
        String::new()
    };
    let summary_mode = matches!(
        query.output_mode,
        OutputMode::Count | OutputMode::FilesWithMatches
    );
    let requested_max = clamp_usize_opt(query.max_results.as_ref(), 1, 200, 40);
    let exec_query = if is_symbol {
        SearchQuery {
            query_type: SearchQueryType::Regex,
            pattern: build_symbol_regex_pattern(&sym_name),
            multiline: Some(false),
            max_results: Some(Value::from(if summary_mode {
                requested_max
            } else {
                requested_max.max(200)
            })),
            context_lines: Some(Value::from(0)),
            ..query.clone()
        }
    } else if query.enclosing == Some(true) && !summary_mode {
        SearchQuery {
            context_lines: Some(Value::from(0)),
            ..query.clone()
        }
    } else {
        query.clone()
    };
    (
        exec_query,
        ContentQueryMeta {
            sym_name,
            requested_max,
            summary_mode,
        },
    )
}

async fn render_content_query_section(
    header: String,
    query: &SearchQuery,
    meta: &ContentQueryMeta,
    base_cwd: &Path,
    budget: &QueryBudgetContext,
    res: Result<ContentSearchResult, String>,
) -> ExecutedQuerySection {
    let sym_name = meta.sym_name.as_str();
    let requested_max = meta.requested_max;
    let summary_mode = meta.summary_mode;
    let is_symbol = query.query_type == SearchQueryType::Symbol;
    let res = match res {
        Ok(r) => r,
        Err(msg) => return runtime_err(header, &msg),
    };
    let budget_note = if res.budget_exceeded {
        "; scan budget reached — narrow 'path' or 'glob'"
    } else {
        ""
    };
    let perm_note = if res.permission_denied {
        PERMISSION_DENIED_WARNING
    } else {
        ""
    };

    if summary_mode {
        let body = if res.files.is_empty() {
            if res.budget_exceeded {
                "(no matches before scan budget reached — narrow 'path' or 'glob')".to_string()
            } else {
                "(no matches)".to_string()
            }
        } else {
            res.files
                .iter()
                .map(|fm| {
                    let display_file = format_matched_file_header(fm);
                    if query.output_mode == OutputMode::Count {
                        let unit = if !is_symbol && query.multiline == Some(true) {
                            "matches"
                        } else {
                            "matching lines"
                        };
                        format!("{display_file}: {} {unit}", fm.count.unwrap_or(0))
                    } else {
                        display_file
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let footer = if res.truncated && !res.files.is_empty() {
            format!(
                "\n... [truncated; showing {} files{budget_note}]",
                res.files.len()
            )
        } else {
            String::new()
        };
        return ExecutedQuerySection {
            text: format!("{header}\n{body}{footer}{perm_note}"),
            header,
            schema_error: false,
            custom_fit: None,
            content_result: None,
        };
    }

    if query.enclosing == Some(true) {
        let sm_opts = SymbolModeOpts {
            symbol: sym_name,
            case_sensitive: query.case_sensitive != Some(false),
            max_results: requested_max,
        };
        let sec = build_enclosing_section(
            header.clone(),
            base_cwd,
            &res.files,
            if is_symbol { Some(&sm_opts) } else { None },
            res.truncated,
            res.budget_exceeded,
            true,
            budget.remaining_ms(),
        )
        .await;
        return ExecutedQuerySection {
            text: format!("{}{perm_note}", sec.text),
            header,
            schema_error: false,
            custom_fit: wrap_custom_fit_with_perm_note(sec.custom_fit, perm_note),
            content_result: None,
        };
    }

    if is_symbol {
        let sec = build_symbol_section(
            header.clone(),
            &res.files,
            sym_name,
            query.case_sensitive != Some(false),
            requested_max,
            res.truncated,
            res.budget_exceeded,
        );
        return ExecutedQuerySection {
            text: format!("{}{perm_note}", sec.text),
            header,
            schema_error: false,
            custom_fit: wrap_custom_fit_with_perm_note(sec.custom_fit, perm_note),
            content_result: None,
        };
    }

    let formatted_body = if res.files.is_empty() && res.budget_exceeded {
        "(no matches before scan budget reached — narrow 'path' or 'glob')".to_string()
    } else {
        let base = format_file_matches(&res.files, res.total_matches, res.truncated);
        if res.budget_exceeded && !res.files.is_empty() {
            format!("{base}\n... [scan budget reached — narrow 'path' or 'glob']")
        } else {
            base
        }
    };
    let text = format!("{header}\n{formatted_body}{perm_note}");
    let content_result = (!res.files.is_empty()).then(|| ExecutedContentResult {
        files: res.files,
        total_matches: res.total_matches,
        truncated: res.truncated,
        context_lines: clamp_usize_opt(query.context_lines.as_ref(), 0, MAX_CONTEXT_LINES, 0),
        permission_denied: res.permission_denied,
    });
    ExecutedQuerySection {
        text,
        header,
        schema_error: false,
        custom_fit: None,
        content_result,
    }
}

async fn execute_parsed_query(
    pq: ParsedQuery,
    base_cwd: &Path,
    budget: &QueryBudgetContext,
) -> ExecutedQuerySection {
    let ParsedQuery {
        header,
        query,
        effective_path,
        search_root,
        ..
    } = pq;
    let target_stat = match tokio::fs::metadata(&search_root).await {
        Ok(st) => st,
        Err(err) => {
            let hint = if err.kind() == std::io::ErrorKind::NotFound {
                let sr = search_root.clone();
                let bc = base_cwd.to_path_buf();
                tokio::task::spawn_blocking(move || format_did_you_mean_suffix_sync(&sr, &bc, true))
                    .await
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let label = effective_path
                .as_deref()
                .map_or_else(|| base_cwd.display().to_string(), str::to_string);
            return runtime_err(header, &format!("Path does not exist: {label}{hint}"));
        }
    };

    match query.query_type {
        SearchQueryType::Git => {
            let git_cwd = if target_stat.is_file() {
                search_root.parent().unwrap_or(base_cwd)
            } else {
                &search_root
            };
            match run_git_query(&query.pattern, git_cwd, budget).await {
                Ok(out) => ExecutedQuerySection {
                    text: format!("{header}\n{out}"),
                    header,
                    schema_error: false,
                    custom_fit: None,
                    content_result: None,
                },
                Err(msg) => runtime_err(header, &msg),
            }
        }
        SearchQueryType::Glob => {
            match run_glob_query(
                &query,
                &search_root,
                base_cwd,
                target_stat.is_file(),
                budget,
            )
            .await
            {
                Ok(out) => ExecutedQuerySection {
                    text: format!("{header}\n{out}"),
                    header,
                    schema_error: false,
                    custom_fit: None,
                    content_result: None,
                },
                Err(msg) => runtime_err(header, &msg),
            }
        }
        SearchQueryType::Fuzzy => {
            match run_fuzzy_query(
                &query,
                &search_root,
                base_cwd,
                target_stat.is_file(),
                budget,
            )
            .await
            {
                Ok(out) => ExecutedQuerySection {
                    text: format!("{header}\n{out}"),
                    header,
                    schema_error: false,
                    custom_fit: None,
                    content_result: None,
                },
                Err(msg) => runtime_err(header, &msg),
            }
        }
        SearchQueryType::Related => {
            let rel_root = if target_stat.is_dir() {
                search_root.as_path()
            } else {
                base_cwd
            };
            match run_related_query(header.clone(), &query.pattern, base_cwd, rel_root, budget)
                .await
            {
                Ok(related) => ExecutedQuerySection {
                    text: related.text,
                    header,
                    schema_error: false,
                    custom_fit: related.custom_fit,
                    content_result: None,
                },
                Err(msg) => runtime_err(header, &msg),
            }
        }
        SearchQueryType::Symbol | SearchQueryType::Text | SearchQueryType::Regex => {
            let (exec_query, meta) = prepare_content_exec_query(&query);
            let res =
                run_content_search_in_process(&exec_query, &search_root, base_cwd, budget).await;
            render_content_query_section(header, &query, &meta, base_cwd, budget, res).await
        }
    }
}

/// Executes 1–20 search queries concurrently with dual UTF-16/UTF-8 budgeting and spill support.
pub async fn run_batch_search(args: &Map<String, Value>, default_cwd: &Path) -> McpToolResult {
    let raw_queries_val = args.get("queries");
    let raw_queries = match parse_maybe_json_array(raw_queries_val) {
        ParsedArrayResult::Ok(arr) => arr,
        ParsedArrayResult::CorruptedLiteral { value, .. } => {
            let synthetic = match value {
                None => Value::Null,
                Some(b) => Value::Bool(b),
            };
            return McpToolResult {
                text: format_corrupted_array_error(
                    "Validation failed",
                    "batch_search",
                    &[CorruptedItem {
                        label: "queries".to_string(),
                        value: Some(&synthetic),
                        expected: Some("an array of query objects"),
                    }],
                    "split into smaller queries or use a single compound read-only run_command.",
                ),
                is_error: true,
            };
        }
        ParsedArrayResult::WrongType { .. }
            if matches!(raw_queries_val, Some(Value::Bool(_) | Value::Null)) =>
        {
            return McpToolResult {
                text: format_corrupted_array_error(
                    "Validation failed",
                    "batch_search",
                    &[CorruptedItem {
                        label: "queries".to_string(),
                        value: raw_queries_val,
                        expected: Some("an array of query objects"),
                    }],
                    "split into smaller queries or use a single compound read-only run_command.",
                ),
                is_error: true,
            };
        }
        _ => {
            return McpToolResult {
                text: with_validation_example(
                    "Error: 'queries' must be a non-empty array of search queries.",
                    EXAMPLE_BATCH_SEARCH,
                ),
                is_error: true,
            };
        }
    };

    if raw_queries.is_empty() {
        return McpToolResult {
            text: with_validation_example(
                "Error: 'queries' must be a non-empty array of search queries.",
                EXAMPLE_BATCH_SEARCH,
            ),
            is_error: true,
        };
    }
    if raw_queries.len() > 20 {
        return McpToolResult {
            text: "Error: 'queries' supports at most 20 queries per call.".to_string(),
            is_error: true,
        };
    }

    let mut corrupted: Vec<CorruptedItem<'_>> = Vec::new();
    for (i, item) in raw_queries.iter().enumerate() {
        if !is_plain_object(item) {
            corrupted.push(CorruptedItem {
                label: format!("queries[{i}]"),
                value: Some(item),
                expected: Some("a query object ({ type, pattern, ... })"),
            });
        }
    }
    if !corrupted.is_empty() {
        return McpToolResult {
            text: format_corrupted_array_error(
                "Validation failed",
                "batch_search",
                &corrupted,
                "split into smaller queries or use a single compound read-only run_command.",
            ),
            is_error: true,
        };
    }

    let cwd_str = args
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let base_cwd = match cwd_str {
        Some(c) => resolve_path(c, Some(default_cwd)),
        None => resolve_path(&default_cwd.to_string_lossy(), None),
    };
    match tokio::fs::metadata(&base_cwd).await {
        Ok(st) if st.is_dir() => {}
        Ok(_) => {
            return McpToolResult {
                text: format!("Error: cwd is not a directory: {}", base_cwd.display()),
                is_error: true,
            };
        }
        Err(_) => {
            return McpToolResult {
                text: format!("Error: cwd does not exist: {}", base_cwd.display()),
                is_error: true,
            };
        }
    }

    let max_chars = clamp_usize_opt(args.get("maxChars"), 500, DEFAULT_INLINE_MAX_BYTES, 8_500);
    let max_bytes = DEFAULT_INLINE_MAX_BYTES;

    let query_maps: Vec<Map<String, Value>> = raw_queries
        .into_iter()
        .filter_map(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .collect();

    let walk_query_count = query_maps
        .iter()
        .filter(|q| {
            matches!(
                q.get("type").and_then(Value::as_str),
                Some("glob" | "fuzzy" | "text" | "regex" | "symbol" | "related")
            )
        })
        .count();
    let has_glob_fallback = walk_query_count == 1
        && query_maps.iter().any(|q| {
            q.get("type").and_then(Value::as_str) == Some("glob")
                && q.get("pattern").and_then(Value::as_str).is_some_and(|p| {
                    let t = js_trim(p);
                    has_glob_fallback_candidate(if t.is_empty() { "**/*" } else { t })
                })
        });

    let budget = QueryBudgetContext {
        call_deadline: Instant::now() + Duration::from_millis(DEFAULT_BATCH_SEARCH_CALL_TIMEOUT_MS),
        walk_timeout_ms: DEFAULT_WALK_TIMEOUT_MS,
        walk_max_dirs: DEFAULT_WALK_MAX_DIRS,
        dir_cache: (walk_query_count >= 2 || has_glob_fallback)
            .then(|| Arc::new(DirCache::new(DEFAULT_DIR_CACHE_MAX_ENTRIES))),
        ignore_cache: (walk_query_count >= 1)
            .then(|| Arc::new(IgnoreCache::new(DEFAULT_MAX_IGNORE_CACHE_ENTRIES))),
        walk_cache: (walk_query_count >= 2).then(|| Arc::new(BatchWalkCache::default())),
    };

    let q_len = query_maps.len();
    let mut ordered_opt: Vec<Option<ExecutedQuerySection>> = (0..q_len).map(|_| None).collect();

    let mut parsed_queries: Vec<ParsedQuery> = Vec::with_capacity(q_len);
    for (idx, q) in query_maps.into_iter().enumerate() {
        match parse_raw_query(&q, idx, &base_cwd) {
            Ok(pq) => parsed_queries.push(pq),
            Err(err_sec) => {
                if let Some(slot) = ordered_opt.get_mut(idx) {
                    *slot = Some(err_sec);
                }
            }
        }
    }

    // Stat unique candidate roots for fusable Text/Regex/Symbol queries so directory-targeted
    // queries sharing `(search_root, include_hidden)` fuse into ONE walk + ONE read per file.
    let mut dir_root_cache: HashMap<PathBuf, bool> = HashMap::new();
    for pq in &parsed_queries {
        if matches!(
            pq.query.query_type,
            SearchQueryType::Text | SearchQueryType::Regex | SearchQueryType::Symbol
        ) && is_fusable_directory_content_query(&pq.query)
            && !dir_root_cache.contains_key(&pq.search_root)
        {
            let is_dir = tokio::fs::metadata(&pq.search_root)
                .await
                .is_ok_and(|m| m.is_dir());
            dir_root_cache.insert(pq.search_root.clone(), is_dir);
        }
    }

    let mut fused_groups: IndexMap<(PathBuf, bool), Vec<ParsedQuery>> = IndexMap::new();
    let mut solo_queries: Vec<ParsedQuery> = Vec::new();
    for pq in parsed_queries {
        let can_fuse = matches!(
            pq.query.query_type,
            SearchQueryType::Text | SearchQueryType::Regex | SearchQueryType::Symbol
        ) && is_fusable_directory_content_query(&pq.query)
            && dir_root_cache
                .get(&pq.search_root)
                .copied()
                .unwrap_or(false);
        if can_fuse {
            let include_hidden =
                should_include_hidden(&pq.search_root, &base_cwd, &[pq.query.glob.as_deref()]);
            fused_groups
                .entry((pq.search_root.clone(), include_hidden))
                .or_default()
                .push(pq);
        } else {
            solo_queries.push(pq);
        }
    }

    let mut join_set: JoinSet<Vec<(usize, ExecutedQuerySection)>> = JoinSet::new();
    for ((search_root, include_hidden), mut group) in fused_groups {
        if group.len() < 2 {
            if let Some(pq) = group.pop() {
                solo_queries.push(pq);
            }
            continue;
        }
        let cwd_clone = base_cwd.clone();
        let budget_clone = budget.clone();
        join_set.spawn(async move {
            let mut exec_queries = Vec::with_capacity(group.len());
            let mut meta = Vec::with_capacity(group.len());
            for pq in group {
                let (exec_q, q_meta) = prepare_content_exec_query(&pq.query);
                exec_queries.push(exec_q);
                meta.push((pq, q_meta));
            }
            let raw_results = run_fused_content_searches_in_process(
                &exec_queries,
                &search_root,
                &cwd_clone,
                include_hidden,
                &budget_clone,
            )
            .await;
            let mut out = Vec::with_capacity(meta.len());
            for ((pq, q_meta), res) in meta.into_iter().zip(raw_results) {
                let idx = pq.index;
                let sec = render_content_query_section(
                    pq.header,
                    &pq.query,
                    &q_meta,
                    &cwd_clone,
                    &budget_clone,
                    res,
                )
                .await;
                out.push((idx, sec));
            }
            out
        });
    }

    for pq in solo_queries {
        let idx = pq.index;
        let cwd_clone = base_cwd.clone();
        let budget_clone = budget.clone();
        join_set.spawn(async move {
            let sec = execute_parsed_query(pq, &cwd_clone, &budget_clone).await;
            vec![(idx, sec)]
        });
    }

    let mut worker_errors: Vec<String> = Vec::new();
    while let Some(res) = join_set.join_next().await {
        match res {
            Ok(batch) => {
                for (idx, sec) in batch {
                    if let Some(slot) = ordered_opt.get_mut(idx) {
                        *slot = Some(sec);
                    }
                }
            }
            Err(join_err) => worker_errors.push(format!("query task failed: {join_err}")),
        }
    }
    let fallback_err = if worker_errors.is_empty() {
        "query task exited without producing a result".to_string()
    } else {
        worker_errors.join("; ")
    };
    let executed: Vec<ExecutedQuerySection> = ordered_opt
        .into_iter()
        .enumerate()
        .map(|(idx, slot)| {
            slot.unwrap_or_else(|| {
                let header = format!("## Query {}", idx + 1);
                ExecutedQuerySection {
                    text: format!("{header}\nError: {fallback_err}"),
                    header,
                    schema_error: false,
                    custom_fit: None,
                    content_result: None,
                }
            })
        })
        .collect();

    let separator = "\n\n";
    let raw_sections: Vec<String> = executed.iter().map(|e| e.text.clone()).collect();
    let joined = raw_sections.join(separator);
    let joined_chars = utf16_len(&joined);
    let joined_bytes = joined.len();
    let sep_count = raw_sections.len().saturating_sub(1);
    let sep_chars = separator.len() * sep_count;
    let sep_bytes = separator.len() * sep_count;
    let raw_char_lens: Vec<usize> = raw_sections.iter().map(|s| utf16_len(s)).collect();
    let raw_byte_lens: Vec<usize> = raw_sections.iter().map(String::len).collect();

    let broad_scan_tip =
        "\n... [tip: for broad scans, use outputMode: \"files_with_matches\" or \"count\"]";
    let broad_scan_tip_chars = utf16_len(broad_scan_tip);
    let broad_scan_tip_bytes = broad_scan_tip.len();
    let over_base_chars = joined_chars > max_chars;
    let over_base_bytes = joined_bytes > max_bytes;
    let has_broad_content_truncation = executed.iter().any(|ex| {
        ex.content_result.as_ref().is_some_and(|cr| {
            (cr.truncated && cr.total_matches >= 40)
                || ((over_base_chars || over_base_bytes)
                    && (cr.total_matches >= 10
                        || (cr.total_matches >= 4 && utf16_len(&ex.text) >= 1200)))
        })
    });

    let render_fitted_sections = |target_max_chars: usize, target_max_bytes: usize| -> String {
        let over_chars = joined_chars > target_max_chars;
        let over_bytes = joined_bytes > target_max_bytes;

        let final_sections: Vec<String> = if over_chars || over_bytes {
            let byte_budgets = if over_bytes {
                compute_water_fill_budgets(
                    &raw_byte_lens,
                    target_max_bytes.saturating_sub(sep_bytes),
                )
            } else {
                vec![target_max_bytes; raw_byte_lens.len()]
            };
            let char_budgets = if over_chars {
                compute_water_fill_budgets(
                    &raw_char_lens,
                    target_max_chars.saturating_sub(sep_chars),
                )
            } else {
                let adj: Vec<usize> = raw_char_lens
                    .iter()
                    .enumerate()
                    .map(|(idx, &len)| {
                        if raw_byte_lens.get(idx).copied().unwrap_or(0)
                            > byte_budgets.get(idx).copied().unwrap_or(0)
                        {
                            target_max_chars
                        } else {
                            len
                        }
                    })
                    .collect();
                compute_water_fill_budgets(&adj, target_max_chars.saturating_sub(sep_chars))
            };

            executed
                .iter()
                .enumerate()
                .map(|(idx, ex)| {
                    let char_budget = char_budgets.get(idx).copied().unwrap_or(0);
                    let byte_budget = byte_budgets.get(idx).copied().unwrap_or(0);
                    if raw_char_lens.get(idx).copied().unwrap_or(0) <= char_budget
                        && raw_byte_lens.get(idx).copied().unwrap_or(0) <= byte_budget
                    {
                        return ex.text.clone();
                    }
                    if let Some(ref fit) = ex.custom_fit {
                        return fit(char_budget, byte_budget).unwrap_or_else(|| ex.text.clone());
                    }
                    let Some(ref cr) = ex.content_result else {
                        return ex.text.clone();
                    };
                    let perm_note = if cr.permission_denied {
                        PERMISSION_DENIED_WARNING
                    } else {
                        ""
                    };
                    let perm_chars = utf16_len(perm_note);
                    let perm_bytes = perm_note.len();
                    let reserve_perm = !perm_note.is_empty()
                        && char_budget > perm_chars
                        && byte_budget > perm_bytes;
                    let budgeted = format_budgeted_content_section(&BudgetedContentParams {
                        header: &ex.header,
                        files: &cr.files,
                        total_matches: cr.total_matches,
                        max_results_truncated: cr.truncated,
                        context_lines: cr.context_lines,
                        char_budget: if reserve_perm {
                            char_budget - perm_chars
                        } else {
                            char_budget
                        },
                        byte_budget: if reserve_perm {
                            byte_budget - perm_bytes
                        } else {
                            byte_budget
                        },
                    });
                    if let Some(b) = budgeted {
                        return if reserve_perm {
                            format!("{b}{perm_note}")
                        } else {
                            b
                        };
                    }
                    if cr.context_lines > 0 {
                        let match_only: Vec<FileMatches> = cr
                            .files
                            .iter()
                            .map(|fm| FileMatches {
                                file: fm.file.clone(),
                                lines: fm.lines.iter().filter(|l| l.is_match).cloned().collect(),
                                count: fm.count,
                                encoding: fm.encoding,
                            })
                            .filter(|fm| !fm.lines.is_empty())
                            .collect();
                        if !match_only.is_empty() {
                            return format!(
                                "{}\n{}{perm_note}",
                                ex.header,
                                format_file_matches(&match_only, cr.total_matches, cr.truncated)
                            );
                        }
                    }
                    ex.text.clone()
                })
                .collect()
        } else {
            raw_sections.clone()
        };

        fit_sections_to_byte_budget(
            &final_sections,
            target_max_chars,
            Some(target_max_bytes),
            separator,
            TruncateMode::Head,
        )
    };

    let has_inline_hint = |text: &str| text.contains("use outputMode: \"files_with_matches\"]");
    let all_schema_errors = !executed.is_empty() && executed.iter().all(|ex| ex.schema_error);

    let initial_fitted = render_fitted_sections(max_chars, max_bytes);
    let was_truncated = over_base_chars || over_base_bytes || initial_fitted != joined;

    let render_with_optional_tip =
        |target_max_chars: usize, target_max_bytes: usize, allow_shrink: bool| -> String {
            if !allow_shrink {
                if has_broad_content_truncation
                    && !has_inline_hint(&initial_fitted)
                    && utf16_len(&initial_fitted) + broad_scan_tip_chars <= target_max_chars
                    && initial_fitted.len() + broad_scan_tip_bytes <= target_max_bytes
                {
                    return format!("{initial_fitted}{broad_scan_tip}");
                }
                return initial_fitted.clone();
            }
            if has_broad_content_truncation
                && target_max_chars >= 400 + broad_scan_tip_chars
                && target_max_bytes >= 400 + broad_scan_tip_bytes
            {
                let fitted = render_fitted_sections(
                    target_max_chars - broad_scan_tip_chars,
                    target_max_bytes - broad_scan_tip_bytes,
                );
                if !has_inline_hint(&fitted)
                    && utf16_len(&fitted) + broad_scan_tip_chars <= target_max_chars
                    && fitted.len() + broad_scan_tip_bytes <= target_max_bytes
                {
                    return format!("{fitted}{broad_scan_tip}");
                }
            }
            render_fitted_sections(target_max_chars, target_max_bytes)
        };

    if was_truncated {
        let spill_content = if joined.ends_with('\n') {
            joined.clone()
        } else {
            format!("{joined}\n")
        };
        let available_body_chars = max_chars.saturating_sub(sep_chars);
        let available_body_bytes = max_bytes.saturating_sub(sep_bytes);
        let spill_result = tokio::task::spawn_blocking(move || {
            let mut reservation = reserve_spill(&ReserveSpillOptions {
                tool: SpillToolName::BatchSearch,
                raw_content: &spill_content,
                total_max_chars: max_chars,
                total_max_bytes: max_bytes,
                available_body_chars,
                available_body_bytes,
                min_body_chars: None,
                min_body_bytes: None,
                max_footer_share: None,
                env: None,
                now_ms: None,
            })?;
            let footer = reservation.commit()?;
            Some((reservation.footer_chars, reservation.footer_bytes, footer))
        })
        .await
        .ok()
        .flatten();
        if let Some((footer_chars, footer_bytes, footer)) = spill_result {
            let reduced_text = render_with_optional_tip(
                max_chars.saturating_sub(footer_chars),
                max_bytes.saturating_sub(footer_bytes),
                true,
            );
            let with_footer = format!("{reduced_text}{footer}");
            if utf16_len(&with_footer) <= max_chars && with_footer.len() <= max_bytes {
                return McpToolResult {
                    text: with_footer,
                    is_error: all_schema_errors,
                };
            }
        }
    }

    McpToolResult {
        text: render_with_optional_tip(max_chars, max_bytes, was_truncated),
        is_error: all_schema_errors,
    }
}

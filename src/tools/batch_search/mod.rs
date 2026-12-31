//! Port of `src/tools/batch-search.ts`.

pub mod content;
pub(crate) mod dedup;
mod fit;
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
use crate::utils::fs_utils::{DirCache, resolve_path};
use crate::utils::gitignore::{DEFAULT_MAX_IGNORE_CACHE_ENTRIES, IgnoreCache};
use crate::utils::output_filter::DEFAULT_INLINE_MAX_BYTES;
use crate::utils::utf16::{js_trim, utf16_len};
use crate::utils::workspace_cache::{SharedWalkResult, format_did_you_mean_suffix_sync};

use self::content::{
    ContentSearchResult, MAX_CONTEXT_LINES, format_matched_file_header,
    is_fusable_directory_content_query, run_content_search_in_process,
    run_fused_content_searches_in_process, should_include_hidden,
};
use self::fit::{
    BlockSection, DEFAULT_TEXT_MATCHES, FileLines, ListedPath, MatchSection, PathListing,
    SectionBody, Size, render_reply,
};
use self::git::run_git_query;
use self::glob_fuzzy::{has_glob_fallback_candidate, run_fuzzy_query, run_glob_query};
use self::smart::{
    CustomFitFn, SymbolModeOpts, build_enclosing_section, build_symbol_regex_pattern,
    build_symbol_section, run_bm25_query, run_impact_query, run_related_queries_fused,
    run_related_query,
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
    Bm25,
    Impact,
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
            "bm25" => Some(Self::Bm25),
            "impact" => Some(Self::Impact),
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
    pub dedup: Option<bool>,
    pub group_noisy: Option<bool>,
    pub output_mode: OutputMode,
    pub sort_by: Option<String>,
    pub case_sensitive: Option<bool>,
    pub context_lines: Option<Value>,
    pub max_results: Option<Value>,
}

type BatchWalkKey = (PathBuf, bool);
type BatchWalkCell = Arc<OnceLock<SharedWalkResult>>;

#[test]
fn concurrent_walks_are_shared_only_for_matching_keys() {
    let cache = BatchWalkCache::default();
    let calls = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for hidden in [true, false, true, false] {
            let (cache, calls) = (&cache, &calls);
            scope.spawn(move || {
                cache.get_or_walk(Path::new("."), hidden, || {
                    calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    crate::utils::fs_utils::WalkResult::default().into()
                });
            });
        }
    });
    assert_eq!(calls.into_inner(), 2);
}

/// Single-flight per-call directory walk cache coalescing concurrent walks targeting the same
/// `(root, include_hidden)` across parallel queries within one `batch_search` invocation.
#[derive(Default)]
pub(crate) struct BatchWalkCache {
    entries: Mutex<HashMap<BatchWalkKey, BatchWalkCell>>,
}

impl BatchWalkCache {
    pub(crate) fn get_or_walk<F>(
        &self,
        root: &Path,
        include_hidden: bool,
        walk_fn: F,
    ) -> SharedWalkResult
    where
        F: FnOnce() -> SharedWalkResult,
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

/// Runs one task of a batch and returns how long it took along with its output.
async fn timed<T>(task: impl Future<Output = T>) -> (Duration, T) {
    let started = Instant::now();
    let output = task.await;
    (started.elapsed(), output)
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueryOutcome {
    Answered,
    Rejected(&'static str),
    Failed(&'static str),
}

struct ExecutedQuerySection {
    text: String,
    body: SectionBody,
    outcome: QueryOutcome,
}

impl ExecutedQuerySection {
    const fn fixed(text: String) -> Self {
        Self {
            text,
            body: SectionBody::Fixed,
            outcome: QueryOutcome::Answered,
        }
    }

    /// An empty result answers the query only when the scan covered its scope.
    fn empty_scan(mut self, incomplete: bool) -> Self {
        if incomplete {
            self.outcome = QueryOutcome::Failed("Search incomplete");
        }
        self
    }

    fn with_custom_fit(text: String, custom_fit: Option<CustomFitFn>) -> Self {
        Self {
            text,
            body: custom_fit.map_or(SectionBody::Fixed, SectionBody::Custom),
            outcome: QueryOutcome::Answered,
        }
    }

    /// Adds a warning that follows the answer, also when the answer has to shrink.
    fn with_warning(mut self, warning: String) -> Self {
        /// Stands in for a warning that does not fit.
        const SHORT_WARNING: &str = "\n[warning: some files were not searched]";
        if warning.is_empty() {
            return self;
        }
        self.text.push_str(&warning);
        self.body = match self.body {
            SectionBody::Custom(fit) => SectionBody::Custom(Box::new(move |chars, bytes| {
                for warning in [warning.as_str(), SHORT_WARNING] {
                    let room = (
                        chars.saturating_sub(utf16_len(warning)),
                        bytes.saturating_sub(warning.len()),
                    );
                    if room.0 > 0
                        && room.1 > 0
                        && let Some(fitted) = fit(room.0, room.1)
                    {
                        return Some(format!("{fitted}{warning}"));
                    }
                }
                fit(chars, bytes)
            })),
            SectionBody::Blocks(mut section) => {
                section.footer.push_str(&warning);
                SectionBody::Blocks(section)
            }
            body => body,
        };
        self
    }
}

impl From<BlockSection> for ExecutedQuerySection {
    fn from(section: BlockSection) -> Self {
        Self {
            text: section.wanted_text(),
            body: SectionBody::Blocks(section),
            outcome: QueryOutcome::Answered,
        }
    }
}

impl From<MatchSection> for ExecutedQuerySection {
    fn from(section: MatchSection) -> Self {
        Self {
            text: section.wanted_text(),
            body: SectionBody::Matches(section),
            outcome: QueryOutcome::Answered,
        }
    }
}

impl From<PathListing> for ExecutedQuerySection {
    fn from(listing: PathListing) -> Self {
        let (text, section) = listing.prepare();
        Self {
            text,
            body: SectionBody::Paths(section),
            outcome: QueryOutcome::Answered,
        }
    }
}

struct RejectedQuery {
    text: String,
    reason: &'static str,
}

fn schema_err(header: &str, reason: &'static str) -> RejectedQuery {
    RejectedQuery {
        text: validation_text(header, reason),
        reason,
    }
}

fn validation_text(header: &str, msg: &str) -> String {
    let msg = with_validation_example(msg, EXAMPLE_BATCH_SEARCH);
    format!("{header}\nERROR: {msg}")
}

fn runtime_err(header: &str, msg: &str) -> ExecutedQuerySection {
    // Runtime details can quote the pattern or command. Only a fixed label goes to telemetry.
    let reason = [
        "Invalid regex",
        "Unsupported fileType",
        "Path does not exist",
        "Target file does not exist",
        "Cannot access target file",
        "git query timed out",
        "git execution error",
        "git exited",
        "impact analysis exceeded the call deadline",
        "Negated glob pattern must not be empty",
        "Fuzzy pattern must not be blank",
    ]
    .into_iter()
    .find(|label| msg.starts_with(label))
    .unwrap_or("Search query failed");
    ExecutedQuerySection {
        outcome: QueryOutcome::Failed(reason),
        ..ExecutedQuerySection::fixed(format!("{header}\nERROR: {msg}"))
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

    // Lazy `call_mcp_tool` hosts collapse nested objects to `[]`, so an empty array is host
    // corruption, as it already is for `apply_edits`.
    crate::utils::telemetry::record_batch_size(raw_queries.len());
    if raw_queries.is_empty() {
        return McpToolResult {
            text: with_validation_example(
                &format_corrupted_array_error(
                    "Error: 'queries' must be a non-empty array of search queries",
                    "batch_search",
                    &[CorruptedItem {
                        label: "queries".to_string(),
                        value: raw_queries_val,
                        expected: Some("1-20 query objects"),
                    }],
                    "split into smaller queries or use a single compound read-only run_command.",
                ),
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
    if let Err(message) = super::check_cwd(&base_cwd, "cwd").await {
        return McpToolResult {
            text: format!(
                "Error: {message}. Pass an existing absolute workspace directory as 'cwd'. Use 'path' for files and subdirectories."
            ),
            is_error: true,
        };
    }

    let max_chars = clamp_usize_opt(
        args.get("maxChars"),
        500,
        DEFAULT_INLINE_MAX_BYTES,
        DEFAULT_INLINE_MAX_BYTES,
    );

    let query_maps: Vec<Map<String, Value>> = raw_queries
        .into_iter()
        .filter_map(|v| match v {
            Value::Object(m) => Some(with_glob_as_pattern(m)),
            _ => None,
        })
        .collect();

    let walk_query_count = query_maps
        .iter()
        .filter(|q| {
            matches!(
                q.get("type").and_then(Value::as_str),
                Some("glob" | "fuzzy" | "text" | "regex" | "symbol" | "related" | "bm25")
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
            Err(RejectedQuery { text, reason }) => {
                if let Some(slot) = ordered_opt.get_mut(idx) {
                    *slot = Some(ExecutedQuerySection {
                        outcome: QueryOutcome::Rejected(reason),
                        ..ExecutedQuerySection::fixed(text)
                    });
                }
            }
        }
    }

    // Stat unique candidate roots for fusable Text/Regex/Symbol and Related queries so
    // directory-targeted queries sharing `(search_root, include_hidden)` fuse into ONE walk + read.
    let mut dir_root_cache: HashMap<PathBuf, bool> = HashMap::new();
    for pq in &parsed_queries {
        let wants_dir_check = (matches!(
            pq.query.query_type,
            SearchQueryType::Text | SearchQueryType::Regex | SearchQueryType::Symbol
        ) && is_fusable_directory_content_query(&pq.query))
            || pq.query.query_type == SearchQueryType::Related;
        if wants_dir_check && !dir_root_cache.contains_key(&pq.search_root) {
            let is_dir = tokio::fs::metadata(&pq.search_root)
                .await
                .is_ok_and(|m| m.is_dir());
            dir_root_cache.insert(pq.search_root.clone(), is_dir);
        }
    }

    let mut fused_groups: IndexMap<(PathBuf, bool), Vec<ParsedQuery>> = IndexMap::new();
    let mut fused_related_groups: IndexMap<PathBuf, Vec<ParsedQuery>> = IndexMap::new();
    let mut solo_queries: Vec<ParsedQuery> = Vec::new();
    for pq in parsed_queries {
        let is_dir = dir_root_cache
            .get(&pq.search_root)
            .copied()
            .unwrap_or(false);
        let can_fuse_content = matches!(
            pq.query.query_type,
            SearchQueryType::Text | SearchQueryType::Regex | SearchQueryType::Symbol
        ) && is_fusable_directory_content_query(&pq.query)
            && is_dir;
        if can_fuse_content {
            let include_hidden =
                should_include_hidden(&pq.search_root, &base_cwd, &[pq.query.glob.as_deref()]);
            fused_groups
                .entry((pq.search_root.clone(), include_hidden))
                .or_default()
                .push(pq);
        } else if pq.query.query_type == SearchQueryType::Related && is_dir {
            fused_related_groups
                .entry(pq.search_root.clone())
                .or_default()
                .push(pq);
        } else {
            solo_queries.push(pq);
        }
    }

    let started = Instant::now();
    let mut join_set: JoinSet<(Duration, Vec<(usize, ExecutedQuerySection)>)> = JoinSet::new();
    let call_stats = crate::utils::telemetry::current_call_stats();
    for (search_root, mut group) in fused_related_groups {
        if group.len() < 2 {
            if let Some(pq) = group.pop() {
                solo_queries.push(pq);
            }
            continue;
        }
        let cwd_clone = base_cwd.clone();
        let budget_clone = budget.clone();
        let stats_clone = call_stats.clone();
        join_set.spawn(crate::utils::telemetry::scope_optional_call_stats(
            stats_clone,
            timed(async move {
                let headers: HashMap<usize, String> = group
                    .iter()
                    .map(|pq| (pq.index, pq.header.clone()))
                    .collect();
                let entries: Vec<(usize, String, String)> = group
                    .into_iter()
                    .map(|pq| (pq.index, pq.header, pq.query.pattern))
                    .collect();
                run_related_queries_fused(entries, &cwd_clone, &search_root, &budget_clone)
                    .await
                    .into_iter()
                    .map(|(idx, res)| {
                        let header = headers
                            .get(&idx)
                            .cloned()
                            .unwrap_or_else(|| format!("## Query {}", idx + 1));
                        let sec = match res {
                            Ok(section) => section,
                            Err(msg) => runtime_err(&header, &msg),
                        };
                        (idx, sec)
                    })
                    .collect()
            }),
        ));
    }
    for ((search_root, include_hidden), mut group) in fused_groups {
        if group.len() < 2 {
            if let Some(pq) = group.pop() {
                solo_queries.push(pq);
            }
            continue;
        }
        let cwd_clone = base_cwd.clone();
        let budget_clone = budget.clone();
        let stats_clone = call_stats.clone();
        join_set.spawn(crate::utils::telemetry::scope_optional_call_stats(
            stats_clone,
            timed(async move {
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
            }),
        ));
    }

    for pq in solo_queries {
        let idx = pq.index;
        let cwd_clone = base_cwd.clone();
        let budget_clone = budget.clone();
        let stats_clone = call_stats.clone();
        join_set.spawn(crate::utils::telemetry::scope_optional_call_stats(
            stats_clone,
            timed(async move {
                let sec = execute_parsed_query(pq, &cwd_clone, &budget_clone).await;
                vec![(idx, sec)]
            }),
        ));
    }

    let mut worker_errors: Vec<String> = Vec::new();
    let mut task_time = Duration::ZERO;
    while let Some(res) = join_set.join_next().await {
        match res {
            Ok((elapsed, batch)) => {
                task_time += elapsed;
                for (idx, sec) in batch {
                    if let Some(slot) = ordered_opt.get_mut(idx) {
                        *slot = Some(sec);
                    }
                }
            }
            Err(join_err) => worker_errors.push(format!("query task failed: {join_err}")),
        }
    }
    let saved = task_time.saturating_sub(started.elapsed());
    crate::utils::telemetry::record_concurrency_saved_us(
        u64::try_from(saved.as_micros()).unwrap_or(u64::MAX),
    );
    let fallback_err = if worker_errors.is_empty() {
        "query task exited without producing a result".to_string()
    } else {
        worker_errors.join("; ")
    };
    let executed: Vec<ExecutedQuerySection> = ordered_opt
        .into_iter()
        .enumerate()
        .map(|(idx, slot)| {
            slot.unwrap_or_else(|| ExecutedQuerySection {
                outcome: QueryOutcome::Failed("Search worker failed"),
                ..ExecutedQuerySection::fixed(format!(
                    "## Query {}\nError: {fallback_err}",
                    idx + 1
                ))
            })
        })
        .collect();

    let limit = Size {
        chars: max_chars,
        bytes: DEFAULT_INLINE_MAX_BYTES,
    };
    // Runtime failures remain per-query diagnostics on the wire. Only answers
    // (including valid empty searches) contribute to batching savings.
    let mut unanswered = 0;
    let mut rejection = None;
    let mut failure = None;
    for section in &executed {
        match section.outcome {
            QueryOutcome::Answered => continue,
            QueryOutcome::Rejected(reason) => rejection.get_or_insert(reason),
            QueryOutcome::Failed(reason) => failure.get_or_insert(reason),
        };
        unanswered += 1;
    }
    let all_rejected = rejection.is_some() && failure.is_none() && unanswered == executed.len();
    crate::utils::telemetry::record_unanswered(unanswered);
    if let Some(reason) = failure.or(rejection) {
        crate::utils::telemetry::record_search_failure(all_rejected, reason);
    }
    McpToolResult {
        text: render_reply(&executed, limit).await,
        is_error: all_rejected,
    }
}

mod execution;
use execution::{
    ParsedQuery, execute_parsed_query, parse_raw_query, prepare_content_exec_query,
    render_content_query_section,
};

/// Models often send `{"type":"glob","glob":"*.rs"}`. The only possible meaning is the pattern.
fn with_glob_as_pattern(mut query: Map<String, Value>) -> Map<String, Value> {
    let is_glob_query = query.get("type").and_then(Value::as_str) == Some("glob");
    let has_no_pattern = match query.get("pattern") {
        None | Some(Value::Null) => true,
        Some(pattern) => pattern.as_str() == Some(""),
    };
    let has_glob = query
        .get("glob")
        .and_then(Value::as_str)
        .is_some_and(|glob| !js_trim(glob).is_empty());
    if is_glob_query
        && has_no_pattern
        && has_glob
        && let Some(glob) = query.remove("glob")
    {
        query.insert("pattern".to_owned(), glob);
    }
    query
}

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use crate::utils::utf16::js_trim;

use super::CliCanonicalTool;

pub(super) const MAX_BATCH_SEARCH_QUERIES: usize = 20;

#[derive(Debug, Clone, Default)]
pub(super) struct SearchQueryModifiers {
    pub(super) path: Option<String>,
    pub(super) file_type: Option<String>,
    pub(super) glob: Option<String>,
    pub(super) output_mode: Option<&'static str>,
    pub(super) sort_by: Option<&'static str>,
    pub(super) context_lines: Option<i64>,
    pub(super) max_results: Option<i64>,
    pub(super) case_sensitive: Option<bool>,
    pub(super) multiline: Option<bool>,
    pub(super) enclosing: Option<bool>,
    pub(super) dedup: Option<bool>,
    pub(super) group_noisy: Option<bool>,
}

impl SearchQueryModifiers {
    pub(super) const fn is_empty(&self) -> bool {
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
            && self.dedup.is_none()
            && self.group_noisy.is_none()
    }
}

#[derive(Debug, Clone)]
pub(super) struct CliSearchQuery {
    pub(super) query_type: &'static str,
    pub(super) pattern: String,
    pub(super) mods: SearchQueryModifiers,
}

impl CliSearchQuery {
    pub(super) fn new(query_type: &'static str, pattern: String) -> Self {
        Self {
            query_type,
            pattern,
            mods: SearchQueryModifiers::default(),
        }
    }

    pub(super) fn apply_modifiers(&mut self, mods: &SearchQueryModifiers) {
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
        if self.mods.dedup.is_none() {
            self.mods.dedup = mods.dedup;
        }
        if self.mods.group_noisy.is_none() {
            self.mods.group_noisy = mods.group_noisy;
        }
    }

    pub(super) fn to_json(&self) -> Value {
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
        if let Some(dedup) = self.mods.dedup {
            map.insert("dedup".to_owned(), Value::Bool(dedup));
        }
        if let Some(group_noisy) = self.mods.group_noisy {
            map.insert("groupNoisy".to_owned(), Value::Bool(group_noisy));
        }
        Value::Object(map)
    }
}

pub(super) fn parse_search_query_type(raw: &str) -> Option<&'static str> {
    match js_trim(raw).to_ascii_lowercase().as_str() {
        "text" => Some("text"),
        "regex" => Some("regex"),
        "glob" => Some("glob"),
        "fuzzy" => Some("fuzzy"),
        "git" => Some("git"),
        "symbol" => Some("symbol"),
        "related" => Some("related"),
        "bm25" => Some("bm25"),
        "impact" => Some("impact"),
        _ => None,
    }
}

pub(super) fn is_batch_search_value_long_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--cwd"
            | "--max-chars"
            | "--maxChars"
            | "--json"
            | "--json-b64"
            | "--file"
            | "--from-file"
            | "--text"
            | "--regex"
            | "--symbol"
            | "--related"
            | "--bm25"
            | "--impact"
            | "--glob"
            | "--fuzzy"
            | "--git"
            | "--pattern"
            | "--query"
            | "--type"
            | "--path"
            | "--paths"
            | "--file-type"
            | "--fileType"
            | "--glob-filter"
            | "--globFilter"
            | "--output-mode"
            | "--outputMode"
            | "--sort-by"
            | "--sortBy"
            | "--context"
            | "--context-lines"
            | "--contextLines"
            | "--max-results"
            | "--maxResults"
    )
}

pub(super) fn is_value_long_flag(flag: &str) -> bool {
    is_batch_search_value_long_flag(flag)
        || matches!(
            flag,
            "--outline"
                | "--pack"
                | "--session"
                | "--mode"
                | "--concurrency"
                | "--timeout"
                | "--timeout-sec"
                | "--timeoutSec"
                | "--verify"
                | "--verify-timeout"
                | "--verify-timeout-sec"
                | "--verifyTimeout"
                | "--verifyTimeoutSec"
                | "--max-verify-chars"
                | "--maxVerifyChars"
                | "--old"
                | "--new"
                | "--start-line"
                | "--startLine"
                | "--end-line"
                | "--endLine"
        )
}

pub(super) fn is_bool_long_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--ignore-case"
            | "--ignoreCase"
            | "--multiline"
            | "--enclosing"
            | "--dedup"
            | "--group-noisy"
            | "--groupNoisy"
            | "--delta"
            | "--fail-fast"
            | "--failFast"
            | "--replace-all"
            | "--replaceAll"
            | "--best-effort"
            | "--bestEffort"
            | "--dry-run"
            | "--dryRun"
            | "--diff"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolFlagArity {
    Value,
    Bool,
}

/// Exact flag arity for `tool`, matching `parse::parse_tool_flags` (excluding `-h`/`--help`).
pub(super) fn tool_flag_arity(tool: CliCanonicalTool, flag: &str) -> Option<ToolFlagArity> {
    match flag {
        "--cwd" | "--max-chars" | "--maxChars" | "--json" | "--json-b64" | "--file"
        | "--from-file" => return Some(ToolFlagArity::Value),
        "--stdin" => return Some(ToolFlagArity::Bool),
        _ => {}
    }
    match tool {
        CliCanonicalTool::BatchSearch => {
            if is_batch_search_value_long_flag(flag)
                || matches!(flag, "-t" | "-r" | "-s" | "-g" | "-f" | "-q" | "-p" | "-C")
            {
                Some(ToolFlagArity::Value)
            } else if matches!(
                flag,
                "-i" | "--ignore-case"
                    | "--ignoreCase"
                    | "--multiline"
                    | "--enclosing"
                    | "--dedup"
                    | "--group-noisy"
                    | "--groupNoisy"
            ) {
                Some(ToolFlagArity::Bool)
            } else {
                None
            }
        }
        CliCanonicalTool::QuickOutline => match flag {
            "--mode" => Some(ToolFlagArity::Value),
            "--skeleton" => Some(ToolFlagArity::Bool),
            _ => None,
        },
        CliCanonicalTool::ReadSlices => match flag {
            "--outline" | "-o" | "--symbol" | "-s" | "--pack" | "--path" | "-p" | "--session" => {
                Some(ToolFlagArity::Value)
            }
            "--delta" => Some(ToolFlagArity::Bool),
            _ => None,
        },
        CliCanonicalTool::RunChecks => match flag {
            "--output-mode" | "--outputMode" | "--concurrency" | "--timeout" | "--timeout-sec"
            | "--timeoutSec" => Some(ToolFlagArity::Value),
            "--compact" | "--full" | "--fail-fast" | "--failFast" => Some(ToolFlagArity::Bool),
            _ => None,
        },
        CliCanonicalTool::ApplyEdits => match flag {
            "--path"
            | "--old"
            | "--new"
            | "--start-line"
            | "--startLine"
            | "--end-line"
            | "--endLine"
            | "--verify"
            | "--verify-timeout"
            | "--verify-timeout-sec"
            | "--verifyTimeout"
            | "--verifyTimeoutSec"
            | "--max-verify-chars"
            | "--maxVerifyChars" => Some(ToolFlagArity::Value),
            "--replace-all" | "--replaceAll" | "--best-effort" | "--bestEffort" | "--dry-run"
            | "--dryRun" | "--diff" => Some(ToolFlagArity::Bool),
            _ => None,
        },
    }
}

/// Whether `parse::parse_tool_flags` splits `--<flag>=<val>` inline for `tool`.
pub(super) fn is_tool_inline_long_flag(tool: CliCanonicalTool, flag: &str) -> bool {
    flag.starts_with("--")
        && flag.len() > 2
        && (is_value_long_flag(flag) || is_bool_long_flag(flag))
        && tool_flag_arity(tool, flag).is_some()
}

pub(super) fn is_known_batch_search_flag_token(token: &str) -> bool {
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
            | "--ignoreCase"
            | "--multiline"
            | "--enclosing"
            | "--dedup"
            | "--group-noisy"
            | "--groupNoisy"
            | "--stdin"
    ) || is_batch_search_value_long_flag(token)
    {
        return true;
    }
    if token.starts_with("--")
        && let Some((candidate, _)) = token.split_once('=')
        && candidate.len() > 2
        && (is_batch_search_value_long_flag(candidate)
            || matches!(
                candidate,
                "--ignore-case"
                    | "--ignoreCase"
                    | "--multiline"
                    | "--enclosing"
                    | "--dedup"
                    | "--group-noisy"
                    | "--groupNoisy"
            ))
    {
        return true;
    }
    false
}

pub(super) fn get_misused_flag_hint(tool: CliCanonicalTool, flag: &str) -> &'static str {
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
            " Pass queries via --text/--regex/--bm25/--impact/--glob/--fuzzy/--git flags (or --symbol/--related) or UTF-8 JSON (--from-file / --json / --stdin)."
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

pub(super) const fn valid_flags_hint(tool: CliCanonicalTool) -> &'static str {
    match tool {
        CliCanonicalTool::BatchSearch => {
            "--cwd --text -t --regex -r --symbol -s --related --bm25 --impact --glob -g --fuzzy -f --git --pattern --query -q --type --path --paths -p --file-type --glob-filter --output-mode --sort-by --context -C --max-results -i --ignore-case --multiline --enclosing --dedup --group-noisy --max-chars --json --json-b64 --file --from-file --stdin"
        }
        CliCanonicalTool::QuickOutline => {
            "--cwd --skeleton --mode --max-chars --json --json-b64 --file --from-file --stdin"
        }
        CliCanonicalTool::ReadSlices => {
            "--cwd --outline -o --symbol -s --pack --path -p --delta --session --max-chars --json --json-b64 --file --from-file --stdin"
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
pub(super) struct InlineEditHunkSpec {
    pub(super) target: String,
    pub(super) replacement: String,
    pub(super) replace_all: bool,
    pub(super) start_line: Option<i64>,
    pub(super) end_line: Option<i64>,
}

impl InlineEditHunkSpec {
    pub(super) fn to_json(&self) -> Value {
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
pub(super) struct InlineEditFileSpec {
    pub(super) path: String,
    pub(super) hunks: Vec<InlineEditHunkSpec>,
}

impl InlineEditFileSpec {
    pub(super) fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "hunks": self.hunks.iter().map(InlineEditHunkSpec::to_json).collect::<Vec<_>>(),
        })
    }
}

pub(super) struct PendingHunk {
    pub(super) target: String,
    pub(super) replacement: Option<String>,
    pub(super) replace_all: bool,
    pub(super) start_line: Option<i64>,
    pub(super) end_line: Option<i64>,
}

#[derive(Default)]
pub(super) struct ParsedCliOptions {
    pub(super) show_help: bool,
    pub(super) cwd: Option<String>,
    pub(super) cwd_arg_index: Option<usize>,
    pub(super) max_chars: Option<i64>,
    pub(super) json_raw: Option<String>,
    pub(super) json_arg_index: Option<usize>,
    pub(super) json_b64_raw: Option<String>,
    pub(super) json_b64_arg_index: Option<usize>,
    pub(super) input_file: Option<String>,
    pub(super) explicit_stdin: bool,
    pub(super) positionals: Vec<String>,
    // search flags
    pub(super) search_queries: Vec<CliSearchQuery>,
    pub(super) implicit_type_query_indices: HashSet<usize>,
    pub(super) trailing_search_type: Option<&'static str>,
    pub(super) trailing_search_mods: SearchQueryModifiers,
    // outline flags
    pub(super) outline_mode: Option<&'static str>,
    // slice flags
    pub(super) outline_files: Vec<String>,
    pub(super) symbol_specs: Vec<String>,
    pub(super) pack_query: Option<String>,
    pub(super) pack_path: Option<String>,
    pub(super) delta: Option<bool>,
    pub(super) session: Option<String>,
    // check flags
    pub(super) output_mode: Option<&'static str>,
    pub(super) concurrency: Option<i64>,
    pub(super) timeout_sec: Option<i64>,
    pub(super) fail_fast: Option<bool>,
    // edit flags
    pub(super) inline_edits: Vec<InlineEditFileSpec>,
    pub(super) best_effort: Option<bool>,
    pub(super) dry_run: Option<bool>,
    pub(super) diff: Option<bool>,
    pub(super) verify: Option<String>,
    pub(super) verify_timeout_sec: Option<i64>,
    pub(super) max_verify_chars: Option<i64>,
}

impl ParsedCliOptions {
    pub(super) fn has_shorthand_args(&self) -> bool {
        !self.positionals.is_empty()
            || !self.search_queries.is_empty()
            || !self.outline_files.is_empty()
            || self.trailing_search_type.is_some()
            || !self.trailing_search_mods.is_empty()
            || !self.symbol_specs.is_empty()
            || self.pack_query.is_some()
            || self.pack_path.is_some()
            || !self.inline_edits.is_empty()
    }

    pub(super) fn explicit_json_sources(&self) -> usize {
        usize::from(self.json_raw.is_some())
            + usize::from(self.json_b64_raw.is_some())
            + usize::from(self.input_file.is_some())
            + usize::from(self.explicit_stdin)
    }
}

pub(super) fn flush_pending_hunk(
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

pub(super) fn flush_active_edit_file(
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

pub(super) fn consume_value(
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

pub(super) fn consume_search_pattern(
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

pub(super) struct PendingSearchQuery {
    pub(super) query_type: &'static str,
    pub(super) pattern: String,
    pub(super) explicit_type: bool,
    pub(super) mods: SearchQueryModifiers,
    pub(super) paths: Vec<String>,
}

pub(super) fn push_distinct_path(paths: &mut Vec<String>, val: String) {
    let trimmed = js_trim(&val);
    if !paths.iter().any(|existing| js_trim(existing) == trimmed) {
        paths.push(val);
    }
}

pub(super) fn push_pending_search_query(
    pending_queries: &mut Vec<PendingSearchQuery>,
    base_type: &'static str,
    pattern: String,
    explicit_type: bool,
    pending_mods: &mut SearchQueryModifiers,
    pending_type: &mut Option<&'static str>,
    pending_paths: &mut Vec<String>,
) {
    pending_queries.push(PendingSearchQuery {
        query_type: base_type,
        pattern,
        explicit_type,
        mods: std::mem::take(pending_mods),
        paths: std::mem::take(pending_paths),
    });
    *pending_type = None;
}

pub(super) fn finalize_search_queries(
    opts: &mut ParsedCliOptions,
    mut pending_queries: Vec<PendingSearchQuery>,
    trailing_paths: Vec<String>,
) -> Result<(), String> {
    if pending_queries.is_empty() {
        if let Some(first) = trailing_paths.into_iter().next() {
            opts.trailing_search_mods.path = Some(first);
        }
        return Ok(());
    }
    if !trailing_paths.is_empty() {
        let all_scoped = pending_queries.iter().all(|q| !q.paths.is_empty());
        for q in &mut pending_queries {
            if q.paths.is_empty() || all_scoped {
                for p in &trailing_paths {
                    push_distinct_path(&mut q.paths, p.clone());
                }
            }
        }
    }
    let has_multi_path = pending_queries.iter().any(|q| q.paths.len() > 1);
    let expanded_total = pending_queries
        .iter()
        .fold(0usize, |acc, q| acc.saturating_add(q.paths.len().max(1)));
    if has_multi_path && expanded_total > MAX_BATCH_SEARCH_QUERIES {
        return Err(format!(
            "Expanding repeated --path flags produces {expanded_total} queries, which exceeds the batch_search maximum of {MAX_BATCH_SEARCH_QUERIES} queries per call. Narrow the path list, omit --path to search the whole --cwd, or split into multiple calls."
        ));
    }
    opts.search_queries.reserve(expanded_total);
    for pq in pending_queries {
        if pq.paths.is_empty() {
            let idx = opts.search_queries.len();
            let mut q = CliSearchQuery::new(pq.query_type, pq.pattern);
            q.apply_modifiers(&pq.mods);
            opts.search_queries.push(q);
            if !pq.explicit_type {
                opts.implicit_type_query_indices.insert(idx);
            }
        } else {
            for path in pq.paths {
                let idx = opts.search_queries.len();
                let mut q = CliSearchQuery::new(pq.query_type, pq.pattern.clone());
                q.apply_modifiers(&pq.mods);
                q.mods.path = Some(path);
                opts.search_queries.push(q);
                if !pq.explicit_type {
                    opts.implicit_type_query_indices.insert(idx);
                }
            }
        }
    }
    Ok(())
}

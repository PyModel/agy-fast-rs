use super::dedup::prepare_match_set;
use super::smart::{EnclosingSectionOpts, SymbolSectionOpts};
use super::{
    ContentSearchResult, DEFAULT_TEXT_MATCHES, ExecutedQuerySection, FileLines, ListedPath,
    MAX_CONTEXT_LINES, Map, MatchSection, OutputMode, Path, PathBuf, PathListing,
    QueryBudgetContext, RejectedQuery, SearchQuery, SearchQueryType, SymbolModeOpts, Value,
    build_enclosing_section, build_symbol_regex_pattern, build_symbol_section, clamp_usize_opt,
    format_did_you_mean_suffix_sync, format_matched_file_header, js_trim, non_null,
    non_null_non_empty_str, resolve_path, run_bm25_query, run_content_search_in_process,
    run_fuzzy_query, run_git_query, run_glob_query, run_impact_query, run_related_query,
    runtime_err, schema_err, validation_text, value_as_js_string,
};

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

pub(super) struct ParsedQuery {
    pub(super) index: usize,
    pub(super) header: String,
    pub(super) query: SearchQuery,
    pub(super) effective_path: Option<String>,
    pub(super) search_root: PathBuf,
}

pub(super) fn parse_raw_query(
    raw_query: &Map<String, Value>,
    index: usize,
    base_cwd: &Path,
) -> Result<ParsedQuery, RejectedQuery> {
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
            &header,
            "Query 'pattern' must be a non-empty string",
        ));
    };

    let path = match parse_optional_string(raw_query, "path", "Query 'path' must be a string path")
    {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(&header, msg)),
    };
    let cwd = match parse_optional_string(raw_query, "cwd", "Query 'cwd' must be a string path") {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(&header, msg)),
    };
    let glob = match parse_optional_string(raw_query, "glob", "Query 'glob' must be a string") {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(&header, msg)),
    };
    let file_type = match parse_optional_string(raw_query, "fileType", "fileType must be a string")
    {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(&header, msg)),
    };
    let multiline = match parse_optional_bool(raw_query, "multiline", "multiline must be a boolean")
    {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(&header, msg)),
    };
    let enclosing = match parse_optional_bool(raw_query, "enclosing", "enclosing must be a boolean")
    {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(&header, msg)),
    };
    let dedup = match parse_optional_bool(raw_query, "dedup", "dedup must be a boolean") {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(&header, msg)),
    };
    let group_noisy =
        match parse_optional_bool(raw_query, "groupNoisy", "groupNoisy must be a boolean") {
            Ok(v) => v,
            Err(msg) => return Err(schema_err(&header, msg)),
        };
    let case_sensitive = match parse_optional_bool(
        raw_query,
        "caseSensitive",
        "caseSensitive must be a boolean",
    ) {
        Ok(v) => v,
        Err(msg) => return Err(schema_err(&header, msg)),
    };

    let output_mode = match non_null_non_empty_str(raw_query, "outputMode") {
        None => OutputMode::Content,
        Some(Value::String(s)) => match s.as_str() {
            "content" => OutputMode::Content,
            "files_with_matches" => OutputMode::FilesWithMatches,
            "count" => OutputMode::Count,
            _ => return Err(schema_err(&header, "Invalid outputMode")),
        },
        Some(_) => return Err(schema_err(&header, "Invalid outputMode")),
    };

    let sort_by = match non_null_non_empty_str(raw_query, "sortBy") {
        None => None,
        Some(Value::String(s)) if s == "path" || s == "mtime" => Some(s.clone()),
        Some(_) => return Err(schema_err(&header, "Invalid sortBy")),
    };

    let Some(query_type) = raw_query
        .get("type")
        .and_then(Value::as_str)
        .and_then(SearchQueryType::parse)
    else {
        return Err(RejectedQuery {
            text: validation_text(&header, &format!("Unsupported query type: {type_disp}")),
            reason: "Unsupported query type",
        });
    };

    if query_type == SearchQueryType::Symbol && js_trim(&pattern).is_empty() {
        return Err(schema_err(
            &header,
            "Symbol 'pattern' must be a non-empty identifier",
        ));
    }
    if query_type == SearchQueryType::Bm25 && js_trim(&pattern).is_empty() {
        return Err(schema_err(
            &header,
            "BM25 'pattern' must be a non-empty search query",
        ));
    }
    if query_type == SearchQueryType::Impact && js_trim(&pattern).is_empty() {
        return Err(schema_err(
            &header,
            "Impact 'pattern' must be a symbol name, '<file>::<symbol>', '@changed', or '@staged'",
        ));
    }

    if dedup == Some(true) || group_noisy == Some(true) {
        if !matches!(
            query_type,
            SearchQueryType::Text
                | SearchQueryType::Regex
                | SearchQueryType::Symbol
                | SearchQueryType::Bm25
        ) {
            return Err(schema_err(
                &header,
                "dedup and groupNoisy are only supported for content/bm25 queries (not glob, fuzzy, git, related, or impact)",
            ));
        }
        if output_mode != OutputMode::Content {
            return Err(schema_err(
                &header,
                "dedup and groupNoisy are only supported when outputMode is 'content'",
            ));
        }
        if dedup == Some(true)
            && ((enclosing == Some(true) && query_type != SearchQueryType::Bm25)
                || query_type == SearchQueryType::Symbol)
        {
            return Err(schema_err(
                &header,
                "dedup is only supported for text/regex/bm25 content queries (not symbol or non-bm25 enclosing mode)",
            ));
        }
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
        dedup,
        group_noisy,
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

pub(super) struct ContentQueryMeta {
    sym_name: String,
    requested_max: usize,
    summary_mode: bool,
}

pub(super) fn prepare_content_exec_query(query: &SearchQuery) -> (SearchQuery, ContentQueryMeta) {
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
    let requested_max = clamp_usize_opt(query.max_results.as_ref(), 1, 200, DEFAULT_TEXT_MATCHES);
    let exec_query = if is_symbol {
        SearchQuery {
            query_type: SearchQueryType::Regex,
            pattern: build_symbol_regex_pattern(&sym_name),
            multiline: Some(false),
            max_results: if summary_mode {
                query.max_results.clone()
            } else {
                Some(Value::from(requested_max.max(200)))
            },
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

pub(super) async fn render_content_query_section(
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
        Err(msg) => return runtime_err(&header, &msg),
    };
    let budget_note = if res.budget_exceeded {
        "; scan budget reached — narrow 'path' or 'glob'"
    } else {
        ""
    };
    let unsearched_note = res.unsearched_note();

    if res.files.is_empty() && (summary_mode || !is_symbol || res.incomplete()) {
        let body = if res.budget_exceeded {
            "(no matches before scan budget reached — narrow 'path' or 'glob')"
        } else if unsearched_note.is_empty() {
            "(no matches)"
        } else {
            "(no matches in the files that were searched)"
        };
        return ExecutedQuerySection::fixed(format!("{header}\n{body}{unsearched_note}"))
            .empty_scan(res.incomplete());
    }

    if summary_mode {
        let footer = if res.truncated {
            format!(
                "\n... [truncated; showing {} files{budget_note}]",
                res.files.len()
            )
        } else {
            String::new()
        };
        let is_count = query.output_mode == OutputMode::Count;
        return PathListing {
            header,
            paths: res
                .files
                .iter()
                .map(|file| ListedPath {
                    path: format_matched_file_header(file),
                    count: is_count.then(|| file.count.unwrap_or(0)),
                })
                .collect(),
            count_unit: if !is_symbol && query.multiline == Some(true) {
                "matches"
            } else {
                "matching lines"
            },
            is_ranked: false,
            is_requested: query.max_results.is_some(),
            footer: format!("{footer}{unsearched_note}"),
        }
        .into();
    }

    let want_group_noisy = query.group_noisy == Some(true);
    let want_dedup = query.dedup == Some(true);

    if query.enclosing == Some(true) {
        let sm_opts = SymbolModeOpts {
            symbol: sym_name,
            case_sensitive: query.case_sensitive != Some(false),
            max_results: requested_max,
        };
        let enc_opts = EnclosingSectionOpts {
            symbol_mode: is_symbol.then_some(&sm_opts),
            group_noisy: want_group_noisy,
            scan_truncated: res.truncated,
            budget_exceeded: res.budget_exceeded,
            use_outline_cache: true,
            remaining_ms: budget.remaining_ms(),
        };
        return build_enclosing_section(header, base_cwd, res.files.as_slice(), &enc_opts)
            .await
            .with_warning(unsearched_note);
    }

    if is_symbol {
        let sym_opts = SymbolSectionOpts {
            symbol: sym_name,
            case_sensitive: query.case_sensitive != Some(false),
            group_noisy: want_group_noisy,
            max_results: requested_max,
            scan_truncated: res.truncated,
            budget_exceeded: res.budget_exceeded,
        };
        let sec = build_symbol_section(header, res.files.as_slice(), &sym_opts);
        return ExecutedQuerySection::with_custom_fit(sec.text, sec.custom_fit)
            .with_warning(unsearched_note);
    }

    let budget_notice = if res.budget_exceeded {
        "\n... [scan budget reached — narrow 'path' or 'glob']"
    } else {
        ""
    };
    let context_lines = clamp_usize_opt(query.context_lines.as_ref(), 0, MAX_CONTEXT_LINES, 0);
    let (file_lines, dedup_note) = if want_dedup || want_group_noisy {
        let prepared = prepare_match_set(
            &res.files,
            want_dedup,
            want_group_noisy,
            context_lines,
            Some(budget.call_deadline),
        );
        let note = if prepared.dedup_skipped_budget {
            "\n... [dedup skipped: call time budget reached]".to_owned()
        } else if prepared.collapsed_duplicates > 0 {
            format!(
                "\n... [dedup: collapsed {} near-duplicate match(es)]",
                prepared.collapsed_duplicates
            )
        } else {
            String::new()
        };
        let lines = prepared
            .files
            .into_iter()
            .map(|item| {
                FileLines::from_prepared(
                    &item.file,
                    &item.line_notes,
                    &item.line_similar_counts,
                    item.collapsed_match_lines,
                    item.group_divider,
                )
            })
            .collect();
        (lines, note)
    } else {
        (
            res.files.iter().map(FileLines::new).collect(),
            String::new(),
        )
    };
    MatchSection {
        header,
        files: file_lines,
        is_capped: res.truncated,
        context_lines,
        max_text: requested_max,
        footer: format!("{dedup_note}{budget_notice}{unsearched_note}"),
    }
    .into()
}

pub(super) async fn execute_parsed_query(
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
    // Git paths can exist only in HEAD or the index. For a local diff the graph
    // always uses the workspace root and the selected path is a literal pathspec.
    let stat_root = if query.query_type == SearchQueryType::Impact
        && super::smart::impact::is_workspace_diff(&query.pattern, &search_root, base_cwd)
    {
        base_cwd
    } else {
        &search_root
    };
    let target_stat = match tokio::fs::metadata(stat_root).await {
        Ok(st) => st,
        Err(err) => {
            let hint = if err.kind() == std::io::ErrorKind::NotFound {
                let sr = search_root.clone();
                let bc = base_cwd.to_path_buf();
                let call_stats = crate::utils::telemetry::current_call_stats();
                tokio::task::spawn_blocking(move || {
                    crate::utils::telemetry::with_sync_call_stats(call_stats, || {
                        format_did_you_mean_suffix_sync(&sr, &bc, true)
                    })
                })
                .await
                .unwrap_or_default()
            } else {
                String::new()
            };
            let label = effective_path
                .as_deref()
                .map_or_else(|| base_cwd.display().to_string(), str::to_string);
            return runtime_err(&header, &format!("Path does not exist: {label}{hint}"));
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
                Ok(out) => ExecutedQuerySection::fixed(format!("{header}\n{out}")),
                Err(msg) => runtime_err(&header, &msg),
            }
        }
        SearchQueryType::Glob => {
            match run_glob_query(
                header.clone(),
                &query,
                &search_root,
                base_cwd,
                target_stat.is_file(),
                budget,
            )
            .await
            {
                Ok(section) => section,
                Err(msg) => runtime_err(&header, &msg),
            }
        }
        SearchQueryType::Fuzzy => {
            match run_fuzzy_query(
                header.clone(),
                &query,
                &search_root,
                base_cwd,
                target_stat.is_file(),
                budget,
            )
            .await
            {
                Ok(section) => section,
                Err(msg) => runtime_err(&header, &msg),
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
                Ok(section) => section,
                Err(msg) => runtime_err(&header, &msg),
            }
        }
        SearchQueryType::Bm25 => {
            match run_bm25_query(
                header.clone(),
                &query,
                &search_root,
                base_cwd,
                target_stat.is_file(),
                budget,
            )
            .await
            {
                Ok(section) => section,
                Err(msg) => runtime_err(&header, &msg),
            }
        }
        SearchQueryType::Impact => {
            match run_impact_query(
                header.clone(),
                &query,
                &search_root,
                base_cwd,
                target_stat.is_file(),
                budget,
            )
            .await
            {
                Ok(impact) => ExecutedQuerySection::with_custom_fit(impact.text, impact.custom_fit),
                Err(msg) => runtime_err(&header, &msg),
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

#[tokio::test]
async fn expired_search_budget_never_counts_as_an_answer() -> Result<(), Box<dyn std::error::Error>>
{
    let root = tempfile::tempdir()?;
    let budget = QueryBudgetContext {
        call_deadline: std::time::Instant::now(),
        walk_timeout_ms: 1000,
        walk_max_dirs: 100,
        dir_cache: None,
        ignore_cache: None,
        walk_cache: None,
    };
    std::fs::write(root.path().join("absent"), "isolated")?;
    for kind in [
        "text", "regex", "symbol", "glob", "fuzzy", "bm25", "impact", "related",
    ] {
        let args = serde_json::json!({"type":kind, "pattern":"absent"});
        let query = parse_raw_query(args.as_object().ok_or("missing query")?, 0, root.path())
            .map_err(|err| err.text)?;
        let section = execute_parsed_query(query, root.path(), &budget).await;
        let expected = if kind == "impact" {
            "exceeded the call deadline"
        } else {
            "budget reached"
        };
        assert!(section.text.contains(expected), "{}", section.text);
        assert!(
            matches!(section.outcome, super::QueryOutcome::Failed(_)),
            "{kind}"
        );
    }
    Ok(())
}

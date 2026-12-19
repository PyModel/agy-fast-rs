use super::{
    ContentSearchResult, ExecutedContentResult, ExecutedQuerySection, MAX_CONTEXT_LINES,
    OutputMode, PERMISSION_DENIED_WARNING, ParsedQuery, Path, QueryBudgetContext, SearchQuery,
    SearchQueryType, SymbolModeOpts, Value, build_enclosing_section, build_symbol_regex_pattern,
    build_symbol_section, clamp_usize_opt, format_did_you_mean_suffix_sync, format_file_matches,
    format_matched_file_header, js_trim, run_content_search_in_process, run_fuzzy_query,
    run_git_query, run_glob_query, run_related_query, runtime_err, wrap_custom_fit_with_perm_note,
};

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

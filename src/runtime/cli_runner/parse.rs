use crate::utils::utf16::js_trim;

use super::flags::{
    CliSearchQuery, InlineEditHunkSpec, ParsedCliOptions, PendingHunk, SearchQueryModifiers,
    consume_search_pattern, consume_value, flush_active_edit_file, flush_pending_hunk,
    get_misused_flag_hint, is_bool_long_flag, is_value_long_flag, parse_search_query_type,
    push_scoped_query, valid_flags_hint,
};
use super::{CliCanonicalTool, parse_int_flag};

fn parse_inline_bool_flag(flag: &str, inline_value: Option<&str>) -> Result<bool, String> {
    let Some(raw) = inline_value else {
        return Ok(true);
    };
    match js_trim(raw).to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => Err(format!(
            "Invalid boolean value for {flag}: '{other}' (expected true or false)"
        )),
    }
}

#[optimize(size)]
pub(super) fn parse_tool_flags(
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
            && (is_value_long_flag(candidate) || is_bool_long_flag(candidate))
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
                opts.cwd_arg_index = Some(i);
                i += 1;
                continue;
            }
            "--max-chars" | "--maxChars" => {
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
                opts.json_arg_index = Some(i);
                i += 1;
                continue;
            }
            "--json-b64" => {
                if opts.json_b64_raw.is_some() {
                    return Err("Cannot pass '--json-b64' more than once.".to_owned());
                }
                opts.json_b64_raw = Some(consume_value(raw_args, &mut i, arg, inline_value)?);
                opts.json_b64_arg_index = Some(i);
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
                "--bm25" => {
                    if let Some(prev_type) = pending_type {
                        return Err(format!(
                            "Cannot combine '--type {prev_type}' with '{arg}'. Use '{arg} \"<pattern>\"' directly or '--type {prev_type} --pattern \"<pattern>\"'."
                        ));
                    }
                    let pat = consume_search_pattern(raw_args, &mut i, arg, inline_value, "bm25")?;
                    push_scoped_query(
                        &mut opts,
                        "bm25",
                        pat,
                        true,
                        &mut pending_mods,
                        &mut pending_type,
                        &mut pending_path_flag,
                    );
                    true
                }
                "--impact" => {
                    if let Some(prev_type) = pending_type {
                        return Err(format!(
                            "Cannot combine '--type {prev_type}' with '{arg}'. Use '{arg} \"<pattern>\"' directly or '--type {prev_type} --pattern \"<pattern>\"'."
                        ));
                    }
                    let pat =
                        consume_search_pattern(raw_args, &mut i, arg, inline_value, "impact")?;
                    push_scoped_query(
                        &mut opts,
                        "impact",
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
                            "Invalid --type: {norm} (expected text, regex, symbol, related, bm25, impact, glob, fuzzy, or git)"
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
                "--file-type" | "--fileType" => {
                    pending_mods.file_type =
                        Some(consume_value(raw_args, &mut i, arg, inline_value)?);
                    true
                }
                "--glob-filter" | "--globFilter" => {
                    pending_mods.glob = Some(consume_value(raw_args, &mut i, arg, inline_value)?);
                    true
                }
                "--output-mode" | "--outputMode" => {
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
                "--sort-by" | "--sortBy" => {
                    let raw_sort = consume_value(raw_args, &mut i, arg, inline_value)?;
                    let sort_by = match js_trim(&raw_sort).to_ascii_lowercase().as_str() {
                        "path" => "path",
                        "mtime" => "mtime",
                        other => return Err(format!("Invalid --sort-by: {other}")),
                    };
                    pending_mods.sort_by = Some(sort_by);
                    true
                }
                "--context" | "-C" | "--context-lines" | "--contextLines" => {
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    pending_mods.context_lines = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                "--max-results" | "--maxResults" => {
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    pending_mods.max_results = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                "--ignore-case" | "-i" | "--ignoreCase" => {
                    let ignore = parse_inline_bool_flag(arg, inline_value)?;
                    pending_mods.case_sensitive = Some(!ignore);
                    true
                }
                "--multiline" => {
                    pending_mods.multiline = Some(parse_inline_bool_flag(arg, inline_value)?);
                    true
                }
                "--enclosing" => {
                    pending_mods.enclosing = Some(parse_inline_bool_flag(arg, inline_value)?);
                    true
                }
                "--dedup" => {
                    pending_mods.dedup = Some(parse_inline_bool_flag(arg, inline_value)?);
                    true
                }
                "--group-noisy" | "--groupNoisy" => {
                    pending_mods.group_noisy = Some(parse_inline_bool_flag(arg, inline_value)?);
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
                "--pack" => {
                    opts.pack_query = Some(consume_value(raw_args, &mut i, arg, inline_value)?);
                    true
                }
                "--path" | "-p" => {
                    opts.pack_path = Some(consume_value(raw_args, &mut i, arg, inline_value)?);
                    true
                }
                "--delta" => {
                    opts.delta = Some(parse_inline_bool_flag(arg, inline_value)?);
                    true
                }
                "--session" => {
                    opts.session = Some(consume_value(raw_args, &mut i, arg, inline_value)?);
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
                "--output-mode" | "--outputMode" => {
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
                "--timeout" | "--timeout-sec" | "--timeoutSec" => {
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    opts.timeout_sec = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                "--fail-fast" | "--failFast" => {
                    opts.fail_fast = Some(parse_inline_bool_flag(arg, inline_value)?);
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
                "--replace-all" | "--replaceAll" => {
                    let Some(ref mut hunk) = pending_hunk else {
                        return Err(
                            "'--replace-all' requires an active '--old <target>' hunk.".to_owned()
                        );
                    };
                    hunk.replace_all = parse_inline_bool_flag(arg, inline_value)?;
                    true
                }
                "--start-line" | "--startLine" => {
                    let Some(ref mut hunk) = pending_hunk else {
                        return Err(
                            "'--start-line' requires an active '--old <target>' hunk.".to_owned()
                        );
                    };
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    hunk.start_line = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                "--end-line" | "--endLine" => {
                    let Some(ref mut hunk) = pending_hunk else {
                        return Err(
                            "'--end-line' requires an active '--old <target>' hunk.".to_owned()
                        );
                    };
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    hunk.end_line = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                "--best-effort" | "--bestEffort" => {
                    opts.best_effort = Some(parse_inline_bool_flag(arg, inline_value)?);
                    true
                }
                "--dry-run" | "--dryRun" => {
                    opts.dry_run = Some(parse_inline_bool_flag(arg, inline_value)?);
                    true
                }
                "--diff" => {
                    opts.diff = Some(parse_inline_bool_flag(arg, inline_value)?);
                    true
                }
                "--verify" => {
                    opts.verify = Some(consume_value(raw_args, &mut i, arg, inline_value)?);
                    true
                }
                "--verify-timeout"
                | "--verify-timeout-sec"
                | "--verifyTimeout"
                | "--verifyTimeoutSec" => {
                    let val = consume_value(raw_args, &mut i, arg, inline_value)?;
                    opts.verify_timeout_sec = Some(parse_int_flag(arg, Some(&val))?);
                    true
                }
                "--max-verify-chars" | "--maxVerifyChars" => {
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

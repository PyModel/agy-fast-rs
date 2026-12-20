use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use tokio::io::AsyncReadExt;

use crate::utils::fs_utils::{detect_utf16_bom, resolve_path};
use crate::utils::utf16::js_trim;

use super::flags::{CliSearchQuery, InlineEditFileSpec, ParsedCliOptions};
use super::parse::parse_tool_flags;
use super::{
    CliCanonicalTool, LINE_RANGE_SUFFIX_RE, MAX_CLI_STDIN_BYTES, decode_json_base64_payload,
    format_cli_usage, parse_json_payload, re_is_match, read_stdin_text, resolve_cli_tool_alias,
    should_cli_exit_non_zero, unknown_command_hint,
};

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
    let emitted = text
        .len()
        .saturating_add(usize::from(!text.ends_with('\n')));
    crate::utils::telemetry::record_emitted_bytes(u64::try_from(emitted).unwrap_or(u64::MAX));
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

use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use tokio::io::AsyncReadExt;

use crate::utils::fs_utils::{detect_utf16_bom, resolve_path};
use crate::utils::read_session::ActiveReadSession;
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

/// Telemetry-enriched outcome of a `--cli` invocation.
#[derive(Debug, Clone)]
pub(crate) struct CliRunOutcome {
    pub(crate) exit_code: u8,
    pub(crate) batch_size: u32,
    pub(crate) effective_cwd: Option<PathBuf>,
    pub(crate) error_text: String,
    pub(crate) is_help: bool,
}

impl CliRunOutcome {
    const fn help() -> Self {
        Self {
            exit_code: 0,
            batch_size: 1,
            effective_cwd: None,
            error_text: String::new(),
            is_help: true,
        }
    }

    fn err(msg: String, effective_cwd: Option<PathBuf>) -> Self {
        Self {
            exit_code: 1,
            batch_size: 1,
            effective_cwd,
            error_text: msg,
            is_help: false,
        }
    }
}

fn write_stderr_line(msg: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{msg}");
    let _ = stderr.flush();
}

fn known_cli_tool_label(msg: &str) -> Option<&'static str> {
    for tool in [
        "batch_search",
        "quick_outline",
        "read_slices",
        "apply_edits",
        "run_checks",
    ] {
        let needle = format!("'{tool}'");
        if msg.contains(&needle) {
            return Some(tool);
        }
    }
    None
}

/// Maps CLI parser / pre-execution errors to structured, caller-value-free summaries so
/// rejected arguments or arbitrary caller tokens are never persisted into local telemetry.
fn sanitize_cli_error_for_telemetry(msg: &str) -> String {
    let lower = msg.to_ascii_lowercase();
    if lower.starts_with("error: unknown option ") {
        return known_cli_tool_label(msg).map_or_else(
            || "Error: Unknown option".to_owned(),
            |t| format!("Error: Unknown option for '{t}'"),
        );
    }
    if lower.starts_with("error: unknown --cli command ") {
        return "Error: unknown --cli command".to_owned();
    }
    if lower.starts_with("error: cannot pass ") {
        return "Error: Cannot pass duplicate flag".to_owned();
    }
    if lower.starts_with("error: cannot combine ") {
        return "Error: Cannot combine conflicting input flags".to_owned();
    }
    if lower.starts_with("error: missing value after ") {
        return "Error: Missing value after flag".to_owned();
    }
    if lower.starts_with("error: missing file path after ") {
        return "Error: Missing file path after flag".to_owned();
    }
    if lower.starts_with("error: expected integer value after ") {
        return "Error: Expected integer value after flag".to_owned();
    }
    if lower.starts_with("error: unexpected positional argument") {
        return "Error: Unexpected positional argument".to_owned();
    }
    if lower.starts_with("error: invalid boolean value") {
        return "Error: Invalid boolean value".to_owned();
    }
    if lower.starts_with("error: invalid --") {
        return "Error: Invalid option value".to_owned();
    }
    if lower.starts_with("error: '--cwd' must be") {
        return "Error: '--cwd' must be a non-empty directory path.".to_owned();
    }
    if lower.starts_with("error: 'cwd' in json") {
        return "Error: 'cwd' in JSON input must be a string.".to_owned();
    }
    if lower.starts_with("error: '--stdin' was specified") {
        return "Error: '--stdin' was specified but stdin is empty.".to_owned();
    }
    if lower.contains("json") || lower.contains("base64") {
        return "Error: Invalid JSON input".to_owned();
    }
    if lower.contains("input file") {
        return "Error: Failed to read input file".to_owned();
    }
    if lower.starts_with("error: '")
        && (lower.contains("requires") || lower.contains("must follow"))
    {
        return "Error: Invalid CLI flag usage".to_owned();
    }
    "Error: CLI invocation failed".to_owned()
}

fn fail_with_stderr(msg: &str, effective_cwd: Option<PathBuf>) -> CliRunOutcome {
    write_stderr_line(msg);
    CliRunOutcome::err(sanitize_cli_error_for_telemetry(msg), effective_cwd)
}

fn write_output(text: &str) -> std::io::Result<()> {
    // Rust's stdout wrapper treats EBADF as success. A session needs an actual write.
    #[cfg(unix)]
    let mut output = {
        use std::os::fd::AsFd;
        std::fs::File::from(std::io::stdout().as_fd().try_clone_to_owned()?)
    };
    #[cfg(not(unix))]
    let mut output = std::io::stdout().lock();
    // Detached Windows processes can silently discard writes to null stdout.
    #[cfg(windows)]
    if std::os::windows::io::AsRawHandle::as_raw_handle(&output).is_null() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "standard output is unavailable",
        ));
    }
    output.write_all(text.as_bytes())?;
    if !text.ends_with('\n') {
        output.write_all(b"\n")?;
    }
    output.flush()
}

fn emit_cli_result(
    tool: CliCanonicalTool,
    effective_cwd: PathBuf,
    exec: CliToolExecution,
) -> CliRunOutcome {
    let CliToolExecution {
        ref payload,
        ref text,
        is_error,
        all_sections_failed,
        session,
    } = exec;
    if let Err(err) = write_output(text) {
        return fail_with_stderr(
            &format!("Error: failed to write CLI output: {err}"),
            Some(effective_cwd),
        );
    }
    session.commit();
    let emitted = text
        .len()
        .saturating_add(usize::from(!text.ends_with('\n')));
    crate::utils::telemetry::record_emitted_bytes(u64::try_from(emitted).unwrap_or(u64::MAX));
    let tail = text
        .as_bytes()
        .get(text.len().saturating_sub(512)..)
        .unwrap_or(text.as_bytes());
    if memchr::memmem::find(tail, b"Full output saved:").is_some()
        || memchr::memmem::find(tail, b"Output saved (capped at ").is_some()
        || memchr::memmem::find(tail, b"[truncated:").is_some()
        || memchr::memmem::find(tail, b"[output truncated").is_some()
    {
        crate::utils::telemetry::record_wire_clamped();
    }
    let exit_code = u8::from(should_cli_exit_non_zero(
        tool,
        text,
        is_error,
        all_sections_failed,
    ));
    CliRunOutcome {
        exit_code,
        batch_size: crate::utils::telemetry::extract_batch_size(tool.as_str(), payload),
        effective_cwd: Some(effective_cwd),
        error_text: if exit_code != 0 {
            text.to_owned()
        } else {
            String::new()
        },
        is_help: false,
    }
}

struct CliToolExecution {
    session: ActiveReadSession,
    payload: Map<String, Value>,
    text: String,
    is_error: bool,
    all_sections_failed: Option<bool>,
}

fn run_sync_outline_or_slice(
    tool: CliCanonicalTool,
    invoked_as_pack: bool,
    opts: ParsedCliOptions,
    json_input: Option<Map<String, Value>>,
    effective_cwd: &Path,
) -> Result<CliToolExecution, String> {
    let effective_cwd_str = effective_cwd.to_string_lossy().into_owned();
    match tool {
        CliCanonicalTool::QuickOutline => {
            let mut payload = if let Some(map) = json_input {
                map
            } else {
                if opts.positionals.is_empty() {
                    return Err(
                        "Error: 'outline' requires one or more file paths (e.g. --cli outline src/a.ts src/b.ts) or JSON input.".to_owned(),
                    );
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
            Ok(CliToolExecution {
                session: ActiveReadSession::Noop,
                payload,
                text: res.text,
                is_error: res.is_error,
                all_sections_failed: Some(res.all_sections_failed),
            })
        }
        CliCanonicalTool::ReadSlices => {
            let mut payload = if let Some(map) = json_input {
                map
            } else if invoked_as_pack || opts.pack_query.is_some() {
                if !opts.outline_files.is_empty() || !opts.symbol_specs.is_empty() {
                    return Err(
                        "Error: cannot combine '--pack' with '--outline' or '--symbol'.".to_owned(),
                    );
                }
                if !invoked_as_pack && !opts.positionals.is_empty() {
                    return Err(
                        "Error: cannot combine '--pack' with positional lineRanges/symbol arguments."
                            .to_owned(),
                    );
                }
                if invoked_as_pack && opts.pack_query.is_some() && !opts.positionals.is_empty() {
                    return Err(
                        "Error: pass the pack query either positionally (--cli pack \"<query>\") or via --pack \"<query>\", not both."
                            .to_owned(),
                    );
                }
                let raw_query = opts
                    .pack_query
                    .unwrap_or_else(|| opts.positionals.join(" "));
                if js_trim(&raw_query).is_empty() {
                    return Err(
                        "Error: 'pack' requires a non-empty query string (e.g. --cli pack \"invoice tax\" [--path src] [--max-chars 4000])."
                            .to_owned(),
                    );
                }
                let mut pack_obj = Map::new();
                pack_obj.insert("query".to_owned(), Value::String(raw_query));
                if let Some(path) = opts.pack_path {
                    pack_obj.insert("path".to_owned(), Value::String(path));
                }
                let mut map = Map::new();
                map.insert("pack".to_owned(), Value::Object(pack_obj));
                map
            } else {
                if opts.pack_path.is_some() {
                    return Err(
                        "Error: '--path' on 'read_slices' requires '--pack <query>' (or '--cli pack')."
                            .to_owned(),
                    );
                }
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
                    return Err(
                        "Error: 'slice' requires lineRanges specs (e.g. src/a.ts:1-60), symbol specs (e.g. src/a.ts::fn), --outline <file>, --symbol <path::sym>, --pack <query>, or JSON input.".to_owned(),
                    );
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
            if let Some(delta) = opts.delta {
                payload.insert("delta".to_owned(), Value::Bool(delta));
            }
            if let Some(session) = opts.session {
                payload.insert("session".to_owned(), Value::String(session));
            }
            if let Some(mc) = opts.max_chars {
                if let Some(pack) = payload.get_mut("pack").and_then(Value::as_object_mut) {
                    pack.insert("maxChars".to_owned(), json!(mc));
                } else {
                    payload.insert("maxChars".to_owned(), json!(mc));
                }
            }
            let (res, session) =
                crate::tools::read_slices::prepare_read_slices(&payload, effective_cwd, None);
            Ok(CliToolExecution {
                session,
                payload,
                text: res.text,
                is_error: res.is_error,
                all_sections_failed: Some(res.all_sections_failed),
            })
        }
        _ => Err("Error: unsupported synchronous --cli tool.".to_owned()),
    }
}

/// Fast synchronous front-door for `--cli` invocations that need no async runtime
/// (`--help`, parse errors, and shorthand/`--json`/`--json-b64` `outline` / `slice`).
/// Returns `None` when async execution (`search`, `edit`, `check`, `--stdin`, `--from-file`) is needed.
pub(crate) fn try_run_sync_cli_with_meta(args: &[String]) -> Option<CliRunOutcome> {
    let cmd_arg = args.first().map(String::as_str);
    if matches!(cmd_arg, None | Some("" | "--help" | "-h" | "help")) {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{}", format_cli_usage());
        let _ = stdout.flush();
        return Some(CliRunOutcome::help());
    }
    let cmd_str = cmd_arg?;
    let rest = args.get(1..).unwrap_or(&[]);
    let invoked_as_pack = js_trim(cmd_str).eq_ignore_ascii_case("pack");
    let Some(tool) = resolve_cli_tool_alias(Some(cmd_str)) else {
        let hint = unknown_command_hint(cmd_str).map_or_else(String::new, |h| format!(" {h}"));
        return Some(fail_with_stderr(
            &format!(
                "Error: unknown --cli command '{cmd_str}'.{hint} Expected one of: search, outline, slice, pack, edit, check (or --help)."
            ),
            None,
        ));
    };
    let opts = match parse_tool_flags(tool, rest) {
        Ok(opts) => opts,
        Err(msg) => return Some(fail_with_stderr(&format!("Error: {msg}"), None)),
    };
    if opts.show_help {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{}", format_cli_usage());
        let _ = stdout.flush();
        return Some(CliRunOutcome::help());
    }
    if let Some(ref cwd) = opts.cwd
        && js_trim(cwd).is_empty()
    {
        return Some(fail_with_stderr(
            "Error: '--cwd' must be a non-empty directory path.",
            None,
        ));
    }
    let default_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cli_cwd = opts
        .cwd
        .as_deref()
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .map(|c| resolve_path(c, Some(&default_cwd)));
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
        || !opts.symbol_specs.is_empty()
        || opts.pack_query.is_some()
        || opts.pack_path.is_some();
    let inline_json_sources =
        usize::from(opts.json_raw.is_some()) + usize::from(opts.json_b64_raw.is_some());
    if !has_shorthand_args && inline_json_sources == 0 {
        return None;
    }
    if inline_json_sources > 1 {
        return Some(fail_with_stderr(
            "Error: Cannot combine '--json', '--file'/'--from-file', and '--stdin' (or '--json-b64').",
            cli_cwd,
        ));
    }
    if inline_json_sources > 0 && has_shorthand_args {
        return Some(fail_with_stderr(
            "Error: Cannot combine JSON input ('--json'/'--json-b64'/'--file'/'--from-file'/'--stdin') with positional arguments or shorthand query/outline/edit flags.",
            cli_cwd,
        ));
    }
    let json_input = if let Some(ref raw) = opts.json_raw {
        let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        match parse_json_payload(stripped, tool) {
            Ok(v) => Some(v),
            Err(msg) => return Some(fail_with_stderr(&format!("Error: {msg}"), cli_cwd)),
        }
    } else if let Some(ref raw) = opts.json_b64_raw {
        match decode_json_base64_payload(raw, tool) {
            Ok(v) => Some(v),
            Err(msg) => return Some(fail_with_stderr(&format!("Error: {msg}"), cli_cwd)),
        }
    } else {
        None
    };
    if let Some(ref map) = json_input
        && let Some(cwd_val) = map.get("cwd")
        && !cwd_val.is_null()
        && !cwd_val.is_string()
    {
        return Some(fail_with_stderr(
            "Error: 'cwd' in JSON input must be a string.",
            cli_cwd,
        ));
    }
    let json_cwd = json_input
        .as_ref()
        .and_then(|m| m.get("cwd"))
        .and_then(Value::as_str)
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .map(|c| resolve_path(c, Some(&default_cwd)));
    let effective_cwd = cli_cwd.or(json_cwd).unwrap_or(default_cwd);
    match run_sync_outline_or_slice(tool, invoked_as_pack, opts, json_input, &effective_cwd) {
        Ok(exec) => Some(emit_cli_result(tool, effective_cwd, exec)),
        Err(msg) => Some(fail_with_stderr(&msg, Some(effective_cwd))),
    }
}

/// Execute `agy-fast --cli <args...>` and return the process exit status code.
pub async fn run_agy_fast_cli(args: &[String]) -> u8 {
    run_agy_fast_cli_with_meta(args).await.exit_code
}

/// Execute `agy-fast --cli <args...>` and return exit code plus telemetry metadata.
pub(crate) async fn run_agy_fast_cli_with_meta(args: &[String]) -> CliRunOutcome {
    let default_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cmd_arg = args.first().map(String::as_str);
    if matches!(cmd_arg, None | Some("" | "--help" | "-h" | "help")) {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{}", format_cli_usage());
        let _ = stdout.flush();
        return CliRunOutcome::help();
    }

    let Some(cmd_str) = cmd_arg else {
        return CliRunOutcome::help();
    };
    let rest = args.get(1..).unwrap_or(&[]);
    let invoked_as_pack = js_trim(cmd_str).eq_ignore_ascii_case("pack");
    let Some(tool) = resolve_cli_tool_alias(Some(cmd_str)) else {
        let hint = unknown_command_hint(cmd_str).map_or_else(String::new, |h| format!(" {h}"));
        return fail_with_stderr(
            &format!(
                "Error: unknown --cli command '{cmd_str}'.{hint} Expected one of: search, outline, slice, pack, edit, check (or --help)."
            ),
            None,
        );
    };

    let opts = match parse_tool_flags(tool, rest) {
        Ok(opts) => opts,
        Err(msg) => return fail_with_stderr(&format!("Error: {msg}"), None),
    };

    if opts.show_help {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{}", format_cli_usage());
        let _ = stdout.flush();
        return CliRunOutcome::help();
    }

    if let Some(ref cwd) = opts.cwd
        && js_trim(cwd).is_empty()
    {
        return fail_with_stderr("Error: '--cwd' must be a non-empty directory path.", None);
    }
    let cli_cwd = opts
        .cwd
        .as_deref()
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .map(|c| resolve_path(c, Some(&default_cwd)));

    let has_shorthand_args = !opts.positionals.is_empty()
        || !opts.search_queries.is_empty()
        || !opts.outline_files.is_empty()
        || opts.trailing_search_type.is_some()
        || !opts.trailing_search_mods.is_empty()
        || !opts.symbol_specs.is_empty()
        || opts.pack_query.is_some()
        || opts.pack_path.is_some()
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
        Err(msg) => return fail_with_stderr(&format!("Error: {msg}"), cli_cwd),
    };

    if let Some(ref map) = json_input
        && let Some(cwd_val) = map.get("cwd")
        && !cwd_val.is_null()
        && !cwd_val.is_string()
    {
        return fail_with_stderr("Error: 'cwd' in JSON input must be a string.", cli_cwd);
    }

    let json_cwd = json_input
        .as_ref()
        .and_then(|m| m.get("cwd"))
        .and_then(Value::as_str)
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .map(|c| resolve_path(c, Some(&default_cwd)));
    let effective_cwd = cli_cwd.or(json_cwd).unwrap_or(default_cwd);
    let effective_cwd_str = effective_cwd.to_string_lossy().into_owned();

    let exec = match tool {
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
                    return fail_with_stderr(
                        "Error: 'search' requires at least one query (--text/--regex/--symbol/--related/--bm25/--impact/--glob/--fuzzy/--git/--pattern, --json, --file, or JSON on stdin).",
                        Some(effective_cwd),
                    );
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
            CliToolExecution {
                session: ActiveReadSession::Noop,
                payload,
                text: res.text,
                is_error: res.is_error,
                all_sections_failed: None,
            }
        }
        CliCanonicalTool::QuickOutline | CliCanonicalTool::ReadSlices => {
            match run_sync_outline_or_slice(tool, invoked_as_pack, opts, json_input, &effective_cwd)
            {
                Ok(res) => res,
                Err(msg) => return fail_with_stderr(&msg, Some(effective_cwd)),
            }
        }
        CliCanonicalTool::ApplyEdits => {
            if !opts.inline_edits.is_empty()
                && let Some(first_pos) = opts.positionals.first()
            {
                return fail_with_stderr(
                    &format!(
                        "Error: Unexpected positional argument '{first_pos}' for 'edit'. Pass target file via '--path <file>'."
                    ),
                    Some(effective_cwd),
                );
            }
            if json_input.is_none() && opts.inline_edits.is_empty() {
                return fail_with_stderr(
                    "Error: 'edit' requires inline flags (--path <file> --old <target> --new <replacement>) or JSON input via --from-file <edits.json>, --json '<json>', --json-b64 <base64>, or --stdin (e.g. {\"edits\":[...],\"bestEffort\":true}).",
                    Some(effective_cwd),
                );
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
            CliToolExecution {
                session: ActiveReadSession::Noop,
                payload,
                text: res.text,
                is_error: res.is_error,
                all_sections_failed: None,
            }
        }
        CliCanonicalTool::RunChecks => {
            let mut payload = if let Some(map) = json_input {
                map
            } else {
                if opts.positionals.is_empty() {
                    return fail_with_stderr(
                        "Error: 'check' requires one or more shell command strings (e.g. --cli check \"npm run typecheck\" \"npm test\") or JSON input.",
                        Some(effective_cwd),
                    );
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
            CliToolExecution {
                session: ActiveReadSession::Noop,
                payload,
                text: res.text,
                is_error: res.is_error,
                all_sections_failed: None,
            }
        }
    };

    emit_cli_result(tool, effective_cwd, exec)
}

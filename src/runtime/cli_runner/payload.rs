//! Pure, zero-I/O `--cli` pre-execution validation and MCP tool payload assembly.
//!
//! Shared as the single authoritative source of truth by the synchronous CLI fast-path,
//! the async CLI runner, and the `routing-hook` pre-execution guard.

use serde_json::{Map, Value, json};

use crate::utils::utf16::js_trim;

use super::flags::{CliSearchQuery, InlineEditFileSpec, ParsedCliOptions};
use super::{
    CliCanonicalTool, LINE_RANGE_SUFFIX_RE, decode_json_base64_payload, parse_json_payload,
    re_is_match,
};

pub(super) fn validate_json_cwd(map: &Map<String, Value>) -> Result<(), String> {
    if let Some(cwd_val) = map.get("cwd")
        && !cwd_val.is_null()
        && !cwd_val.is_string()
    {
        return Err("'cwd' in JSON input must be a string.".to_owned());
    }
    Ok(())
}

/// Validate input-source exclusivity and decode any inline `--json` / `--json-b64` payload.
pub(super) fn validate_inline_json_input(
    tool: CliCanonicalTool,
    opts: &ParsedCliOptions,
) -> Result<Option<Map<String, Value>>, String> {
    let explicit_json_sources = opts.explicit_json_sources();
    if explicit_json_sources > 1 {
        return Err(
            "Cannot combine '--json', '--file'/'--from-file', and '--stdin' (or '--json-b64')."
                .to_owned(),
        );
    }
    if explicit_json_sources > 0 && opts.has_shorthand_args() {
        return Err(
            "Cannot combine JSON input ('--json'/'--json-b64'/'--file'/'--from-file'/'--stdin') with positional arguments or shorthand query/outline/edit flags."
                .to_owned(),
        );
    }
    let map = if let Some(ref raw) = opts.json_raw {
        let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        Some(parse_json_payload(stripped, tool)?)
    } else if let Some(ref raw) = opts.json_b64_raw {
        Some(decode_json_base64_payload(raw, tool)?)
    } else {
        None
    };
    if let Some(ref m) = map {
        validate_json_cwd(m)?;
    }
    Ok(map)
}

/// Validate shorthand arguments and assemble the MCP tool payload (without inserting `cwd`).
#[optimize(size)]
pub(super) fn build_tool_payload(
    tool: CliCanonicalTool,
    invoked_as_pack: bool,
    opts: ParsedCliOptions,
    json_input: Option<Map<String, Value>>,
) -> Result<Map<String, Value>, String> {
    match tool {
        CliCanonicalTool::BatchSearch => build_batch_search_payload(opts, json_input),
        CliCanonicalTool::QuickOutline => build_quick_outline_payload(opts, json_input),
        CliCanonicalTool::ReadSlices => {
            build_read_slices_payload(invoked_as_pack, opts, json_input)
        }
        CliCanonicalTool::ApplyEdits => build_apply_edits_payload(opts, json_input),
        CliCanonicalTool::RunChecks => build_run_checks_payload(opts, json_input),
    }
}

fn build_batch_search_payload(
    opts: ParsedCliOptions,
    json_input: Option<Map<String, Value>>,
) -> Result<Map<String, Value>, String> {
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
            return Err(
                "'search' requires at least one query (--text/--regex/--symbol/--related/--bm25/--impact/--glob/--fuzzy/--git/--pattern, --json, --file, or JSON on stdin)."
                    .to_owned(),
            );
        }
        let mut map = Map::new();
        map.insert(
            "queries".to_owned(),
            Value::Array(queries.iter().map(CliSearchQuery::to_json).collect()),
        );
        map
    };
    if let Some(mc) = opts.max_chars {
        payload.insert("maxChars".to_owned(), json!(mc));
    }
    Ok(payload)
}

fn build_quick_outline_payload(
    opts: ParsedCliOptions,
    json_input: Option<Map<String, Value>>,
) -> Result<Map<String, Value>, String> {
    let mut payload = if let Some(map) = json_input {
        map
    } else {
        if opts.positionals.is_empty() {
            return Err(
                "'outline' requires one or more file paths (e.g. --cli outline src/a.ts src/b.ts) or JSON input."
                    .to_owned(),
            );
        }
        let mut map = Map::new();
        map.insert(
            "paths".to_owned(),
            Value::Array(opts.positionals.into_iter().map(Value::String).collect()),
        );
        map
    };
    if let Some(mode) = opts.outline_mode {
        payload.insert("mode".to_owned(), Value::String(mode.to_owned()));
    }
    if let Some(mc) = opts.max_chars {
        payload.insert("maxChars".to_owned(), json!(mc));
    }
    Ok(payload)
}

fn build_read_slices_payload(
    invoked_as_pack: bool,
    opts: ParsedCliOptions,
    json_input: Option<Map<String, Value>>,
) -> Result<Map<String, Value>, String> {
    let mut payload = if let Some(map) = json_input {
        map
    } else if invoked_as_pack || opts.pack_query.is_some() {
        if !opts.outline_files.is_empty() || !opts.symbol_specs.is_empty() {
            return Err("cannot combine '--pack' with '--outline' or '--symbol'.".to_owned());
        }
        if !invoked_as_pack && !opts.positionals.is_empty() {
            return Err(
                "cannot combine '--pack' with positional lineRanges/symbol arguments.".to_owned(),
            );
        }
        if invoked_as_pack && opts.pack_query.is_some() && !opts.positionals.is_empty() {
            return Err(
                "pass the pack query either positionally (--cli pack \"<query>\") or via --pack \"<query>\", not both."
                    .to_owned(),
            );
        }
        let raw_query = opts
            .pack_query
            .unwrap_or_else(|| opts.positionals.join(" "));
        if js_trim(&raw_query).is_empty() {
            return Err(
                "'pack' requires a non-empty query string (e.g. --cli pack \"invoice tax\" [--path src] [--max-chars 4000])."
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
                "'--path' on 'read_slices' requires '--pack <query>' (or '--cli pack').".to_owned(),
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
        if line_ranges.is_empty() && opts.outline_files.is_empty() && auto_symbols.is_empty() {
            return Err(
                "'slice' requires lineRanges specs (e.g. src/a.ts:1-60), symbol specs (e.g. src/a.ts::fn), --outline <file>, --symbol <path::sym>, --pack <query>, or JSON input."
                    .to_owned(),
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
    Ok(payload)
}

fn build_apply_edits_payload(
    opts: ParsedCliOptions,
    json_input: Option<Map<String, Value>>,
) -> Result<Map<String, Value>, String> {
    if !opts.inline_edits.is_empty()
        && let Some(first_pos) = opts.positionals.first()
    {
        return Err(format!(
            "Unexpected positional argument '{first_pos}' for 'edit'. Pass target file via '--path <file>'."
        ));
    }
    if json_input.is_none() && opts.inline_edits.is_empty() {
        return Err(
            "'edit' requires inline flags (--path <file> --old <target> --new <replacement>) or JSON input via --from-file <edits.json>, --json '<json>', --json-b64 <base64>, or --stdin (e.g. {\"edits\":[...],\"bestEffort\":true})."
                .to_owned(),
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
    Ok(payload)
}

fn build_run_checks_payload(
    opts: ParsedCliOptions,
    json_input: Option<Map<String, Value>>,
) -> Result<Map<String, Value>, String> {
    let mut payload = if let Some(map) = json_input {
        map
    } else {
        if opts.positionals.is_empty() {
            return Err(
                "'check' requires one or more shell command strings (e.g. --cli check \"npm run typecheck\" \"npm test\") or JSON input."
                    .to_owned(),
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
    Ok(payload)
}

use base64::Engine;
use serde_json::{Map, Value};

use crate::utils::symbol_shorthand::split_symbol_shorthand_spec;

use super::cli_parse::{
    AgyFastCliInvocation, extract_agy_fast_cli_invocation, maybe_parse_json_value,
};
use super::types::{
    B64_VALID_RE, CLI_CHECK_VALUE_FLAGS, CLI_EDIT_VALUE_FLAGS, CLI_OUTLINE_VALUE_FLAGS,
    CLI_SEARCH_QUERY_FLAGS, CLI_SEARCH_VALUE_FLAGS, CLI_SLICE_VALUE_FLAGS, LINE_RANGE_HEAD_RE,
    LINE_RANGE_TAIL_RE, RUN_CHECKS_BUILD_TEST_RE, TranscriptToolCall, get_call_args,
    get_command_string, re_is_match, unwrap_json_string,
};

fn count_line_range_spec_ops(spec: &str) -> u64 {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let Some(last_colon) = trimmed.rfind(':') else {
        return 1;
    };
    if last_colon == 0 {
        return 1;
    }
    let range_part = trimmed.get(last_colon + 1..).unwrap_or("").trim();
    if !re_is_match(&LINE_RANGE_HEAD_RE, range_part) {
        return 1;
    }
    let count = range_part
        .split(',')
        .filter(|p| !p.trim().is_empty())
        .count();
    u64::try_from(count).unwrap_or(1).max(1)
}

fn is_cli_symbol_shorthand(spec: &str) -> bool {
    let trimmed = spec.trim();
    trimmed.contains("::") || (trimmed.contains('#') && !re_is_match(&LINE_RANGE_TAIL_RE, trimmed))
}

fn count_symbol_spec_ops(spec: &str) -> u64 {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let Some(split) = split_symbol_shorthand_spec(trimmed) else {
        return 1;
    };
    let count = split
        .names_part
        .split(',')
        .filter(|p| !p.trim().is_empty())
        .count();
    u64::try_from(count).unwrap_or(1).max(1)
}

fn count_apply_edits_ops(inner: &Map<String, Value>, cli_verify: Option<&str>) -> u64 {
    let Some(eds_raw) = inner.get("edits") else {
        return 1;
    };
    let eds = maybe_parse_json_value(eds_raw);
    let mut edit_ops = 0u64;
    if let Value::Array(items) = eds {
        for item in &items {
            let Some(obj) = item.as_object() else {
                return 1;
            };
            let hunks_len = obj
                .get("hunks")
                .map(maybe_parse_json_value)
                .and_then(|h| h.as_array().map(Vec::len))
                .unwrap_or(0);
            edit_ops += u64::try_from(hunks_len).unwrap_or(1).max(1);
        }
    }
    if edit_ops == 0 {
        return 1;
    }
    let dry_run = inner
        .get("dryRun")
        .map(maybe_parse_json_value)
        .is_some_and(|v| v == Value::Bool(true));
    let verify_str = if let Some(cv) = cli_verify {
        cv.trim().to_string()
    } else {
        inner
            .get("verify")
            .map(maybe_parse_json_value)
            .map_or_else(String::new, |v| {
                unwrap_json_string(Some(&v)).trim().to_string()
            })
    };
    edit_ops + u64::from(!dry_run && !verify_str.is_empty())
}

fn count_read_slices_ops(inner: &Map<String, Value>) -> u64 {
    let mut ops = 0u64;
    if let Some(raw) = inner.get("outlines") {
        match maybe_parse_json_value(raw) {
            Value::Array(arr) => {
                for item in &arr {
                    if item.as_str().is_some_and(|s| !s.trim().is_empty()) {
                        ops += 1;
                    }
                }
            }
            Value::String(s) if !s.trim().is_empty() => ops += 1,
            _ => {}
        }
    }
    if let Some(raw) = inner.get("slices")
        && let Value::Array(arr) = maybe_parse_json_value(raw)
    {
        for item in &arr {
            if let Some(s) = item.as_str() {
                ops += count_line_range_spec_ops(s);
            } else if let Some(obj) = item.as_object() {
                let len = obj
                    .get("ranges")
                    .map(maybe_parse_json_value)
                    .and_then(|r| r.as_array().map(Vec::len))
                    .unwrap_or(0);
                ops += u64::try_from(len).unwrap_or(1).max(1);
            }
        }
    }
    if let Some(raw) = inner.get("lineRanges") {
        match maybe_parse_json_value(raw) {
            Value::Array(arr) => {
                for item in &arr {
                    if let Some(s) = item.as_str() {
                        ops += count_line_range_spec_ops(s);
                    }
                }
            }
            Value::String(s) if !s.trim().is_empty() => ops += count_line_range_spec_ops(&s),
            _ => {}
        }
    }
    if let Some(raw) = inner.get("symbols") {
        match maybe_parse_json_value(raw) {
            Value::Array(arr) => {
                for item in &arr {
                    if let Some(s) = item.as_str() {
                        ops += count_symbol_spec_ops(s);
                    } else if let Some(obj) = item.as_object() {
                        let add = match obj.get("names").map(maybe_parse_json_value) {
                            Some(Value::Array(names)) if !names.is_empty() => {
                                u64::try_from(names.len()).unwrap_or(1)
                            }
                            _ => 1,
                        };
                        ops += add;
                    }
                }
            }
            Value::String(s) if !s.trim().is_empty() => ops += count_symbol_spec_ops(&s),
            _ => {}
        }
    }
    ops.max(1)
}

pub(super) fn count_mcp_logical_ops(
    fast_tool: &str,
    inner: Option<&Map<String, Value>>,
    corrupted: bool,
) -> u64 {
    let (false, Some(map)) = (corrupted, inner) else {
        return 1;
    };
    match fast_tool {
        "batch_search" => map
            .get("queries")
            .map(maybe_parse_json_value)
            .and_then(|v| v.as_array().map(Vec::len))
            .map_or(1, |n| u64::try_from(n).unwrap_or(1).max(1)),
        "apply_edits" => count_apply_edits_ops(map, None),
        "quick_outline" => map
            .get("paths")
            .or_else(|| map.get("outlines"))
            .or_else(|| map.get("files"))
            .map(maybe_parse_json_value)
            .and_then(|v| v.as_array().map(Vec::len))
            .map_or(1, |n| u64::try_from(n).unwrap_or(1).max(1)),
        "read_slices" => count_read_slices_ops(map),
        "run_checks" => map
            .get("commands")
            .map(maybe_parse_json_value)
            .and_then(|v| v.as_array().map(Vec::len))
            .map_or(1, |n| u64::try_from(n).unwrap_or(1).max(1)),
        _ => 1,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RunChecksFullModeKind {
    BuildTest,
    ReadonlyInfo,
    Unknown,
}

#[derive(Clone, Copy)]
pub(super) struct RunChecksInspection {
    pub(super) is_full_mode: bool,
    pub(super) full_mode_kind: RunChecksFullModeKind,
    pub(super) is_single_command: bool,
    pub(super) command_count: Option<u64>,
}

fn extract_command_text_list(cmds: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for item in cmds {
        let unwrapped = if item.as_str().is_some_and(|s| s.trim().starts_with('{')) {
            maybe_parse_json_value(item)
        } else {
            item.clone()
        };
        if let Some(s) = unwrapped.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        } else if let Some(obj) = unwrapped.as_object()
            && let Some(cmd_val) = obj.get("command").map(maybe_parse_json_value)
        {
            let trimmed = unwrap_json_string(Some(&cmd_val)).trim().to_string();
            if !trimmed.is_empty() {
                out.push(trimmed);
            }
        }
    }
    out
}

fn classify_run_checks_full_mode(
    is_full_mode: bool,
    command_strings: &[String],
) -> RunChecksFullModeKind {
    if !is_full_mode || command_strings.is_empty() {
        return RunChecksFullModeKind::Unknown;
    }
    if command_strings
        .iter()
        .any(|cmd| re_is_match(&RUN_CHECKS_BUILD_TEST_RE, cmd))
    {
        RunChecksFullModeKind::BuildTest
    } else {
        RunChecksFullModeKind::ReadonlyInfo
    }
}

pub(super) fn inspect_mcp_run_checks(
    inner: Option<&Map<String, Value>>,
    corrupted: bool,
) -> RunChecksInspection {
    let Some(map) = inner else {
        return RunChecksInspection {
            is_full_mode: false,
            full_mode_kind: RunChecksFullModeKind::Unknown,
            is_single_command: false,
            command_count: None,
        };
    };
    let mode_str = map
        .get("outputMode")
        .map(maybe_parse_json_value)
        .map_or_else(String::new, |v| {
            unwrap_json_string(Some(&v)).trim().to_string()
        });
    let is_full_mode = mode_str == "full";
    if corrupted {
        return RunChecksInspection {
            is_full_mode,
            full_mode_kind: RunChecksFullModeKind::Unknown,
            is_single_command: false,
            command_count: None,
        };
    }
    if let Some(cmds_raw) = map.get("commands")
        && let Value::Array(cmds) = maybe_parse_json_value(cmds_raw)
        && !cmds.is_empty()
    {
        let strings = extract_command_text_list(&cmds);
        let count = u64::try_from(cmds.len()).unwrap_or(0);
        return RunChecksInspection {
            is_full_mode,
            full_mode_kind: classify_run_checks_full_mode(is_full_mode, &strings),
            is_single_command: count == 1,
            command_count: Some(count),
        };
    }
    RunChecksInspection {
        is_full_mode,
        full_mode_kind: RunChecksFullModeKind::Unknown,
        is_single_command: false,
        command_count: None,
    }
}

fn split_long_flag<'a>(raw: &'a str, value_flags: &[&str]) -> (&'a str, Option<&'a str>) {
    if raw.starts_with("--")
        && let Some((candidate, val)) = raw.split_once('=')
        && candidate.len() > 2
        && value_flags.contains(&candidate)
    {
        return (candidate, Some(val));
    }
    (raw, None)
}

fn parse_cli_json_input(json_raw: Option<&str>, json_b64_raw: Option<&str>) -> Option<Value> {
    if let Some(raw) = json_raw {
        let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        return serde_json::from_str::<Value>(stripped).ok();
    }
    if let Some(b64) = json_b64_raw {
        let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
        if cleaned.is_empty()
            || cleaned.len() % 4 == 1
            || !re_is_match(&B64_VALID_RE, &cleaned)
            || (cleaned.contains('=') && !cleaned.len().is_multiple_of(4))
        {
            return None;
        }
        let mut normalized = cleaned.replace('-', "+").replace('_', "/");
        while !normalized.len().is_multiple_of(4) {
            normalized.push('=');
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&normalized)
            .ok()?;
        let decoded = String::from_utf8(bytes).ok()?;
        let stripped = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
        return serde_json::from_str::<Value>(stripped).ok();
    }
    None
}

struct ScannedCliArgs<'a> {
    help_requested: bool,
    json_raw: Option<&'a str>,
    json_b64_raw: Option<&'a str>,
    flags: Vec<(&'a str, Option<&'a str>)>,
    positional: Vec<&'a str>,
}

fn scan_cli_args<'a>(args: &'a [String], value_flags: &[&str]) -> ScannedCliArgs<'a> {
    let mut out = ScannedCliArgs {
        help_requested: false,
        json_raw: None,
        json_b64_raw: None,
        flags: Vec::new(),
        positional: Vec::new(),
    };
    let mut after_dd = false;
    let mut i = 0usize;
    while i < args.len() {
        let raw = args.get(i).map_or("", String::as_str);
        if after_dd {
            out.positional.push(raw);
            i += 1;
            continue;
        }
        if raw == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if raw == "-h" || raw == "--help" {
            out.help_requested = true;
            return out;
        }
        let (flag, inline_val) = split_long_flag(raw, value_flags);
        let mut take_val = || {
            if let Some(v) = inline_val {
                Some(v)
            } else {
                i += 1;
                args.get(i).map(String::as_str)
            }
        };
        if flag == "--json" {
            out.json_raw = take_val();
        } else if flag == "--json-b64" {
            out.json_b64_raw = take_val();
        } else if value_flags.contains(&flag) {
            let val = take_val();
            out.flags.push((flag, val));
        } else if flag.starts_with('-') {
            out.flags.push((flag, None));
        } else {
            out.positional.push(raw);
        }
        i += 1;
    }
    out
}

pub(super) fn inspect_cli_run_checks(args: &[String]) -> RunChecksInspection {
    let scanned = scan_cli_args(args, CLI_CHECK_VALUE_FLAGS);
    if scanned.help_requested {
        return RunChecksInspection {
            is_full_mode: false,
            full_mode_kind: RunChecksFullModeKind::Unknown,
            is_single_command: false,
            command_count: None,
        };
    }

    let mut cli_output_mode: Option<&str> = None;
    for &(flag, val) in &scanned.flags {
        match flag {
            "--full" => cli_output_mode = Some("full"),
            "--compact" => cli_output_mode = Some("compact"),
            "--output-mode" => {
                if let Some(v) = val {
                    match v.trim().to_ascii_lowercase().as_str() {
                        "full" => cli_output_mode = Some("full"),
                        "compact" => cli_output_mode = Some("compact"),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let positional: Vec<String> = scanned
        .positional
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();

    let mut json_output_mode: Option<&str> = None;
    let mut json_cmd_count: Option<u64> = None;
    let mut json_cmd_strings: Vec<String> = Vec::new();
    if let Some(parsed) = parse_cli_json_input(scanned.json_raw, scanned.json_b64_raw) {
        match parsed {
            Value::Array(arr) if arr.iter().all(|c| c.is_string() || c.is_object()) => {
                json_cmd_count = Some(u64::try_from(arr.len()).unwrap_or(0));
                json_cmd_strings = extract_command_text_list(&arr);
            }
            Value::Object(obj) => {
                if let Some(mode_val) = obj.get("outputMode").map(maybe_parse_json_value) {
                    let s = unwrap_json_string(Some(&mode_val))
                        .trim()
                        .to_ascii_lowercase();
                    if s == "full" {
                        json_output_mode = Some("full");
                    } else if s == "compact" {
                        json_output_mode = Some("compact");
                    }
                }
                if let Some(cmds_raw) = obj.get("commands")
                    && let Value::Array(cmds) = maybe_parse_json_value(cmds_raw)
                    && cmds.iter().all(|c| c.is_string() || c.is_object())
                {
                    json_cmd_count = Some(u64::try_from(cmds.len()).unwrap_or(0));
                    json_cmd_strings = extract_command_text_list(&cmds);
                }
            }
            _ => {}
        }
    }

    let effective_mode = cli_output_mode.or(json_output_mode).unwrap_or("compact");
    let is_full_mode = effective_mode == "full";
    let (cmd_strings, cmd_count) = if let Some(cnt) = json_cmd_count {
        (&json_cmd_strings, Some(cnt))
    } else if !positional.is_empty() {
        (
            &positional,
            Some(u64::try_from(positional.len()).unwrap_or(0)),
        )
    } else {
        (&positional, None)
    };
    RunChecksInspection {
        is_full_mode,
        full_mode_kind: classify_run_checks_full_mode(is_full_mode, cmd_strings),
        is_single_command: cmd_count == Some(1),
        command_count: cmd_count,
    }
}

pub(super) fn count_cli_logical_ops(
    inv: &AgyFastCliInvocation,
    run_checks_info: Option<RunChecksInspection>,
) -> u64 {
    let args = &inv.args;
    match inv.tool {
        "run_checks" => {
            let info = run_checks_info.unwrap_or_else(|| inspect_cli_run_checks(args));
            info.command_count.filter(|&c| c > 0).unwrap_or(1)
        }
        "batch_search" => {
            let scanned = scan_cli_args(args, CLI_SEARCH_VALUE_FLAGS);
            if scanned.help_requested {
                return 1;
            }
            if let Some(parsed) = parse_cli_json_input(scanned.json_raw, scanned.json_b64_raw) {
                match parsed {
                    Value::Array(arr) if !arr.is_empty() && arr.iter().all(Value::is_object) => {
                        return u64::try_from(arr.len()).unwrap_or(1);
                    }
                    Value::Object(obj) => {
                        if let Some(qs_raw) = obj.get("queries")
                            && let Value::Array(qs) = maybe_parse_json_value(qs_raw)
                            && !qs.is_empty()
                            && qs.iter().all(Value::is_object)
                        {
                            return u64::try_from(qs.len()).unwrap_or(1);
                        }
                    }
                    _ => {}
                }
            }
            let flag_queries = scanned
                .flags
                .iter()
                .filter(|&&(f, _)| CLI_SEARCH_QUERY_FLAGS.contains(&f))
                .count();
            u64::try_from(flag_queries + scanned.positional.len())
                .unwrap_or(1)
                .max(1)
        }
        "quick_outline" => {
            let scanned = scan_cli_args(args, CLI_OUTLINE_VALUE_FLAGS);
            if scanned.help_requested {
                return 1;
            }
            if let Some(parsed) = parse_cli_json_input(scanned.json_raw, scanned.json_b64_raw) {
                match parsed {
                    Value::Array(arr) if !arr.is_empty() && arr.iter().all(Value::is_string) => {
                        return u64::try_from(arr.len()).unwrap_or(1);
                    }
                    Value::Object(obj) => {
                        let ps_raw = obj
                            .get("paths")
                            .or_else(|| obj.get("outlines"))
                            .or_else(|| obj.get("files"));
                        if let Some(raw) = ps_raw
                            && let Value::Array(ps) = maybe_parse_json_value(raw)
                            && !ps.is_empty()
                            && ps.iter().all(Value::is_string)
                        {
                            return u64::try_from(ps.len()).unwrap_or(1);
                        }
                    }
                    _ => {}
                }
            }
            u64::try_from(scanned.positional.len()).unwrap_or(1).max(1)
        }
        "read_slices" => {
            let scanned = scan_cli_args(args, CLI_SLICE_VALUE_FLAGS);
            if scanned.help_requested {
                return 1;
            }
            if let Some(parsed) = parse_cli_json_input(scanned.json_raw, scanned.json_b64_raw) {
                match parsed {
                    Value::Array(arr) if !arr.is_empty() => {
                        let mut m = Map::new();
                        let key = if arr.iter().all(Value::is_string) {
                            "lineRanges"
                        } else {
                            "slices"
                        };
                        m.insert(key.to_string(), Value::Array(arr));
                        return count_read_slices_ops(&m);
                    }
                    Value::Object(obj) => return count_read_slices_ops(&obj),
                    _ => {}
                }
            }
            if inv.invoked_as_pack || scanned.flags.iter().any(|(flag, _)| *flag == "--pack") {
                return 1;
            }
            let mut ops = 0u64;
            for &(flag, val) in &scanned.flags {
                if flag == "--outline" || flag == "-o" {
                    ops += 1;
                } else if flag == "--symbol" || flag == "-s" {
                    ops += val.map_or(1, count_symbol_spec_ops);
                }
            }
            for raw in scanned.positional {
                ops += if is_cli_symbol_shorthand(raw) {
                    count_symbol_spec_ops(raw)
                } else {
                    count_line_range_spec_ops(raw)
                };
            }
            ops.max(1)
        }
        "apply_edits" => {
            let scanned = scan_cli_args(args, CLI_EDIT_VALUE_FLAGS);
            if scanned.help_requested {
                return 1;
            }
            let mut cli_verify: Option<&str> = None;
            let mut cli_dry_run = false;
            let mut inline_hunks = 0u64;
            for &(flag, val) in &scanned.flags {
                match flag {
                    "--old" => inline_hunks += 1,
                    "--verify" => cli_verify = val,
                    "--dry-run" => cli_dry_run = true,
                    _ => {}
                }
            }
            if let Some(parsed) = parse_cli_json_input(scanned.json_raw, scanned.json_b64_raw) {
                match parsed {
                    Value::Array(arr) => {
                        let mut m = Map::new();
                        m.insert("edits".to_string(), Value::Array(arr));
                        if cli_dry_run {
                            m.insert("dryRun".to_string(), Value::Bool(true));
                        }
                        return count_apply_edits_ops(&m, cli_verify);
                    }
                    Value::Object(mut obj) => {
                        if cli_dry_run {
                            obj.insert("dryRun".to_string(), Value::Bool(true));
                        }
                        return count_apply_edits_ops(&obj, cli_verify);
                    }
                    _ => {}
                }
            }
            let has_verify = !cli_dry_run && cli_verify.is_some_and(|v| !v.trim().is_empty());
            inline_hunks.max(1) + u64::from(has_verify)
        }
        _ => 1,
    }
}

pub(super) fn get_canonical_tool_name(call: &TranscriptToolCall) -> String {
    let name = call.name.as_deref().unwrap_or("");
    if name == "run_command" {
        let args = get_call_args(call);
        if let Some(inv) = extract_agy_fast_cli_invocation(&get_command_string(args.as_ref())) {
            return format!("agy-fast-cli:{}", inv.tool);
        }
        return name.to_string();
    }
    if name != "call_mcp_tool" {
        return name.to_string();
    }
    let call_args = get_call_args(call);
    let server_name = unwrap_json_string(call_args.as_ref().and_then(|m| {
        m.get("ServerName")
            .or_else(|| m.get("serverName"))
            .or_else(|| m.get("server_name"))
    }));
    let tool_name = unwrap_json_string(call_args.as_ref().and_then(|m| {
        m.get("ToolName")
            .or_else(|| m.get("toolName"))
            .or_else(|| m.get("tool_name"))
    }));
    if !tool_name.is_empty() {
        return if server_name.is_empty() {
            format!("call_mcp_tool:{tool_name}")
        } else {
            format!("call_mcp_tool:{server_name}/{tool_name}")
        };
    }
    name.to_string()
}

pub(super) fn has_corrupted_agy_fast_args(
    inner: Option<&Map<String, Value>>,
    fast_tool: &str,
) -> bool {
    let Some(inner) = inner else {
        return false;
    };
    match fast_tool {
        "apply_edits" => {
            let Some(raw) = inner.get("edits") else {
                return false;
            };
            match maybe_parse_json_value(raw) {
                Value::Bool(_) | Value::Null => true,
                Value::Array(eds) => {
                    if eds.is_empty() {
                        return true;
                    }
                    eds.iter().any(|e| {
                        let Some(obj) = e.as_object() else {
                            return true;
                        };
                        if let Some(h_raw) = obj.get("hunks") {
                            let Value::Array(hunks) = maybe_parse_json_value(h_raw) else {
                                return true;
                            };
                            if hunks.iter().any(|h| !h.is_object()) {
                                return true;
                            }
                        }
                        false
                    })
                }
                _ => false,
            }
        }
        "batch_search" => {
            let Some(raw) = inner.get("queries") else {
                return false;
            };
            match maybe_parse_json_value(raw) {
                Value::Bool(_) | Value::Null => true,
                Value::Array(qs) => qs.is_empty() || qs.iter().any(|q| !q.is_object()),
                _ => false,
            }
        }
        "read_slices" => {
            if let Some(raw) = inner.get("outlines") {
                match maybe_parse_json_value(raw) {
                    Value::Bool(_) | Value::Null => return true,
                    Value::Array(arr) if arr.iter().any(|p| !p.is_string()) => return true,
                    _ => {}
                }
            }
            if let Some(raw) = inner.get("lineRanges") {
                match maybe_parse_json_value(raw) {
                    Value::Bool(_) | Value::Null => return true,
                    Value::Array(arr)
                        if arr
                            .iter()
                            .any(|lr| lr.as_str().is_none_or(|s| s.trim().is_empty())) =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
            if let Some(raw) = inner.get("slices") {
                match maybe_parse_json_value(raw) {
                    Value::Bool(_) | Value::Null => return true,
                    Value::Array(arr) => {
                        return arr.iter().any(|s| {
                            if let Some(st) = s.as_str() {
                                return st.trim().is_empty();
                            }
                            let Some(obj) = s.as_object() else {
                                return true;
                            };
                            if let Some(r_raw) = obj.get("ranges") {
                                let Value::Array(ranges) = maybe_parse_json_value(r_raw) else {
                                    return true;
                                };
                                if ranges
                                    .iter()
                                    .any(|r| matches!(r, Value::Bool(_) | Value::Null))
                                {
                                    return true;
                                }
                            }
                            false
                        });
                    }
                    _ => {}
                }
            }
            false
        }
        "quick_outline" => {
            let raw = inner
                .get("paths")
                .or_else(|| inner.get("outlines"))
                .or_else(|| inner.get("files"));
            let Some(r) = raw else {
                return false;
            };
            match maybe_parse_json_value(r) {
                Value::Bool(_) | Value::Null => true,
                Value::Array(ps) => ps.iter().any(|p| !p.is_string()),
                _ => false,
            }
        }
        "run_checks" => {
            let Some(raw) = inner.get("commands") else {
                return false;
            };
            match maybe_parse_json_value(raw) {
                Value::Bool(_) | Value::Null => true,
                Value::Array(cmds) => {
                    cmds.is_empty() || cmds.iter().any(|c| !c.is_string() && !c.is_object())
                }
                _ => false,
            }
        }
        _ => false,
    }
}

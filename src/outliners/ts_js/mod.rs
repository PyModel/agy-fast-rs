//! TypeScript and JavaScript symbol outliner (`src/tools/outliners/ts-js.ts`).

mod callable;
mod expr;

use std::sync::LazyLock;

use regex::Regex;

use crate::outliners::brace_scanner::{
    find_brace_block_end, find_brace_block_end_from, scan_braces_on_line,
};
use crate::outliners::types::{BraceLang, ScanState, SymbolEntry};
use crate::utils::utf16::{is_js_whitespace, js_trim, slice_safe_chars};

use callable::{
    class_method_has_body, classify_rhs_assignment, find_arrow_body_end, match_arrow_expr_rhs,
};
use expr::{
    find_assign_eq_from, find_const_assign_eq, find_js_balanced_expr_end, find_paren_call_end,
    find_type_alias_end, find_type_alias_equals_pos, is_control_keyword, match_wrapper_call_end,
    skip_balanced_type_params, skip_ws_from,
};

static TYPE_HEADER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:export\s+)?(?:declare\s+)?type\s+([A-Za-z_$][A-Za-z0-9_$]*)").ok()
});
static TYPE_CONT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[ \t]+(?:[|&?:]|[A-Za-z0-9_]+\s*\?*:|\})").ok());
static CONST_ASSIGN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)(?-u:\b)").ok()
});
static CJS_MODULE_EXPORTS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^module\.exports\s*=(?:[^=>]|$)").ok());
static CJS_NAMED_EXPORT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:module\.)?exports\.([A-Za-z_$][A-Za-z0-9_$]*)\s*=(?:[^=>]|$)").ok()
});
static NAMESPACE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:export\s+)?(?:declare\s+)?namespace\s+([A-Za-z_$][A-Za-z0-9_$.]*)").ok()
});
static DECLARE_MODULE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"^(?:export\s+)?(?:declare\s+)?module\s+(?:['"]([^'"]+)['"]|([A-Za-z_$][A-Za-z0-9_$.]*))"#,
    )
    .ok()
});
static TS_COMPONENT_WRAPPER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:(?:React\s*\.\s*)?(?:memo|forwardRef|lazy)|defineComponent|defineAsyncComponent|observer)(?-u:\b)",
    )
    .ok()
});
static TS_STATE_CONFIG_WRAPPER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:(?:React\s*\.\s*)?createContext|defineStore|createStore|defineConfig|createSlice|createAsyncThunk)(?-u:\b)",
    )
    .ok()
});
static CLASS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:export\s+(?:default\s+)?)?(?:declare\s+)?(?:abstract\s+)?class\s+([A-Za-z_$][A-Za-z0-9_$]*)",
    )
    .ok()
});
static INTERFACE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:export\s+)?(?:declare\s+)?interface\s+([A-Za-z_$][A-Za-z0-9_$]*)").ok()
});
static ENUM_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:export\s+)?(?:declare\s+)?(?:const\s+)?enum\s+([A-Za-z_$][A-Za-z0-9_$]*)").ok()
});
static FUNC_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:export\s+(?:default\s+)?)?(?:declare\s+)?(?:async\s+)?function\*?\s+([A-Za-z_$][A-Za-z0-9_$]*)",
    )
    .ok()
});
static CLASS_MEMBER_START_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^([ \t]{1,6})(?:(?:public|private|protected|static|readonly|override|abstract|async|get|set)\s+)*(\*\s*)?(#?[A-Za-z_$][A-Za-z0-9_$]*|\[[^\]\r\n]+\])",
    )
    .ok()
});
static ROUTE_REGISTER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"^[ \t]{0,6}(?:app|router|server|fastify)\.(get|post|put|patch|delete|all|route)\s*(?:<[^>]*>)?\s*\(\s*['"`]([^'"`]+)['"`]"#,
    )
    .ok()
});
static TEST_SUITE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"^(?:describe|suite)(?:\.(?:only|skip))?\s*\(\s*['"`]([^'"`]+)['"`]"#).ok()
});
static TEST_CASE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"^[ \t]{0,4}(?:it|test)(?:\.(?:only|skip))?\s*\(\s*['"`]([^'"`]+)['"`]"#).ok()
});
// Lookahead `/^\*\s+(?![#A-Za-z_$][\w$]*\s*(?:<|\())/` split into positive + negative check.
static JSDOC_STAR_SPACE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^\*\s+").ok());
static JSDOC_STAR_GEN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\*\s+(?:[#A-Za-z_$][A-Za-z0-9_$]*|\[[^\]\r\n]+\])\s*(?:<|\()").ok()
});
static EXPORT_DEFAULT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^export\s+default\s+").ok());
static DEFAULT_FUNC_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:async\s+)?function\*?\s*(?:[A-Za-z_$][A-Za-z0-9_$]*\s*)?(?:<|\()").ok()
});
static DEFAULT_CLASS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:abstract\s+)?class(?-u:\b)").ok());
static ANY_CALL_WRAP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z_$][A-Za-z0-9_$.]*)").ok());

/// Extract TypeScript/JavaScript classes, interfaces, enums, types, namespaces,
/// modules, functions, arrows, CJS exports, component/state wrappers, default
/// exports, class methods, routes, and tests.
pub fn extract_ts_js_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols = Vec::new();
    let patterns: [(&LazyLock<Option<Regex>>, &str); 4] = [
        (&CLASS_RE, "class"),
        (&INTERFACE_RE, "interface"),
        (&ENUM_RE, "enum"),
        (&FUNC_RE, "function"),
    ];

    let mut current_class_end: Option<usize> = None;
    let mut current_class_indent: Option<usize> = None;
    let mut current_class_last_method_end: usize = 0;
    let mut current_fn_end: Option<usize> = None;
    let mut current_suite_end: Option<usize> = None;
    let mut comment_state = ScanState::default();

    for (i, line) in lines.iter().enumerate() {
        let was_in_comment = comment_state.in_block_comment;
        let was_in_backtick = comment_state.in_backtick;
        scan_braces_on_line(line, &mut comment_state, BraceLang::Js, false, false);
        if was_in_comment || was_in_backtick {
            continue;
        }

        let trimmed = js_trim(line);
        // Skip blank lines, comments, and orphan JSDoc `* ` / `*/` lines without
        // dropping bare generator class methods like `*items() { yield 1; }` or `* items() {`.
        let is_jsdoc_star = JSDOC_STAR_SPACE_RE
            .as_ref()
            .is_some_and(|re| re.is_match(trimmed))
            && !JSDOC_STAR_GEN_RE
                .as_ref()
                .is_some_and(|re| re.is_match(trimmed));
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with("/*")
            || trimmed == "*"
            || trimmed.starts_with("*/")
            || is_jsdoc_star
        {
            continue;
        }

        let mut matched_top = false;
        if !line.starts_with(' ') && !line.starts_with('\t') {
            for &(re_cell, kind) in &patterns {
                if let Some(m) = re_cell.as_ref().and_then(|re| re.captures(line))
                    && let Some(name_m) = m.get(1)
                {
                    let end_line = find_brace_block_end(lines, i, BraceLang::Js);
                    symbols.push(SymbolEntry {
                        kind: kind.to_owned(),
                        name: name_m.as_str().to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    if kind == "class" {
                        current_class_end = Some(end_line);
                        current_class_indent = None;
                        current_class_last_method_end = 0;
                    } else if kind == "function" && end_line.saturating_sub(i + 1) >= 40 {
                        current_fn_end = Some(end_line);
                    }
                    matched_top = true;
                    break;
                }
            }

            // `export namespace Auth {}` / `declare namespace Foo {}`
            if !matched_top
                && let Some(mn) = NAMESPACE_RE.as_ref().and_then(|re| re.captures(line))
                && let Some(name_m) = mn.get(1)
            {
                let end_line = find_brace_block_end(lines, i, BraceLang::Js);
                symbols.push(SymbolEntry {
                    kind: "namespace".to_owned(),
                    name: name_m.as_str().to_owned(),
                    start_line: i + 1,
                    end_line,
                    depth: 0,
                    detail: None,
                });
                matched_top = true;
            }

            // `declare module "..." {}` / `module Foo {}`
            if !matched_top
                && let Some(mm) = DECLARE_MODULE_RE.as_ref().and_then(|re| re.captures(line))
                && let Some(name_m) = mm.get(1).or_else(|| mm.get(2))
            {
                let end_line = find_brace_block_end(lines, i, BraceLang::Js);
                symbols.push(SymbolEntry {
                    kind: "module".to_owned(),
                    name: name_m.as_str().to_owned(),
                    start_line: i + 1,
                    end_line,
                    depth: 0,
                    detail: None,
                });
                matched_top = true;
            }

            if !matched_top
                && let Some(mtp) = TYPE_HEADER_RE.as_ref().and_then(|re| re.captures(line))
                && let Some(name_m) = mtp.get(1)
                && find_type_alias_equals_pos(lines, i).is_some()
            {
                let end_line = find_type_alias_end(lines, i);
                symbols.push(SymbolEntry {
                    kind: "type".to_owned(),
                    name: name_m.as_str().to_owned(),
                    start_line: i + 1,
                    end_line,
                    depth: 0,
                    detail: None,
                });
                matched_top = true;
            }

            // `const`/`let`/`var` assignments: functions, generic/typed arrows, multiline arrows,
            // and component/state wrappers — all routed through `find_const_assign_eq`.
            if !matched_top && let Some((assign_name, eq_col)) = find_const_assign_eq(line) {
                let mut rhs_line_idx = i;
                let mut rhs_col = skip_ws_from(line, eq_col + 1);
                if rhs_col >= line.len()
                    && let Some(next_l) = lines.get(i + 1)
                {
                    rhs_line_idx = i + 1;
                    rhs_col = skip_ws_from(next_l, 0);
                }
                if let Some((kind, end_line)) =
                    classify_rhs_assignment(lines, rhs_line_idx, rhs_col, false)
                {
                    symbols.push(SymbolEntry {
                        kind: kind.to_owned(),
                        name: assign_name,
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    if kind == "class" {
                        current_class_end = Some(end_line);
                        current_class_indent = None;
                        current_class_last_method_end = 0;
                    } else if end_line.saturating_sub(i + 1) >= 40 {
                        current_fn_end = Some(end_line);
                    }
                    matched_top = true;
                }
            }

            // CommonJS: `module.exports = ...`
            if !matched_top
                && let Some(me) = CJS_MODULE_EXPORTS_RE.as_ref().and_then(|re| re.find(line))
                && let Some(eq_col) = line.get(..me.end()).and_then(|s| s.rfind('='))
            {
                let mut rhs_line_idx = i;
                let mut rhs_col = skip_ws_from(line, eq_col + 1);
                if rhs_col >= line.len()
                    && let Some(next_l) = lines.get(i + 1)
                {
                    rhs_line_idx = i + 1;
                    rhs_col = skip_ws_from(next_l, 0);
                }
                if let Some((kind, end_line)) =
                    classify_rhs_assignment(lines, rhs_line_idx, rhs_col, true)
                {
                    symbols.push(SymbolEntry {
                        kind: kind.to_owned(),
                        name: "module.exports".to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    if kind == "class" {
                        current_class_end = Some(end_line);
                        current_class_indent = None;
                        current_class_last_method_end = 0;
                    }
                    matched_top = true;
                }
            }

            // CommonJS: `exports.foo = ...` / `module.exports.foo = ...`
            if !matched_top
                && let Some(ne) = CJS_NAMED_EXPORT_RE
                    .as_ref()
                    .and_then(|re| re.captures(line))
                && let (Some(full), Some(name_m)) = (ne.get(0), ne.get(1))
                && let Some(eq_col) = line.get(..full.end()).and_then(|s| s.rfind('='))
            {
                let mut rhs_line_idx = i;
                let mut rhs_col = skip_ws_from(line, eq_col + 1);
                if rhs_col >= line.len()
                    && let Some(next_l) = lines.get(i + 1)
                {
                    rhs_line_idx = i + 1;
                    rhs_col = skip_ws_from(next_l, 0);
                }
                if let Some((kind, end_line)) =
                    classify_rhs_assignment(lines, rhs_line_idx, rhs_col, true)
                {
                    symbols.push(SymbolEntry {
                        kind: kind.to_owned(),
                        name: name_m.as_str().to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    if kind == "class" {
                        current_class_end = Some(end_line);
                        current_class_indent = None;
                        current_class_last_method_end = 0;
                    }
                    matched_top = true;
                }
            }

            if !matched_top
                && let Some(prefix_match) = EXPORT_DEFAULT_RE.as_ref().and_then(|re| re.find(line))
            {
                let rest_col = prefix_match.end();
                let rest = line.get(rest_col..).unwrap_or("");
                if DEFAULT_FUNC_RE.as_ref().is_some_and(|re| re.is_match(rest)) {
                    let end_line = find_brace_block_end(lines, i, BraceLang::Js);
                    symbols.push(SymbolEntry {
                        kind: "function".to_owned(),
                        name: "default".to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    matched_top = true;
                } else if DEFAULT_CLASS_RE
                    .as_ref()
                    .is_some_and(|re| re.is_match(rest))
                {
                    let end_line = find_brace_block_end(lines, i, BraceLang::Js);
                    symbols.push(SymbolEntry {
                        kind: "class".to_owned(),
                        name: "default".to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    current_class_end = Some(end_line);
                    current_class_indent = None;
                    current_class_last_method_end = 0;
                    matched_top = true;
                } else if let Some((arrow_line, after_arrow_col)) =
                    match_arrow_expr_rhs(lines, i, rest_col, 14)
                {
                    let end_line = find_arrow_body_end(lines, arrow_line, after_arrow_col);
                    symbols.push(SymbolEntry {
                        kind: "function".to_owned(),
                        name: "default".to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    matched_top = true;
                } else if rest.starts_with('{') || rest.starts_with('[') {
                    let end_line = find_js_balanced_expr_end(lines, i, rest_col);
                    symbols.push(SymbolEntry {
                        kind: "export".to_owned(),
                        name: "default".to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    matched_top = true;
                } else if let Some(comp_wrap) = TS_COMPONENT_WRAPPER_RE
                    .as_ref()
                    .and_then(|re| re.find(rest))
                {
                    if let Some(end_line) =
                        match_wrapper_call_end(lines, i, rest_col + comp_wrap.end())
                    {
                        symbols.push(SymbolEntry {
                            kind: "component".to_owned(),
                            name: "default".to_owned(),
                            start_line: i + 1,
                            end_line,
                            depth: 0,
                            detail: None,
                        });
                        matched_top = true;
                    }
                } else if let Some(any_call_wrap) =
                    ANY_CALL_WRAP_RE.as_ref().and_then(|re| re.captures(rest))
                    && let Some(full) = any_call_wrap.get(0)
                    && let Some(end_line) = match_wrapper_call_end(lines, i, rest_col + full.end())
                {
                    symbols.push(SymbolEntry {
                        kind: "export".to_owned(),
                        name: "default".to_owned(),
                        start_line: i + 1,
                        end_line,
                        depth: 0,
                        detail: None,
                    });
                    matched_top = true;
                }
            }

            // Top-level route registrations (`app.get('/health', ...)`, `router.post(...)`)
            if !matched_top
                && let Some(mr) = ROUTE_REGISTER_RE.as_ref().and_then(|re| re.captures(line))
                && let (Some(verb_m), Some(path_m)) = (mr.get(1), mr.get(2))
            {
                let end_line = find_paren_call_end(lines, i);
                symbols.push(SymbolEntry {
                    kind: "route".to_owned(),
                    name: format!(
                        "{} {}",
                        verb_m.as_str().to_ascii_uppercase(),
                        path_m.as_str()
                    ),
                    start_line: i + 1,
                    end_line,
                    depth: 0,
                    detail: None,
                });
                matched_top = true;
            }

            if !matched_top
                && let Some(ms) = TEST_SUITE_RE.as_ref().and_then(|re| re.captures(line))
                && let Some(name_m) = ms.get(1)
            {
                let end_line = find_paren_call_end(lines, i);
                symbols.push(SymbolEntry {
                    kind: "suite".to_owned(),
                    name: slice_safe_chars(name_m.as_str(), 64).to_owned(),
                    start_line: i + 1,
                    end_line,
                    depth: 0,
                    detail: None,
                });
                current_suite_end = Some(end_line);
                matched_top = true;
            }
        }

        if matched_top {
            continue;
        }

        if current_class_end.is_some_and(|end| i < end) {
            if i < current_class_last_method_end {
                continue;
            }
            if let Some(mm) = CLASS_MEMBER_START_RE
                .as_ref()
                .and_then(|re| re.captures(line))
                && let (Some(full), Some(indent_m), Some(member_m)) =
                    (mm.get(0), mm.get(1), mm.get(3))
            {
                let member_name = member_m.as_str();
                if !is_control_keyword(member_name) {
                    let indent_width: usize = indent_m
                        .as_str()
                        .bytes()
                        .map(|b| if b == b'\t' { 2 } else { 1 })
                        .sum();
                    let after_gen = skip_balanced_type_params(lines, i, full.end(), 4);
                    let tail_on_line = after_gen
                        .and_then(|(ln, col)| {
                            let target = if ln == i {
                                line.as_str()
                            } else {
                                lines.get(ln).map_or("", String::as_str)
                            };
                            target.get(col..)
                        })
                        .unwrap_or("")
                        .trim_start_matches(is_js_whitespace);
                    let is_method_call_sig = tail_on_line.starts_with('(');
                    let arrow_prop_rhs = if mm.get(2).is_none() && !is_method_call_sig {
                        find_assign_eq_from(line, full.end()).and_then(|eq_col| {
                            let mut r_line = i;
                            let mut r_col = skip_ws_from(line, eq_col + 1);
                            if r_col >= line.len()
                                && let Some(nl) = lines.get(i + 1)
                            {
                                r_line = i + 1;
                                r_col = skip_ws_from(nl, 0);
                            }
                            match_arrow_expr_rhs(lines, r_line, r_col, 10)
                        })
                    } else {
                        None
                    };

                    if is_method_call_sig || arrow_prop_rhs.is_some() {
                        let expected_indent = *current_class_indent.get_or_insert(indent_width);
                        if indent_width == expected_indent {
                            if let Some((arrow_line, after_arrow_col)) = arrow_prop_rhs {
                                let end_line =
                                    find_arrow_body_end(lines, arrow_line, after_arrow_col);
                                symbols.push(SymbolEntry {
                                    kind: "method".to_owned(),
                                    name: member_name.to_owned(),
                                    start_line: i + 1,
                                    end_line,
                                    depth: 1,
                                    detail: None,
                                });
                                current_class_last_method_end = end_line;
                            } else {
                                let (probe_line, probe_col) = after_gen.unwrap_or((i, 0));
                                if let Some((body_line, body_col)) =
                                    class_method_has_body(lines, probe_line, probe_col, 10)
                                {
                                    let end_line = find_brace_block_end_from(
                                        lines,
                                        body_line,
                                        body_col,
                                        BraceLang::Js,
                                    );
                                    symbols.push(SymbolEntry {
                                        kind: "method".to_owned(),
                                        name: member_name.to_owned(),
                                        start_line: i + 1,
                                        end_line,
                                        depth: 1,
                                        detail: None,
                                    });
                                    current_class_last_method_end = end_line;
                                }
                            }
                        }
                    }
                }
            }
        } else if current_fn_end.is_some_and(|end| i < end) {
            if let Some(mr) = ROUTE_REGISTER_RE.as_ref().and_then(|re| re.captures(line))
                && let (Some(verb_m), Some(path_m)) = (mr.get(1), mr.get(2))
            {
                let end_line = find_paren_call_end(lines, i);
                symbols.push(SymbolEntry {
                    kind: "route".to_owned(),
                    name: format!(
                        "{} {}",
                        verb_m.as_str().to_ascii_uppercase(),
                        path_m.as_str()
                    ),
                    start_line: i + 1,
                    end_line,
                    depth: 1,
                    detail: None,
                });
            }
        } else if let Some(mt) = TEST_CASE_RE.as_ref().and_then(|re| re.captures(line))
            && let Some(name_m) = mt.get(1)
        {
            let end_line = find_paren_call_end(lines, i);
            symbols.push(SymbolEntry {
                kind: "test".to_owned(),
                name: slice_safe_chars(name_m.as_str(), 64).to_owned(),
                start_line: i + 1,
                end_line,
                depth: usize::from(current_suite_end.is_some_and(|end| i < end)),
                detail: None,
            });
        }
    }

    symbols
}

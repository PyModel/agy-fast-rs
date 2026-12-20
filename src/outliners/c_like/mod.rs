//! C-like language symbol outliner: C/C++, C#, Java, Kotlin, Swift
//! (port of `src/tools/outliners/c-like.ts`).

mod headers;
mod scan;

use std::sync::LazyLock;

use regex::Regex;

use crate::outliners::types::SymbolEntry;
use crate::utils::utf16::js_trim;

use headers::{
    find_c_like_kw_func_end, match_c_like_callable_header, match_c_like_kw_func_header,
    strip_inline_template_prefix, strip_leading_c_like_attributes,
};
use scan::{
    CLikeScanState, find_c_like_block_end, find_c_like_callable_body_end, scan_c_like_line,
};

/// Dialect for C-like symbol extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CLikeDialect {
    CSharp,
    Java,
    Kotlin,
    Swift,
    CCpp,
}

static TEMPLATE_PREFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[\s\u{feff}]*template[\s\u{feff}]*<").ok());
static MOD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"^([A-Za-z_](?-u:\w)*)(?-u:\b)[\s\u{feff}]*(?:"C"[\s\u{feff}]*)?"#).ok()
});
static KW_FUNC_PREFIX_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^[\s\u{feff}]*(?:(?:public|private|protected|internal|fileprivate|open|static|final|override|virtual|inline|noinline|crossinline|tailrec|operator|infix|external|actual|expect|abstract|async|suspend|mutating|nonmutating|nonisolated)[\s\u{feff}]+)*(?:fun|func)[\s\u{feff}]+",
    )
    .ok()
});
static SIG_CONT_KW_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:where|throws|rethrows|async)(?-u:\b)").ok());
static TRAILING_WHERE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)where$").ok());
static NAMESPACE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^[\s\u{feff}]*(?:inline[\s\u{feff}]+)?namespace[\s\u{feff}]+([A-Za-z_](?:(?-u:\w)|[:.])*)[\s\u{feff}]*(\{|;|$)").ok()
});
static TYPEDEF_BLOCK_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^[\s\u{feff}]*typedef[\s\u{feff}]+(struct|enum|union)(?:[\s\u{feff}]+([A-Za-z_](?-u:\w)*))?[\s\u{feff}]*\{").ok()
});
static TYPEDEF_ALIAS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\}[\s\u{feff}]*([A-Za-z_](?-u:\w)*)[\s\u{feff}]*;").ok());
static TYPE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^[\s\u{feff}]*(?:(?:public|private|protected|internal|file|fileprivate|static|final|abstract|sealed|data|open|export|partial|readonly|unsafe|ref|actor)[\s\u{feff}]+)*(?:(record)[\s\u{feff}]+(?:class[\s\u{feff}]+|struct[\s\u{feff}]+)?([A-Za-z_](?-u:\w)*)|(enum)[\s\u{feff}]+(?:class[\s\u{feff}]+|struct[\s\u{feff}]+)?([A-Za-z_](?-u:\w)*)|(class|interface|struct|protocol)[\s\u{feff}]+([A-Za-z_](?-u:\w)*))",
    )
    .ok()
});
static BARE_FORWARD_DECL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^[\s\u{feff}]*(?:class|struct)[\s\u{feff}]+[A-Za-z_](?-u:\w)*[\s\u{feff}]*;").ok()
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerKind {
    Namespace,
    Type,
}

struct ActiveContainer {
    kind: ContainerKind,
    name: String,
    end_line: usize,
}

/// Extract structural symbols from C/C++, C#, Java, Kotlin, or Swift source lines.
pub fn extract_c_like_symbols(lines: &[String], dialect: CLikeDialect) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut state = CLikeScanState::default();
    let mut active_containers: Vec<ActiveContainer> = Vec::new();
    let mut body_end_line: Option<usize> = None;
    let mut pending_template_start_line: Option<usize> = None;
    let mut template_angle_depth = 0usize;

    for (i, line_str) in lines.iter().enumerate() {
        let ln = i + 1;
        while active_containers
            .last()
            .is_some_and(|top| ln > top.end_line)
        {
            active_containers.pop();
        }

        let was_in_special = state.in_block_comment
            || state.raw_string_delim.is_some()
            || state.in_verbatim_string
            || state.in_preprocessor_cont;
        let scan = scan_c_like_line(line_str, &mut state);

        if was_in_special || scan.is_preprocessor {
            continue;
        }
        let raw_code = scan.code.as_str();
        let trimmed = js_trim(raw_code);
        if trimmed.is_empty() {
            continue;
        }

        // Multi-line `template <...>` parameter list continuation
        if template_angle_depth > 0 {
            let raw_bytes = raw_code.as_bytes();
            for (c, &b) in raw_bytes.iter().enumerate() {
                if b == b'<' {
                    template_angle_depth += 1;
                } else if b == b'>' {
                    template_angle_depth = template_angle_depth.saturating_sub(1);
                    if template_angle_depth == 0
                        && js_trim(raw_code.get(c + 1..).unwrap_or("")).is_empty()
                    {
                        break;
                    }
                }
            }
            if template_angle_depth > 0 || trimmed.ends_with('>') {
                continue;
            }
        }

        if body_end_line.is_some_and(|end| ln <= end) {
            continue;
        }
        if active_containers
            .last()
            .is_some_and(|top| ln == top.end_line)
            && trimmed.starts_with('}')
        {
            continue;
        }

        let mut code = raw_code;
        let mut code_offset = 0usize;
        let mut consumed_prefix_only = false;
        for _ in 0..4 {
            let (attr_rest, attr_offset) = strip_leading_c_like_attributes(code);
            if attr_offset > 0 {
                code = attr_rest;
                code_offset += attr_offset;
                if js_trim(code).is_empty() {
                    consumed_prefix_only = true;
                    break;
                }
            }
            if TEMPLATE_PREFIX_RE
                .as_ref()
                .is_some_and(|re| re.is_match(code))
            {
                let (tpl_rest, tpl_offset, _) = strip_inline_template_prefix(code);
                if pending_template_start_line.is_none() {
                    pending_template_start_line = Some(ln);
                }
                if js_trim(tpl_rest).is_empty() {
                    if tpl_rest.is_empty() && !code.contains('>') {
                        let mut d = 0usize;
                        for b in code.bytes() {
                            if b == b'<' {
                                d += 1;
                            } else if b == b'>' {
                                d = d.saturating_sub(1);
                            }
                        }
                        template_angle_depth = d;
                    }
                    consumed_prefix_only = true;
                    break;
                }
                code = tpl_rest;
                code_offset += tpl_offset;
                continue;
            }
            break;
        }
        if consumed_prefix_only || js_trim(code).is_empty() {
            continue;
        }

        let sym_start_line = pending_template_start_line.unwrap_or(ln);
        let cur_depth = active_containers.len().min(2);
        let in_type_scope = active_containers
            .iter()
            .any(|c| c.kind == ContainerKind::Type);
        let current_type_name = active_containers
            .iter()
            .rev()
            .find(|c| c.kind == ContainerKind::Type)
            .map(|c| c.name.as_str());
        let enclosing_end_line = active_containers.last().map(|c| c.end_line);

        // 1. C++ / C# namespace
        if let Some(nm) = NAMESPACE_RE.as_ref().and_then(|re| re.captures(code))
            && let Some(ns_match) = nm.get(1)
        {
            pending_template_start_line = None;
            let normalized_ns = ns_match.as_str().to_owned();
            if nm.get(2).map(|m| m.as_str()) == Some(";") {
                symbols.push(SymbolEntry {
                    kind: "namespace".to_owned(),
                    name: normalized_ns,
                    start_line: sym_start_line,
                    end_line: ln,
                    depth: cur_depth,
                    detail: None,
                });
            } else {
                let blk = find_c_like_block_end(lines, i, i, 0);
                symbols.push(SymbolEntry {
                    kind: "namespace".to_owned(),
                    name: normalized_ns.clone(),
                    start_line: sym_start_line,
                    end_line: blk.end_line,
                    depth: cur_depth,
                    detail: None,
                });
                if blk.has_brace && blk.end_line > ln {
                    active_containers.push(ActiveContainer {
                        kind: ContainerKind::Namespace,
                        name: normalized_ns,
                        end_line: blk.end_line,
                    });
                }
            }
            continue;
        }

        // 2. C `typedef struct/enum/union { ... } Alias;`
        if let Some(tdm) = TYPEDEF_BLOCK_RE.as_ref().and_then(|re| re.captures(code))
            && let Some(kind_match) = tdm.get(1)
        {
            pending_template_start_line = None;
            let blk = find_c_like_block_end(lines, i, i, 0);
            let alias_name = TYPEDEF_ALIAS_RE
                .as_ref()
                .and_then(|re| re.captures(&blk.close_line_code))
                .and_then(|caps| caps.get(1))
                .map(|m| m.as_str())
                .or_else(|| tdm.get(2).map(|m| m.as_str()));
            if let Some(td_name) = alias_name {
                symbols.push(SymbolEntry {
                    kind: kind_match.as_str().to_owned(),
                    name: td_name.to_owned(),
                    start_line: sym_start_line,
                    end_line: blk.end_line,
                    depth: cur_depth,
                    detail: None,
                });
            }
            continue;
        }

        // 3. Skip bare C/C++ forward declarations (`class Foo;`, `struct Bar;`)
        if BARE_FORWARD_DECL_RE
            .as_ref()
            .is_some_and(|re| re.is_match(code))
        {
            pending_template_start_line = None;
            continue;
        }

        // 4. `class` / `struct` / `enum` / `interface` / `record` / `protocol`
        if let Some(tm) = TYPE_RE.as_ref().and_then(|re| re.captures(code)) {
            let type_kind = tm
                .get(1)
                .or_else(|| tm.get(3))
                .or_else(|| tm.get(5))
                .map(|m| m.as_str());
            let type_name = tm
                .get(2)
                .or_else(|| tm.get(4))
                .or_else(|| tm.get(6))
                .map(|m| m.as_str());
            if let (Some(kind_str), Some(name_str)) = (type_kind, type_name) {
                pending_template_start_line = None;
                let blk = find_c_like_block_end(lines, i, i, 0);
                symbols.push(SymbolEntry {
                    kind: kind_str.to_owned(),
                    name: name_str.to_owned(),
                    start_line: sym_start_line,
                    end_line: blk.end_line,
                    depth: cur_depth,
                    detail: None,
                });
                if blk.has_brace && blk.end_line > ln && kind_str != "enum" {
                    active_containers.push(ActiveContainer {
                        kind: ContainerKind::Type,
                        name: name_str.to_owned(),
                        end_line: blk.end_line,
                    });
                }
                continue;
            }
        }

        // 5. Kotlin `fun` / Swift `func`
        if let Some((kw_name, after_name_col)) = match_c_like_kw_func_header(code) {
            pending_template_start_line = None;
            let (end_line, has_brace) = find_c_like_kw_func_end(
                lines,
                i,
                code_offset + after_name_col,
                &scan,
                enclosing_end_line,
            );
            symbols.push(SymbolEntry {
                kind: if in_type_scope { "method" } else { "function" }.to_owned(),
                name: kw_name,
                start_line: sym_start_line,
                end_line,
                depth: cur_depth,
                detail: None,
            });
            if has_brace && end_line > ln {
                body_end_line = Some(end_line);
            }
            continue;
        }

        // 6. C / C++ / C# / Java function, method, constructor, destructor definitions
        if let Some(cm) = match_c_like_callable_header(code, in_type_scope, current_type_name) {
            let allow_cxx_init_list = dialect == CLikeDialect::CCpp && cm.is_constructor;
            if let Some(end_line) = find_c_like_callable_body_end(
                lines,
                i,
                code_offset + cm.open_paren_col,
                &scan,
                allow_cxx_init_list,
            ) {
                pending_template_start_line = None;
                let is_method = in_type_scope || cm.name.contains("::");
                symbols.push(SymbolEntry {
                    kind: if is_method { "method" } else { "function" }.to_owned(),
                    name: cm.name,
                    start_line: sym_start_line,
                    end_line,
                    depth: cur_depth,
                    detail: None,
                });
                body_end_line = Some(body_end_line.map_or(end_line, |prev| prev.max(end_line)));
                continue;
            }
        }

        pending_template_start_line = None;
    }

    symbols
}

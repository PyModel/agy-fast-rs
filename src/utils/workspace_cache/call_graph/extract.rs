//! Pure-Rust symbol, import, and call/reference extractor built on `agy-fast-rs`'s
//! multi-language outliners (`extract_symbols_from_lines`), with zero tree-sitter deps.

use std::collections::HashSet;

use crate::outliners::extract_symbols_from_lines;

/// Per-file extraction output cached across incremental graph rebuilds.
#[derive(Debug, Clone)]
pub(crate) struct ExtractedFile {
    pub(crate) rel_path: String,
    pub(crate) language: String,
    pub(crate) line_count: u32,
    pub(crate) hash_hex: String,
    pub(crate) symbols: Vec<ExtractedSymbol>,
    pub(crate) imports: Vec<(u32, String)>,
}

/// One symbol extracted from a file along with its deduplicated raw call/reference names.
#[derive(Debug, Clone)]
pub(crate) struct ExtractedSymbol {
    pub(crate) kind: String,
    pub(crate) name: String,
    pub(crate) signature: String,
    pub(crate) start_line: u32,
    pub(crate) end_line: u32,
    pub(crate) raw_calls: Vec<String>,
}

impl ExtractedFile {
    #[must_use]
    pub(crate) fn approx_bytes(&self) -> usize {
        let sym_bytes: usize = self
            .symbols
            .iter()
            .map(|s| {
                let calls: usize = s.raw_calls.iter().map(|c| c.len().saturating_add(24)).sum();
                s.kind.len() + s.name.len() + s.signature.len() + calls + 80
            })
            .sum();
        let imp_bytes: usize = self
            .imports
            .iter()
            .map(|(_, sig)| sig.len().saturating_add(24))
            .sum();
        self.rel_path
            .len()
            .saturating_add(self.language.len())
            .saturating_add(self.hash_hex.len())
            .saturating_add(sym_bytes)
            .saturating_add(imp_bytes)
            .saturating_add(128)
    }
}

/// Map a source file path to a supported call-graph language, returning `None` for
/// non-code/data/markup files so the CSR call graph stays lean and fast.
#[must_use]
pub(crate) fn language_for_path(rel_path: &str) -> Option<&'static str> {
    let base = rel_path.rsplit(['/', '\\']).next().unwrap_or(rel_path);
    let ext = match base.rfind('.') {
        Some(idx) if idx > 0 => base.get(idx..)?.to_ascii_lowercase(),
        _ => return None,
    };
    match ext.as_str() {
        ".rs" => Some("rust"),
        ".ts" | ".mts" | ".cts" => Some("typescript"),
        ".tsx" => Some("tsx"),
        ".js" | ".jsx" | ".mjs" | ".cjs" | ".vue" | ".svelte" | ".astro" => Some("javascript"),
        ".py" | ".pyi" => Some("python"),
        ".go" => Some("go"),
        ".java" => Some("java"),
        ".kt" | ".kts" => Some("kotlin"),
        ".cs" => Some("csharp"),
        ".swift" => Some("swift"),
        ".c" | ".h" => Some("c"),
        ".cc" | ".cpp" | ".cxx" | ".hh" | ".hpp" | ".hxx" => Some("cpp"),
        ".gd" => Some("gdscript"),
        ".sh" | ".bash" | ".zsh" => Some("shell"),
        ".proto" => Some("proto"),
        ".graphql" | ".gql" | ".graphqls" => Some("graphql"),
        ".sql" => Some("sql"),
        _ => None,
    }
}

/// Extract symbols, imports, and comment/string-filtered call references from one file.
#[must_use]
pub(crate) fn extract_file(
    abs_label: &str,
    rel_path: &str,
    language: &str,
    hash_hex: String,
    lines: &[String],
) -> ExtractedFile {
    let raw_symbols = extract_symbols_from_lines(abs_label, lines);
    let imports = extract_imports(language, lines);
    let stripped_lines = strip_comments_and_strings(lines, language);
    let line_count = u32::try_from(lines.len()).unwrap_or(u32::MAX);

    let mut normalized: Vec<(String, String, String, usize, usize)> =
        Vec::with_capacity(raw_symbols.len());
    for sym in raw_symbols {
        let start = sym.start_line.max(1);
        let end = sym.end_line.max(start).min(lines.len().max(1));
        if start > lines.len() {
            continue;
        }
        let sig = lines
            .get(start - 1)
            .map_or_else(String::new, |line| normalize_signature(line));
        let kind = normalize_symbol_kind(&sym.kind).to_owned();
        normalized.push((kind, sym.name, sig, start, end));
    }

    let mut symbols = Vec::with_capacity(normalized.len());
    for (idx, (kind, name, signature, start, end)) in normalized.iter().enumerate() {
        // Compute spans of strictly nested child symbols so container declarations (class/impl)
        // do not absorb calls belonging to their child methods.
        let child_spans: Vec<(usize, usize)> = normalized
            .iter()
            .enumerate()
            .filter_map(|(other_idx, (_, _, _, cs, ce))| {
                if other_idx == idx {
                    return None;
                }
                let nested = *cs >= *start && *ce <= *end && (*cs > *start || *ce < *end);
                nested.then_some((*cs, *ce))
            })
            .collect();

        let raw_calls =
            extract_symbol_calls(&stripped_lines, *start, *end, name, &child_spans, language);
        symbols.push(ExtractedSymbol {
            kind: kind.clone(),
            name: name.clone(),
            signature: signature.clone(),
            start_line: u32::try_from(*start).unwrap_or(u32::MAX),
            end_line: u32::try_from(*end).unwrap_or(u32::MAX),
            raw_calls,
        });
    }

    ExtractedFile {
        rel_path: rel_path.to_owned(),
        language: language.to_owned(),
        line_count,
        hash_hex,
        symbols,
        imports,
    }
}

fn normalize_symbol_kind(raw: &str) -> &'static str {
    match raw.to_ascii_lowercase().as_str() {
        "method" => "method",
        "class" => "class",
        "struct" | "message" | "table" => "struct",
        "enum" => "enum",
        "trait" => "trait",
        "interface" | "service" => "interface",
        "protocol" => "protocol",
        "record" => "record",
        "impl" => "impl",
        "type" | "input" | "union" | "scalar" => "type",
        "const" | "static" | "var" => "const",
        "mod" | "module" | "namespace" | "package" => "module",
        _ => "function",
    }
}

fn normalize_signature(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.len() <= 200 {
        trimmed.to_owned()
    } else {
        let mut end = 200;
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", trimmed.get(..end).unwrap_or(trimmed))
    }
}

fn extract_imports(language: &str, lines: &[String]) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let mut in_go_import_block = false;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line_no = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        let matched = match language {
            "rust" => {
                trimmed.starts_with("use ")
                    || trimmed.starts_with("pub use ")
                    || (trimmed.starts_with("pub(") && trimmed.contains(" use "))
                    || ((trimmed.starts_with("mod ") || trimmed.starts_with("pub mod "))
                        && trimmed.ends_with(';'))
            }
            "typescript" | "tsx" | "javascript" => {
                trimmed.starts_with("import ")
                    || trimmed.starts_with("import{")
                    || (trimmed.starts_with("export ") && trimmed.contains(" from "))
                    || trimmed.contains("require(")
            }
            "python" => trimmed.starts_with("import ") || trimmed.starts_with("from "),
            "go" => {
                if in_go_import_block {
                    if trimmed.starts_with(')') {
                        in_go_import_block = false;
                        false
                    } else {
                        trimmed.contains('"')
                    }
                } else if trimmed.starts_with("import (") || trimmed == "import(" {
                    in_go_import_block = !trimmed.contains(')');
                    false
                } else {
                    trimmed.starts_with("import ")
                }
            }
            "c" | "cpp" => trimmed.starts_with("#include"),
            "java" | "kotlin" | "swift" | "proto" => trimmed.starts_with("import "),
            "csharp" => trimmed.starts_with("using "),
            _ => false,
        };
        if matched {
            out.push((line_no, normalize_signature(trimmed)));
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommentStyle {
    C {
        nested_block: bool,
        rust_syntax: bool,
        js_template: bool,
        go_raw_backtick: bool,
    },
    Hash,
    Sql,
}

fn comment_style_for(language: &str) -> CommentStyle {
    match language {
        "python" | "shell" | "gdscript" | "graphql" => CommentStyle::Hash,
        "sql" => CommentStyle::Sql,
        "rust" => CommentStyle::C {
            nested_block: true,
            rust_syntax: true,
            js_template: false,
            go_raw_backtick: false,
        },
        "typescript" | "tsx" | "javascript" => CommentStyle::C {
            nested_block: false,
            rust_syntax: false,
            js_template: true,
            go_raw_backtick: false,
        },
        "go" => CommentStyle::C {
            nested_block: false,
            rust_syntax: false,
            js_template: false,
            go_raw_backtick: true,
        },
        _ => CommentStyle::C {
            nested_block: false,
            rust_syntax: false,
            js_template: false,
            go_raw_backtick: false,
        },
    }
}

/// Strip comments and string literals while keeping 1-to-1 line alignment so comment prose
/// and string messages never create phantom call edges.
///
/// Preserves JS/TS `${...}` template interpolation expressions and handles Rust raw strings
/// (`r#"..."#`, `br#"..."#`, `cr#"..."#`) across lines.
pub(crate) fn strip_comments_and_strings(lines: &[String], language: &str) -> Vec<String> {
    let style = comment_style_for(language);
    let mut out = Vec::with_capacity(lines.len());
    let mut block_comment_depth: usize = 0;
    let mut triple_quote: Option<char> = None;
    let mut rust_raw_hashes: Option<usize> = None;
    let mut in_raw_backtick = false;
    // Stack of active JS/TS template interpolations (`${ ... }`), tracking nested `{}` depth.
    let mut template_expr_depths: Vec<usize> = Vec::new();
    let mut in_js_template_body = false;

    for line in lines {
        let chars: Vec<char> = line.chars().collect();
        let len = chars.len();
        let mut clean = String::with_capacity(line.len());
        let mut i = 0usize;

        while i < len {
            let ch = chars[i];
            let next = chars.get(i + 1).copied();

            if let Some(hashes) = rust_raw_hashes {
                if ch == '"' && has_closing_hashes(&chars, i + 1, hashes) {
                    rust_raw_hashes = None;
                    clean.push(' ');
                    i += 1 + hashes;
                } else {
                    i += 1;
                }
                continue;
            }

            if let Some(tq) = triple_quote {
                if ch == tq && next == Some(tq) && chars.get(i + 2).copied() == Some(tq) {
                    triple_quote = None;
                    clean.push(' ');
                    i += 3;
                } else {
                    i += 1;
                }
                continue;
            }

            if block_comment_depth > 0 {
                let nested_block = matches!(
                    style,
                    CommentStyle::C {
                        nested_block: true,
                        ..
                    }
                );
                if nested_block && ch == '/' && next == Some('*') {
                    block_comment_depth += 1;
                    i += 2;
                    continue;
                }
                if ch == '*' && next == Some('/') {
                    block_comment_depth -= 1;
                    clean.push(' ');
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }

            if in_raw_backtick {
                let go_raw = matches!(
                    style,
                    CommentStyle::C {
                        go_raw_backtick: true,
                        ..
                    }
                );
                if !go_raw && ch == '\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if ch == '`' {
                    in_raw_backtick = false;
                    clean.push(' ');
                }
                i += 1;
                continue;
            }

            if in_js_template_body {
                if ch == '\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if ch == '$' && next == Some('{') {
                    in_js_template_body = false;
                    template_expr_depths.push(0);
                    clean.push(' ');
                    i += 2;
                    continue;
                }
                if ch == '`' {
                    in_js_template_body = false;
                    clean.push(' ');
                }
                i += 1;
                continue;
            }

            match style {
                CommentStyle::Hash => {
                    if ch == '#' {
                        break;
                    }
                    if (ch == '"' || ch == '\'')
                        && next == Some(ch)
                        && chars.get(i + 2).copied() == Some(ch)
                    {
                        triple_quote = Some(ch);
                        clean.push(' ');
                        i += 3;
                        continue;
                    }
                    if ch == '"' || ch == '\'' {
                        i = skip_quoted_line(&chars, i, ch);
                        clean.push(' ');
                        continue;
                    }
                }
                CommentStyle::Sql => {
                    if ch == '-' && next == Some('-') {
                        break;
                    }
                    if ch == '/' && next == Some('*') {
                        block_comment_depth = 1;
                        clean.push(' ');
                        i += 2;
                        continue;
                    }
                    if ch == '\'' {
                        i = skip_sql_single_quoted(&chars, i);
                        clean.push(' ');
                        continue;
                    }
                }
                CommentStyle::C {
                    rust_syntax,
                    js_template,
                    ..
                } => {
                    if ch == '/' && next == Some('/') {
                        break;
                    }
                    if ch == '/' && next == Some('*') {
                        block_comment_depth = 1;
                        clean.push(' ');
                        i += 2;
                        continue;
                    }
                    if rust_syntax
                        && let Some((after_open, hashes)) = try_start_rust_raw_string(&chars, i)
                    {
                        rust_raw_hashes = Some(hashes);
                        clean.push(' ');
                        i = after_open;
                        continue;
                    }
                    if js_template && !template_expr_depths.is_empty() {
                        if ch == '{' {
                            if let Some(depth) = template_expr_depths.last_mut() {
                                *depth = depth.saturating_add(1);
                            }
                            clean.push(ch);
                            i += 1;
                            continue;
                        }
                        if ch == '}' {
                            if let Some(depth) = template_expr_depths.last_mut() {
                                if *depth == 0 {
                                    template_expr_depths.pop();
                                    in_js_template_body = true;
                                    clean.push(' ');
                                    i += 1;
                                    continue;
                                }
                                *depth -= 1;
                            }
                            clean.push(ch);
                            i += 1;
                            continue;
                        }
                    }
                    if ch == '"' {
                        i = skip_quoted_line(&chars, i, '"');
                        clean.push(' ');
                        continue;
                    }
                    if ch == '`' {
                        if js_template {
                            in_js_template_body = true;
                        } else {
                            in_raw_backtick = true;
                        }
                        clean.push(' ');
                        i += 1;
                        continue;
                    }
                    if ch == '\'' {
                        if rust_syntax {
                            // Rust char literals are `'x'` or `'\x'`; lifetimes like `'a` or `'static`
                            // must not swallow the rest of the line.
                            if let Some(after_char) = skip_rust_char_literal(&chars, i) {
                                i = after_char;
                                clean.push(' ');
                                continue;
                            }
                            clean.push(ch);
                            i += 1;
                            continue;
                        }
                        i = skip_quoted_line(&chars, i, '\'');
                        clean.push(' ');
                        continue;
                    }
                }
            }

            clean.push(ch);
            i += 1;
        }
        out.push(clean);
    }

    out
}

fn try_start_rust_raw_string(chars: &[char], start: usize) -> Option<(usize, usize)> {
    if start > 0 {
        let prev = chars[start - 1];
        if prev.is_ascii_alphanumeric() || prev == '_' {
            return None;
        }
    }
    let ch = chars[start];
    let r_pos = if ch == 'r' {
        start
    } else if (ch == 'b' || ch == 'c') && chars.get(start + 1).copied() == Some('r') {
        start + 1
    } else {
        return None;
    };
    let mut pos = r_pos + 1;
    let mut hashes = 0usize;
    while chars.get(pos).copied() == Some('#') {
        hashes += 1;
        pos += 1;
    }
    if chars.get(pos).copied() == Some('"') {
        Some((pos + 1, hashes))
    } else {
        None
    }
}

fn has_closing_hashes(chars: &[char], start: usize, hashes: usize) -> bool {
    (0..hashes).all(|offset| chars.get(start + offset).copied() == Some('#'))
}

fn skip_sql_single_quoted(chars: &[char], start: usize) -> usize {
    let mut i = start + 1;
    while i < chars.len() {
        if chars[i] == '\'' {
            if chars.get(i + 1).copied() == Some('\'') {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    chars.len()
}

fn skip_quoted_line(chars: &[char], start: usize, quote: char) -> usize {
    let mut i = start + 1;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        if chars[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    chars.len()
}

fn skip_rust_char_literal(chars: &[char], start: usize) -> Option<usize> {
    let next = chars.get(start + 1).copied()?;
    if next == '\\' {
        let mut i = start + 2;
        while i < chars.len() && i <= start + 12 {
            if chars[i] == '\'' {
                return Some(i + 1);
            }
            i += 1;
        }
        return None;
    }
    if chars.get(start + 2).copied() == Some('\'') {
        return Some(start + 3);
    }
    None
}

fn extract_symbol_calls(
    stripped_lines: &[String],
    start_line: usize,
    end_line: usize,
    symbol_name: &str,
    child_spans: &[(usize, usize)],
    language: &str,
) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut calls = Vec::new();
    let mut skipped_own_decl_name = false;

    for line_no in start_line..=end_line {
        if child_spans
            .iter()
            .any(|&(cs, ce)| line_no >= cs && line_no <= ce)
        {
            continue;
        }
        let Some(line) = stripped_lines.get(line_no.saturating_sub(1)) else {
            continue;
        };
        let mut token_start: Option<usize> = None;
        for (byte_idx, ch) in line.char_indices() {
            let is_ident = ch.is_ascii_alphanumeric() || ch == '_';
            if is_ident {
                if token_start.is_none() {
                    token_start = Some(byte_idx);
                }
            } else if let Some(ts) = token_start.take()
                && let Some(tok) = line.get(ts..byte_idx)
            {
                record_candidate_ident(
                    tok,
                    line_no == start_line,
                    symbol_name,
                    language,
                    &mut skipped_own_decl_name,
                    &mut seen,
                    &mut calls,
                );
            }
        }
        if let Some(ts) = token_start
            && let Some(tok) = line.get(ts..)
        {
            record_candidate_ident(
                tok,
                line_no == start_line,
                symbol_name,
                language,
                &mut skipped_own_decl_name,
                &mut seen,
                &mut calls,
            );
        }
    }

    calls
}

fn record_candidate_ident(
    token: &str,
    on_header_line: bool,
    symbol_name: &str,
    language: &str,
    skipped_own_decl_name: &mut bool,
    seen: &mut HashSet<String>,
    calls: &mut Vec<String>,
) {
    if token.len() < 2 {
        return;
    }
    if token.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return;
    }
    if on_header_line && !*skipped_own_decl_name && token == symbol_name {
        *skipped_own_decl_name = true;
        return;
    }
    if is_language_keyword(token, language) {
        return;
    }
    if seen.insert(token.to_owned()) {
        calls.push(token.to_owned());
    }
}

fn is_language_keyword(token: &str, language: &str) -> bool {
    const COMMON_KEYWORDS: &[&str] = &[
        "as",
        "async",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "default",
        "def",
        "del",
        "do",
        "elif",
        "else",
        "enum",
        "export",
        "extends",
        "extern",
        "false",
        "finally",
        "fn",
        "for",
        "from",
        "func",
        "function",
        "go",
        "if",
        "impl",
        "import",
        "in",
        "interface",
        "is",
        "let",
        "loop",
        "match",
        "mod",
        "mut",
        "nil",
        "none",
        "null",
        "package",
        "pass",
        "private",
        "protected",
        "pub",
        "public",
        "raise",
        "ref",
        "return",
        "self",
        "Self",
        "static",
        "struct",
        "super",
        "switch",
        "this",
        "throw",
        "trait",
        "true",
        "try",
        "type",
        "typeof",
        "undefined",
        "unsafe",
        "use",
        "using",
        "val",
        "var",
        "void",
        "where",
        "while",
        "with",
        "yield",
        "True",
        "False",
        "None",
        "bool",
        "char",
        "str",
        "i8",
        "i16",
        "i32",
        "i64",
        "i128",
        "isize",
        "u8",
        "u16",
        "u32",
        "u64",
        "u128",
        "usize",
        "f32",
        "f64",
        "int",
        "float",
        "string",
        "number",
        "boolean",
        "any",
        "unknown",
        "never",
        "object",
    ];
    if COMMON_KEYWORDS.contains(&token) {
        return true;
    }
    matches!(
        (language, token),
        (
            "rust",
            "crate"
                | "move"
                | "dyn"
                | "Some"
                | "Ok"
                | "Err"
                | "Option"
                | "Result"
                | "Vec"
                | "String"
        ) | (
            "python",
            "lambda" | "global" | "nonlocal" | "assert" | "not" | "and" | "or"
        ) | (
            "go",
            "defer" | "chan" | "select" | "range" | "fallthrough" | "make" | "append" | "error"
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_handles_rust_raw_strings_and_js_template_interpolations() {
        let rust_lines = vec![
            "pub fn demo() {".to_owned(),
            r#"    let s = r#"phantom_call("quoted") // still string"#.to_owned(),
            r##"        still_phantom()"#;"##.to_owned(),
            "    let x = TaxRate::new(10);".to_owned(),
            "}".to_owned(),
        ];
        let ex = extract_file(
            "src/demo.rs",
            "src/demo.rs",
            "rust",
            "a".repeat(64),
            &rust_lines,
        );
        assert_eq!(ex.symbols.len(), 1);
        let calls = &ex.symbols[0].raw_calls;
        assert!(
            !calls
                .iter()
                .any(|c| c == "phantom_call" || c == "still_phantom"),
            "raw string content must not leak calls: {calls:?}"
        );
        assert!(
            calls.iter().any(|c| c == "new") && calls.iter().any(|c| c == "TaxRate"),
            "real call after raw string and ::new must be captured: {calls:?}"
        );

        let ts_lines = vec![
            "export function render(x: number): string {".to_owned(),
            "  return `ignored_prose ${computeTax({ amount: x })} tail_prose`;".to_owned(),
            "}".to_owned(),
        ];
        let ts_ex = extract_file(
            "web/render.ts",
            "web/render.ts",
            "typescript",
            "b".repeat(64),
            &ts_lines,
        );
        assert_eq!(ts_ex.symbols.len(), 1);
        let ts_calls = &ts_ex.symbols[0].raw_calls;
        assert!(
            ts_calls.iter().any(|c| c == "computeTax"),
            "template interpolation call must be captured: {ts_calls:?}"
        );
        assert!(
            !ts_calls
                .iter()
                .any(|c| c == "ignored_prose" || c == "tail_prose"),
            "template literal prose must be stripped: {ts_calls:?}"
        );
    }
}

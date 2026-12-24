//! Pure-Rust symbol, import, and call/reference extractor built on `agy-fast-rs`'s
//! multi-language outliners (`extract_symbols_from_lines`), with zero tree-sitter deps.

mod keywords;
mod rust_attributes;

use std::collections::HashSet;

pub(super) use self::keywords::is_language_keyword;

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
    pub(crate) is_inline_test: bool,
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
    expired: &dyn Fn() -> bool,
) -> Option<ExtractedFile> {
    if expired() {
        return None;
    }
    let imports = extract_imports(language, lines);
    let mut stripped_lines = strip_comments_and_strings(lines, language);
    let mut test_lines = HashSet::new();
    let outline_lines = if language == "rust" {
        test_lines = rust_attributes::strip_outer_attributes(&mut stripped_lines);
        &stripped_lines
    } else {
        lines
    };
    let raw_symbols = extract_symbols_from_lines(abs_label, outline_lines);
    let line_count = u32::try_from(lines.len()).unwrap_or(u32::MAX);

    let mut normalized: Vec<(String, String, String, usize, usize)> =
        Vec::with_capacity(raw_symbols.len());
    for sym in raw_symbols {
        if expired() {
            return None;
        }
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

    // Only declarations starting inside this symbol can be children. Index
    // spans separately so the outliner's declaration order remains stable.
    let mut spans: Vec<_> = normalized.iter().map(|s| (s.3, s.4)).collect();
    spans.sort_unstable();
    let mut symbols = Vec::with_capacity(normalized.len());
    let mut child_spans = Vec::new();
    for (kind, name, signature, start, end) in &normalized {
        if expired() {
            return None;
        }
        child_spans.clear();
        let first = spans.partition_point(|(cs, _)| cs < start);
        for &(cs, ce) in &spans[first..] {
            if cs > *end {
                break;
            }
            if ce <= *end && (cs != *start || ce != *end) {
                child_spans.push((cs, ce));
            }
        }

        let raw_calls =
            extract_symbol_calls(&stripped_lines, *start, *end, name, &child_spans, language);
        symbols.push(ExtractedSymbol {
            kind: kind.clone(),
            is_inline_test: kind == "function" && test_lines.contains(start),
            name: name.clone(),
            signature: signature.clone(),
            start_line: u32::try_from(*start).unwrap_or(u32::MAX),
            end_line: u32::try_from(*end).unwrap_or(u32::MAX),
            raw_calls,
        });
    }

    Some(ExtractedFile {
        rel_path: rel_path.to_owned(),
        language: language.to_owned(),
        line_count,
        hash_hex,
        symbols,
        imports,
    })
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
    let mut multiline_quote: Option<char> = None;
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

            if let Some(quote) = multiline_quote {
                if (quote == '"' && ch == '\\' && next.is_some())
                    || (quote == '\'' && ch == quote && next == Some(quote))
                {
                    i += 2;
                    continue;
                }
                if ch == quote {
                    multiline_quote = None;
                    clean.push(' ');
                }
                i += 1;
                continue;
            }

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
                    if language == "python" && matches!(ch, '"' | '\'') {
                        strip_literal_prefix(&mut clean, language, ch);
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
                        multiline_quote = Some(ch);
                        i += 1;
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
                        if rust_syntax {
                            strip_literal_prefix(&mut clean, language, ch);
                            multiline_quote = Some(ch);
                            i += 1;
                        } else {
                            i = skip_quoted_line(&chars, i, '"');
                        }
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
                                strip_literal_prefix(&mut clean, language, ch);
                                i = after_char;
                                clean.push(' ');
                                continue;
                            }
                            // A lifetime or loop label is a separate Rust namespace.
                            i += 1;
                            if chars.get(i) == Some(&'r') && chars.get(i + 1) == Some(&'#') {
                                i += 2;
                            }
                            while i < len && (chars[i].is_alphanumeric() || chars[i] == '_') {
                                i += 1;
                            }
                            clean.push(' ');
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

fn strip_literal_prefix(clean: &mut String, language: &str, quote: char) {
    let start = clean
        .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_')
        .len();
    let prefix = &clean[start..];
    let is_prefix = match language {
        "rust" => prefix == "b" || (prefix == "c" && quote == '"'),
        "python" if prefix.len() <= 2 => matches!(
            prefix.to_ascii_lowercase().as_str(),
            "b" | "r" | "u" | "f" | "t" | "br" | "rb" | "fr" | "rf" | "rt" | "tr"
        ),
        _ => false,
    };
    if is_prefix {
        clean.truncate(start);
    }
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

    let mut children = child_spans.iter().peekable();
    let mut covered_through = 0;
    for line_no in start_line..=end_line {
        while let Some(&(_, end)) = children.next_if(|(start, _)| *start <= line_no) {
            covered_through = covered_through.max(end);
        }
        if line_no <= covered_through {
            continue;
        }
        let Some(line) = stripped_lines.get(line_no.saturating_sub(1)) else {
            continue;
        };
        let mut token_start: Option<usize> = None;
        for (byte_idx, ch) in line.char_indices() {
            // Preserve raw Rust names as a single token, as the outliner does.
            let is_ident = ch.is_ascii_alphanumeric()
                || ch == '_'
                || (ch == '#'
                    && language == "rust"
                    && token_start.is_some_and(|start| line.get(start..byte_idx) == Some("r")));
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
    if token.is_empty() {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extraction_stops_before_processing_all_declarations() {
        let lines: Vec<_> = (0..100).map(|id| format!("fn f{id}() {{}}")).collect();
        let checks = std::cell::Cell::new(0);
        let partial = extract_file("lib.rs", "lib.rs", "rust", String::new(), &lines, &|| {
            checks.set(checks.get() + 1);
            checks.get() == 110
        });
        assert!(partial.is_none());
        assert_eq!(checks.get(), 110);
    }

    #[test]
    fn strip_handles_rust_raw_strings_and_js_template_interpolations() -> Result<(), String> {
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
            &|| false,
        )
        .ok_or("unexpected cancellation")?;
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
            &|| false,
        )
        .ok_or("unexpected cancellation")?;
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
        Ok(())
    }
}

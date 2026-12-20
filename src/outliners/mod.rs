//! Language outliner dispatcher and skeleton entrypoints
//! (port of `src/tools/outliners/index.ts`).

pub mod brace_scanner;
pub mod c_like;
pub mod devops_schema;
pub mod gdscript;
pub mod go_rust;
pub(crate) mod lex;
pub mod markup_sfc;
pub mod python;
pub mod skeleton;
pub mod sql;
pub mod ts_js;
pub mod types;
pub mod yaml;

use c_like::{CLikeDialect, extract_c_like_symbols};
use devops_schema::{
    extract_dockerfile_symbols, extract_graphql_symbols, extract_proto_symbols,
    extract_shell_symbols, extract_terraform_symbols,
};
use gdscript::extract_gdscript_symbols;
use go_rust::{extract_go_symbols, extract_rust_symbols};
use markup_sfc::{
    extract_astro_symbols, extract_css_symbols, extract_html_symbols, extract_sfc_symbols,
};
use python::extract_python_symbols;
use sql::extract_sql_symbols;
use ts_js::extract_ts_js_symbols;
use yaml::{extract_json_yaml_symbols, extract_markdown_symbols, extract_toml_symbols};

pub use skeleton::{
    BuiltSkeletonSection, PackedSkeleton, SkeletonBlock, SkeletonLang, SkeletonPartialSpec,
    SkeletonUnitLabel, build_skeleton_section, format_standard_outline_section, format_symbol_line,
    pack_skeleton_to_budget,
};
pub use types::SymbolEntry;

fn path_basename_lower(file_path: &str) -> String {
    file_path
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn path_extname_from_base(base: &str) -> &str {
    match base.rfind('.') {
        Some(idx) if idx > 0 => base.get(idx..).unwrap_or(""),
        _ => "",
    }
}

const fn c_like_dialect_for_ext(ext: &str) -> CLikeDialect {
    match ext.as_bytes() {
        b".cs" => CLikeDialect::CSharp,
        b".java" => CLikeDialect::Java,
        b".kt" | b".kts" => CLikeDialect::Kotlin,
        b".swift" => CLikeDialect::Swift,
        _ => CLikeDialect::CCpp,
    }
}

fn split_normalized_lines(content: &str) -> Vec<String> {
    let normalized = content.strip_prefix('\u{feff}').unwrap_or(content);
    normalized
        .replace("\r\n", "\n")
        .split('\n')
        .map(String::from)
        .collect()
}

#[must_use]
pub fn extract_symbols_from_lines(file_path: &str, lines: &[String]) -> Vec<SymbolEntry> {
    let stripped_owned: Option<Vec<String>> = lines
        .first()
        .and_then(|first| first.strip_prefix('\u{feff}'))
        .map(|clean_first| {
            let mut out = Vec::with_capacity(lines.len());
            out.push(clean_first.to_owned());
            out.extend(lines.iter().skip(1).cloned());
            out
        });
    let lines = stripped_owned.as_deref().unwrap_or(lines);

    let base = path_basename_lower(file_path);
    let ext = path_extname_from_base(&base);

    if base == "dockerfile"
        || base.starts_with("dockerfile.")
        || base == "containerfile"
        || base.starts_with("containerfile.")
        || ext == ".dockerfile"
        || ext == ".containerfile"
    {
        return extract_dockerfile_symbols(lines);
    }

    match ext {
        ".ts" | ".tsx" | ".mts" | ".cts" | ".js" | ".jsx" | ".mjs" | ".cjs" => {
            extract_ts_js_symbols(lines)
        }
        ".html" | ".htm" => extract_html_symbols(lines),
        ".vue" => extract_sfc_symbols(lines, "vue"),
        ".svelte" => extract_sfc_symbols(lines, "svelte"),
        ".astro" => extract_astro_symbols(lines),
        ".css" | ".scss" | ".less" | ".pcss" => extract_css_symbols(lines),
        ".py" | ".pyi" => extract_python_symbols(lines),
        ".gd" => extract_gdscript_symbols(lines),
        ".go" => extract_go_symbols(lines),
        ".rs" => extract_rust_symbols(lines),
        ".java" | ".kt" | ".kts" | ".cs" | ".swift" | ".c" | ".cc" | ".cpp" | ".cxx" | ".h"
        | ".hh" | ".hpp" | ".hxx" => extract_c_like_symbols(lines, c_like_dialect_for_ext(ext)),
        ".sh" | ".bash" | ".zsh" => extract_shell_symbols(lines),
        ".md" | ".mdx" => extract_markdown_symbols(lines),
        ".json" | ".jsonc" | ".json5" => extract_json_yaml_symbols(lines, true),
        ".yaml" | ".yml" => extract_json_yaml_symbols(lines, false),
        ".toml" => extract_toml_symbols(lines),
        ".sql" => extract_sql_symbols(lines),
        ".proto" => extract_proto_symbols(lines),
        ".graphql" | ".gql" | ".graphqls" => extract_graphql_symbols(lines),
        ".tf" | ".tfvars" | ".hcl" => extract_terraform_symbols(lines),
        _ => extract_ts_js_symbols(lines),
    }
}

#[must_use]
pub fn extract_symbols(file_path: &str, content: &str) -> Vec<SymbolEntry> {
    let lines = split_normalized_lines(content);
    extract_symbols_from_lines(file_path, &lines)
}

#[must_use]
pub fn extract_skeleton(file_path: &str, content: &str) -> String {
    let lines = split_normalized_lines(content);
    let symbols = extract_symbols_from_lines(file_path, &lines);
    let rel_path = file_path.replace('\\', "/");
    build_skeleton_section(&rel_path, file_path, &lines, &symbols, "").into_full_text()
}

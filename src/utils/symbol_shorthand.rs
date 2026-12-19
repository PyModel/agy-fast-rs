//! Port of `src/utils/symbol-shorthand.ts` (mirrors gated `symbol-shorthand-rs`).

use std::path::Path;

use crate::utils::utf16::js_trim;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolShorthandSpec {
    pub file_path: String,
    pub names_part: String,
}

fn is_likely_file_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "mts"
            | "cts"
            | "py"
            | "pyi"
            | "go"
            | "java"
            | "kt"
            | "kts"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "cxx"
            | "hpp"
            | "hh"
            | "cs"
            | "rb"
            | "php"
            | "swift"
            | "m"
            | "mm"
            | "scala"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "sql"
            | "md"
            | "json"
            | "jsonc"
            | "yaml"
            | "yml"
            | "toml"
            | "xml"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "vue"
            | "svelte"
            | "lua"
            | "r"
            | "pl"
            | "pm"
            | "ex"
            | "exs"
            | "erl"
            | "hs"
            | "ml"
            | "dart"
            | "zig"
            | "nim"
            | "proto"
            | "graphql"
            | "gql"
            | "gradle"
            | "txt"
    )
}

/// Return every plausible hash-split candidate for a `path#symbols` shorthand,
/// ordered from the earliest hash (shortest path) to the latest.
#[must_use]
pub fn split_symbol_shorthand_candidates(raw: &str) -> Vec<SymbolShorthandSpec> {
    let trimmed = js_trim(raw);
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.contains("::") {
        return split_symbol_shorthand_spec_with_colons(trimmed)
            .into_iter()
            .collect();
    }
    let after_slash = trimmed.rfind(['/', '\\']).map_or(0, |s| s + 1);
    let tail = trimmed.get(after_slash..).unwrap_or("");
    let mut positions: Vec<usize> = tail
        .match_indices('#')
        .filter_map(|(rel, _)| (rel > 0).then_some(after_slash + rel))
        .collect();
    if positions.is_empty()
        && let Some(pos) = trimmed.rfind('#')
    {
        positions.push(pos);
    }
    positions
        .into_iter()
        .filter_map(|pos| {
            let file_path = js_trim(trimmed.get(..pos).unwrap_or(""));
            if file_path.is_empty() {
                return None;
            }
            Some(SymbolShorthandSpec {
                file_path: file_path.to_string(),
                names_part: trimmed.get(pos + 1..).unwrap_or("").to_string(),
            })
        })
        .collect()
}

fn split_symbol_shorthand_spec_with_colons(trimmed: &str) -> Option<SymbolShorthandSpec> {
    let sep_idx = trimmed.find("::")?;
    let prefix = trimmed.get(..sep_idx).unwrap_or("");
    let hash_before_sep = prefix.rfind('#');
    let last_slash_before_sep = prefix.rfind(['/', '\\']);
    let (split_at, sep_len) = if let Some(h) = hash_before_sep {
        let after_slash = last_slash_before_sep.is_none_or(|s| h > s);
        if after_slash {
            let between = js_trim(trimmed.get(h + 1..sep_idx).unwrap_or(""));
            let base_start = last_slash_before_sep.map_or(0, |s| s + 1);
            let base_before_hash = trimmed.get(base_start..h).unwrap_or("");
            let between_starts_like_ident = between
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_' || b == b'$');
            if between_starts_like_ident
                && (!between.contains('.') || base_before_hash.contains('.'))
            {
                (Some(h), 1)
            } else {
                (Some(sep_idx), 2)
            }
        } else {
            (Some(sep_idx), 2)
        }
    } else {
        (Some(sep_idx), 2)
    };
    let pos = split_at?;
    if pos == 0 {
        return None;
    }
    let file_path = js_trim(trimmed.get(..pos).unwrap_or(""));
    if file_path.is_empty() {
        return None;
    }
    Some(SymbolShorthandSpec {
        file_path: file_path.to_string(),
        names_part: trimmed.get(pos + sep_len..).unwrap_or("").to_string(),
    })
}

#[must_use]
pub fn split_symbol_shorthand_spec(raw: &str) -> Option<SymbolShorthandSpec> {
    let trimmed = js_trim(raw);
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains("::") {
        return split_symbol_shorthand_spec_with_colons(trimmed);
    }
    let candidates = split_symbol_shorthand_candidates(trimmed);
    if candidates.is_empty() {
        return None;
    }
    let preferred = candidates.iter().find(|cand| {
        Path::new(&cand.file_path)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(is_likely_file_extension)
    });
    preferred.or_else(|| candidates.first()).cloned()
}

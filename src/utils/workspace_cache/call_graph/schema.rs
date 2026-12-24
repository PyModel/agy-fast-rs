//! Owned pure-Rust Compressed Sparse Row (CSR) call-graph schema, edge resolution,
//! and symbol lookup helpers.
//!
//! Both call directions are stored as dense CSR arrays:
//! - `callee_offsets` / `callee_targets`: forward adjacency (`callees`)
//! - `caller_offsets` / `caller_sources`: reverse adjacency (`callers`)

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::tools::batch_search::dedup::is_test_path;
use crate::utils::fs_utils::to_posix_path;
use crate::utils::workspace_cache::bounded_edit_distance;

/// Current serialized schema version for optional disk-cached graphs.
#[cfg(unix)]
pub(crate) const GRAPH_SCHEMA_VERSION: u32 = 4;

// Keep source spellings for display and keyword filtering. Only Rust identifiers
// have equivalent raw and ordinary spellings.
pub(super) fn identifier_key(name: &str, rust: bool) -> &str {
    if rust {
        name.strip_prefix("r#").unwrap_or(name)
    } else {
        name
    }
}

/// Cross-file names defined more often than this are treated as ambiguous generic names
/// (`get`, `new`, `run`, ...) and only linked to candidate files referenced by the source
/// file's imports.
const MAX_CROSS_FILE_FANOUT: usize = 32;

/// Hard cap on resolved outgoing edges per source symbol so a single noisy body cannot
/// grow CSR tables without bound.
const MAX_EDGES_PER_SOURCE: usize = 128;

/// One indexed source file in the call graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GraphFile {
    /// Forward-slash relative path from workspace root.
    pub(crate) path: String,
    /// Normalized language identifier (`rust`, `typescript`, `python`, `go`, ...).
    pub(crate) language: String,
    /// Number of lines in the file.
    pub(crate) line_count: u32,
    /// Lowercase SHA-256 hex digest of file bytes.
    pub(crate) hash: String,
}

/// One symbol declaration node in the call graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GraphSymbol {
    /// Zero-based symbol ID equal to its index in `CallGraph::symbols`.
    pub(crate) id: u32,
    /// Index into `CallGraph::files`.
    pub(crate) file_id: u32,
    /// Normalized symbol kind (`function`, `method`, `struct`, `class`, ...).
    pub(crate) kind: String,
    /// Symbol identifier name.
    pub(crate) name: String,
    /// The declaration has a test attribute, independent of its source path.
    pub(crate) is_inline_test: bool,
    /// Normalized declaration header line.
    pub(crate) signature: String,
    /// 1-indexed inclusive start line.
    pub(crate) start_line: u32,
    /// 1-indexed inclusive end line.
    pub(crate) end_line: u32,
}

/// One import or include statement attached to a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GraphImport {
    /// Index into `CallGraph::files`.
    pub(crate) file_id: u32,
    /// 1-indexed line where the import appears.
    pub(crate) line: u32,
    /// Trimmed import statement text.
    pub(crate) signature: String,
}

/// Resolved metadata view for one symbol node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SymbolMeta {
    pub(crate) id: u32,
    pub(crate) file_id: u32,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) signature: String,
    pub(crate) path: String,
    pub(crate) language: String,
    pub(crate) start_line: u32,
    pub(crate) end_line: u32,
}

/// Pure-Rust owned CSR call graph for a workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CallGraph {
    pub(crate) files: Vec<GraphFile>,
    pub(crate) symbols: Vec<GraphSymbol>,
    pub(crate) imports: Vec<GraphImport>,
    pub(crate) raw_call_offsets: Vec<u32>,
    pub(crate) raw_call_names: Vec<String>,
    pub(crate) callee_offsets: Vec<u32>,
    pub(crate) callee_targets: Vec<u32>,
    pub(crate) caller_offsets: Vec<u32>,
    pub(crate) caller_sources: Vec<u32>,
}

impl CallGraph {
    /// Construct a call graph from extracted tables with empty CSR edge arrays.
    #[must_use]
    pub(crate) const fn new(
        files: Vec<GraphFile>,
        symbols: Vec<GraphSymbol>,
        imports: Vec<GraphImport>,
        raw_call_offsets: Vec<u32>,
        raw_call_names: Vec<String>,
    ) -> Self {
        Self {
            files,
            symbols,
            imports,
            raw_call_offsets,
            raw_call_names,
            callee_offsets: Vec::new(),
            callee_targets: Vec::new(),
            caller_offsets: Vec::new(),
            caller_sources: Vec::new(),
        }
    }

    /// Forward adjacency slice (`callees`) for `symbol_id`.
    #[must_use]
    pub(crate) fn callees(&self, symbol_id: usize) -> Option<&[u32]> {
        edge_slice(
            &self.callee_offsets,
            &self.callee_targets,
            self.symbols.len(),
            symbol_id,
        )
    }

    /// Reverse adjacency slice (`callers`) for `symbol_id`.
    #[must_use]
    pub(crate) fn callers(&self, symbol_id: usize) -> Option<&[u32]> {
        edge_slice(
            &self.caller_offsets,
            &self.caller_sources,
            self.symbols.len(),
            symbol_id,
        )
    }

    /// True when either `a -> b` or `b -> a` exists as a direct edge in the call graph.
    #[must_use]
    pub(crate) fn has_edge(&self, a: u32, b: u32) -> bool {
        let forward = usize::try_from(a)
            .ok()
            .and_then(|idx| self.callees(idx))
            .is_some_and(|targets| targets.binary_search(&b).is_ok());
        if forward {
            return true;
        }
        usize::try_from(b)
            .ok()
            .and_then(|idx| self.callees(idx))
            .is_some_and(|targets| targets.binary_search(&a).is_ok())
    }

    #[must_use]
    pub(crate) fn is_test_symbol(&self, id: u32) -> bool {
        let Some(symbol) = usize::try_from(id).ok().and_then(|i| self.symbols.get(i)) else {
            return false;
        };
        symbol.is_inline_test
            || usize::try_from(symbol.file_id)
                .ok()
                .and_then(|i| self.files.get(i))
                .is_some_and(|file| is_test_path(&file.path))
    }

    /// Resolve metadata for zero-based `id`.
    #[must_use]
    pub(crate) fn symbol_meta(&self, id: u32) -> Option<SymbolMeta> {
        let idx = usize::try_from(id).ok()?;
        let symbol = self.symbols.get(idx)?;
        let file = self.files.get(usize::try_from(symbol.file_id).ok()?)?;
        Some(SymbolMeta {
            id: symbol.id,
            file_id: symbol.file_id,
            name: symbol.name.clone(),
            kind: symbol.kind.clone(),
            signature: symbol.signature.clone(),
            path: file.path.clone(),
            language: file.language.clone(),
            start_line: symbol.start_line,
            end_line: symbol.end_line,
        })
    }

    /// Approximate heap footprint in bytes for bounded cache accounting.
    #[must_use]
    pub(crate) fn approx_bytes(&self) -> usize {
        let files_bytes: usize = self
            .files
            .iter()
            .map(|f| f.path.len() + f.language.len() + f.hash.len() + 64)
            .sum();
        let sym_bytes: usize = self
            .symbols
            .iter()
            .map(|s| s.kind.len() + s.name.len() + s.signature.len() + 96)
            .sum();
        let imp_bytes: usize = self
            .imports
            .iter()
            .map(|imp| imp.signature.len() + 32)
            .sum();
        let raw_bytes: usize = self
            .raw_call_names
            .iter()
            .map(|n| n.len().saturating_add(24))
            .sum();
        let csr_bytes = (self.raw_call_offsets.len()
            + self.callee_offsets.len()
            + self.callee_targets.len()
            + self.caller_offsets.len()
            + self.caller_sources.len())
            * size_of::<u32>();
        files_bytes
            .saturating_add(sym_bytes)
            .saturating_add(imp_bytes)
            .saturating_add(raw_bytes)
            .saturating_add(csr_bytes)
            .saturating_add(256)
    }

    /// Resolve raw call names into deterministic sorted forward and reverse CSR arrays.
    ///
    /// # Errors
    /// Returns an error if symbol/edge counts overflow `u32` or raw offsets are malformed.
    pub(crate) fn rebuild_edges(
        &mut self,
        check_budget: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        let symbol_count = self.symbols.len();
        u32::try_from(symbol_count).map_err(|_| "call graph has too many symbols".to_owned())?;
        validate_offsets(
            &self.raw_call_offsets,
            self.raw_call_names.len(),
            symbol_count,
            "raw call",
        )?;

        let is_rust = |id: u32| {
            usize::try_from(id)
                .ok()
                .and_then(|i| self.files.get(i))
                .is_some_and(|file| file.language == "rust")
        };
        let mut by_name: HashMap<&str, Vec<u32>> = HashMap::new();
        for (index, symbol) in self.symbols.iter().enumerate() {
            check_budget()?;
            let id = u32::try_from(index).map_err(|_| "symbol id overflow".to_owned())?;
            if symbol.id != id {
                return Err(format!(
                    "symbol {index} has id {}, expected {id}",
                    symbol.id
                ));
            }
            if !symbol.name.is_empty() {
                let key = identifier_key(&symbol.name, is_rust(symbol.file_id));
                by_name.entry(key).or_default().push(id);
            }
        }

        let file_stems: Vec<Option<String>> = self
            .files
            .iter()
            .map(|file| file_stem_lower(&file.path))
            .collect();
        let mut import_tokens_by_file: HashMap<u32, HashSet<String>> = HashMap::new();
        for import in &self.imports {
            let tokens = import_tokens_by_file.entry(import.file_id).or_default();
            for token in import_identifier_tokens(&import.signature) {
                tokens.insert(token);
            }
        }

        let mut callee_offsets = Vec::with_capacity(symbol_count + 1);
        let mut callee_targets = Vec::new();
        callee_offsets.push(0u32);
        let mut targets = Vec::new();
        let mut candidates = Vec::new();

        for source in 0..symbol_count {
            check_budget()?;
            let source_id = u32::try_from(source).map_err(|_| "symbol id overflow".to_owned())?;
            let start = usize::try_from(self.raw_call_offsets[source]).unwrap_or(0);
            let end = usize::try_from(self.raw_call_offsets[source + 1]).unwrap_or(start);
            let source_file = self.symbols[source].file_id;
            let rust_source = is_rust(source_file);
            targets.clear();

            for name in self.raw_call_names.get(start..end).unwrap_or(&[]) {
                let Some(bucket) = by_name.get(identifier_key(name, rust_source)) else {
                    continue;
                };
                candidates.clear();
                let mut has_same_file = false;
                for &id in bucket {
                    check_budget()?;
                    let Some(target) = self.symbols.get(usize::try_from(id).unwrap_or(usize::MAX))
                    else {
                        continue;
                    };
                    if target.file_id == source_file {
                        has_same_file = true;
                        if id != source_id {
                            targets.push(id);
                        }
                    } else if target.name == *name || (rust_source && is_rust(target.file_id)) {
                        // Cross-language references still require the exact spelling.
                        candidates.push(id);
                    }
                }
                if has_same_file {
                    continue;
                }
                if candidates.len() <= MAX_CROSS_FILE_FANOUT {
                    targets.extend_from_slice(&candidates);
                    continue;
                }
                let Some(import_tokens) = import_tokens_by_file.get(&source_file) else {
                    continue;
                };
                for &id in &candidates {
                    check_budget()?;
                    let Some(cand_sym) = self.symbols.get(usize::try_from(id).unwrap_or(0)) else {
                        continue;
                    };
                    let cand_file = usize::try_from(cand_sym.file_id).unwrap_or(usize::MAX);
                    if let Some(Some(stem)) = file_stems.get(cand_file)
                        && import_tokens.contains(stem)
                    {
                        targets.push(id);
                    }
                }
            }

            targets.sort_unstable();
            targets.dedup();
            if targets.len() > MAX_EDGES_PER_SOURCE {
                targets.truncate(MAX_EDGES_PER_SOURCE);
            }
            callee_targets.extend_from_slice(&targets);
            let edge_len = u32::try_from(callee_targets.len())
                .map_err(|_| "call graph has too many edges".to_owned())?;
            callee_offsets.push(edge_len);
        }

        let mut rev_offsets = vec![0u32; symbol_count + 1];
        for &target in &callee_targets {
            let slot = usize::try_from(target)
                .ok()
                .and_then(|idx| idx.checked_add(1))
                .ok_or_else(|| "caller target index overflow".to_owned())?;
            if let Some(entry) = rev_offsets.get_mut(slot) {
                *entry = entry
                    .checked_add(1)
                    .ok_or_else(|| "call graph has too many edges".to_owned())?;
            }
        }
        for index in 0..symbol_count {
            let sum = rev_offsets[index]
                .checked_add(rev_offsets[index + 1])
                .ok_or_else(|| "call graph has too many edges".to_owned())?;
            rev_offsets[index + 1] = sum;
        }

        let mut next = rev_offsets.clone();
        let mut caller_sources = vec![0u32; callee_targets.len()];
        for source in 0..symbol_count {
            check_budget()?;
            let source_id = u32::try_from(source).map_err(|_| "symbol id overflow".to_owned())?;
            let start = usize::try_from(callee_offsets[source]).unwrap_or(0);
            let end = usize::try_from(callee_offsets[source + 1]).unwrap_or(start);
            for &target_id in callee_targets.get(start..end).unwrap_or(&[]) {
                let target = usize::try_from(target_id).unwrap_or(usize::MAX);
                let Some(next_slot) = next.get_mut(target) else {
                    return Err("caller target out of bounds".to_owned());
                };
                let slot = usize::try_from(*next_slot).unwrap_or(usize::MAX);
                let Some(dest) = caller_sources.get_mut(slot) else {
                    return Err("caller slot out of bounds".to_owned());
                };
                *dest = source_id;
                *next_slot = next_slot
                    .checked_add(1)
                    .ok_or_else(|| "call graph has too many edges".to_owned())?;
            }
        }

        self.callee_offsets = callee_offsets;
        self.callee_targets = callee_targets;
        self.caller_offsets = rev_offsets;
        self.caller_sources = caller_sources;
        Ok(())
    }

    /// Validate all CSR offsets, table lengths, and cross-references.
    ///
    /// # Errors
    /// Returns a descriptive validation error if any table invariant is violated.
    pub(crate) fn validate(&self) -> Result<(), String> {
        let symbol_count = self.symbols.len();
        for (index, file) in self.files.iter().enumerate() {
            if file.path.is_empty() {
                return Err(format!("file {index} has an empty path"));
            }
            if file.language.is_empty() {
                return Err(format!("file {} has an empty language", file.path));
            }
        }
        for (index, symbol) in self.symbols.iter().enumerate() {
            let expected_id =
                u32::try_from(index).map_err(|_| "call graph has too many symbols".to_owned())?;
            if symbol.id != expected_id {
                return Err(format!(
                    "symbol {index} has id {}, expected {expected_id}",
                    symbol.id
                ));
            }
            let file_idx = usize::try_from(symbol.file_id).unwrap_or(usize::MAX);
            if file_idx >= self.files.len() {
                return Err(format!(
                    "symbol {} references missing file {}",
                    symbol.name, symbol.file_id
                ));
            }
            if symbol.start_line == 0 || symbol.end_line < symbol.start_line {
                return Err(format!(
                    "symbol {} has invalid span {}..={}",
                    symbol.name, symbol.start_line, symbol.end_line
                ));
            }
        }
        for (index, import) in self.imports.iter().enumerate() {
            let file_idx = usize::try_from(import.file_id).unwrap_or(usize::MAX);
            if file_idx >= self.files.len() {
                return Err(format!(
                    "import {index} references missing file {}",
                    import.file_id
                ));
            }
        }
        validate_offsets(
            &self.raw_call_offsets,
            self.raw_call_names.len(),
            symbol_count,
            "raw call",
        )?;
        validate_offsets(
            &self.callee_offsets,
            self.callee_targets.len(),
            symbol_count,
            "callee",
        )?;
        validate_offsets(
            &self.caller_offsets,
            self.caller_sources.len(),
            symbol_count,
            "caller",
        )?;
        if self.callee_targets.len() != self.caller_sources.len() {
            return Err("callee and caller edge counts differ".to_owned());
        }
        for &target in &self.callee_targets {
            if usize::try_from(target).unwrap_or(usize::MAX) >= symbol_count {
                return Err(format!("callee target {target} out of bounds"));
            }
        }
        for &source in &self.caller_sources {
            if usize::try_from(source).unwrap_or(usize::MAX) >= symbol_count {
                return Err(format!("caller source {source} out of bounds"));
            }
        }
        Ok(())
    }

    /// Resolve a symbol name, optionally scoped to `file_filter`, returning actionable
    /// disambiguation or `"Did you mean"` hints on misses.
    ///
    /// # Errors
    /// Returns an error when the symbol is empty, missing, or ambiguous across multiple files.
    pub(crate) fn resolve_symbol(
        &self,
        name: &str,
        file_filter: Option<&str>,
        path_scope: Option<&str>,
    ) -> Result<u32, String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err("Symbol name must not be empty".to_owned());
        }
        let filter = file_filter.map(normalize_path_filter);
        // Only the shorthand file name may use suffix matching. A resolved
        // query path always refers to the exact file or subtree under the graph root.
        let in_scope = |path: &str| {
            path_scope.is_none_or(|root| std::path::Path::new(path).starts_with(root))
                && filter
                    .as_deref()
                    .is_none_or(|hint| path_matches_filter(path, hint))
        };
        let mut matches: Vec<(u32, &str, u32)> = Vec::new();
        for (idx, symbol) in self.symbols.iter().enumerate() {
            if symbol.kind == "impl" {
                continue;
            }
            let Some(file) = self
                .files
                .get(usize::try_from(symbol.file_id).unwrap_or(usize::MAX))
            else {
                continue;
            };
            let rust = file.language == "rust";
            if identifier_key(&symbol.name, rust) != identifier_key(trimmed, rust) {
                continue;
            }
            if !in_scope(&file.path) {
                continue;
            }
            let id = u32::try_from(idx).unwrap_or(u32::MAX);
            matches.push((id, file.path.as_str(), symbol.start_line));
        }

        match matches.len() {
            0 => {
                let candidates = self.symbols.iter().filter_map(|symbol| {
                    if symbol.kind == "impl" {
                        return None;
                    }
                    let file = self
                        .files
                        .get(usize::try_from(symbol.file_id).unwrap_or(usize::MAX))?;
                    if !in_scope(&file.path) {
                        return None;
                    }
                    Some(symbol.name.as_str())
                });
                let suggestions = suggest_names(candidates, trimmed);
                let base = match file_filter.or(path_scope) {
                    Some(file) => {
                        format!("Symbol '{trimmed}' not found in call graph for '{file}'")
                    }
                    None => format!("Symbol '{trimmed}' not found in call graph"),
                };
                if suggestions.is_empty() {
                    Err(base)
                } else {
                    let list = suggestions
                        .iter()
                        .map(|s| format!("`{s}`"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    Err(format!("{base}. Did you mean: {list}?"))
                }
            }
            1 => Ok(matches[0].0),
            _ => {
                matches.sort_by(|a, b| (a.1, a.2, a.0).cmp(&(b.1, b.2, b.0)));
                let locations = matches
                    .iter()
                    .take(8)
                    .map(|(_, path, line)| format!("{path}:{line}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                if filter.is_some() || path_scope.is_some() {
                    Err(format!(
                        "Symbol '{trimmed}' is still ambiguous ({locations})"
                    ))
                } else {
                    Err(format!(
                        "Symbol '{trimmed}' is ambiguous; scope with 'path' or '<file>::{trimmed}' (matches: {locations})"
                    ))
                }
            }
        }
    }
}

/// Up to three deterministic close symbol-name suggestions using `bounded_edit_distance`.
#[must_use]
pub(crate) fn suggest_names<'a>(
    names: impl IntoIterator<Item = &'a str>,
    query: &str,
) -> Vec<String> {
    let exact_query = query.trim();
    let query_lower = exact_query.to_ascii_lowercase();
    if query_lower.is_empty() {
        return Vec::new();
    }
    let query_len = query_lower.chars().count();
    let mut ranked: HashMap<&str, (u8, usize, usize)> = HashMap::new();

    for name in names {
        if name == exact_query {
            continue;
        }
        let cand_lower = name.to_ascii_lowercase();
        let cand_len = cand_lower.chars().count();
        let len_diff = query_len.abs_diff(cand_len);
        let rank = if cand_lower.starts_with(&query_lower)
            || (cand_len >= 2 && query_lower.starts_with(&cand_lower))
        {
            Some((0, len_diff, cand_len))
        } else if query_len.max(cand_len) >= 3 {
            let limit = (query_len.max(cand_len) / 4).clamp(1, 3);
            let dist = bounded_edit_distance(&query_lower, &cand_lower, limit);
            (dist <= limit).then_some((1, dist, len_diff))
        } else {
            None
        };
        if let Some(rank) = rank {
            ranked
                .entry(name)
                .and_modify(|prev| *prev = (*prev).min(rank))
                .or_insert(rank);
        }
    }

    let mut list: Vec<_> = ranked
        .into_iter()
        .map(|(name, rank)| (rank, name.to_ascii_lowercase(), name))
        .collect();
    list.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(b.2))
    });
    list.into_iter()
        .take(3)
        .map(|(_, _, name)| name.to_owned())
        .collect()
}

/// True when a symbol declaration is part of the externally visible API surface.
#[must_use]
pub(crate) fn is_public_symbol(meta: &SymbolMeta) -> bool {
    let sig = meta.signature.trim_start();
    let has = |needle: &str| identifiers(sig, meta.language == "rust").any(|token| token == needle);
    match meta.language.as_str() {
        "rust" => has("pub"),
        "python" => !meta.name.starts_with('_'),
        "go" => meta
            .name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_uppercase()),
        "java" | "kotlin" | "csharp" | "swift" => has("public"),
        "typescript" | "tsx" | "javascript" => has("export"),
        _ => false,
    }
}

/// True for type-like declarations forming schema or API contracts.
#[must_use]
pub(crate) fn is_type_declaration(kind: &str) -> bool {
    matches!(
        kind,
        "class" | "struct" | "enum" | "trait" | "interface" | "type" | "record" | "protocol"
    )
}

/// Keep Rust raw names whole so `r#pub` cannot act as a visibility modifier.
pub(super) fn identifiers(mut text: &str, rust: bool) -> impl Iterator<Item = &str> {
    let separator = |ch: char| !(ch.is_alphanumeric() || ch == '_');
    std::iter::from_fn(move || {
        let start = text.trim_start_matches(separator);
        if start.is_empty() {
            return None;
        }
        let body = identifier_key(start, rust);
        let tail = body.trim_start_matches(|ch| !separator(ch));
        text = tail;
        Some(&start[..start.len() - tail.len()])
    })
}

fn edge_slice<'a>(
    offsets: &[u32],
    targets: &'a [u32],
    symbol_count: usize,
    symbol_id: usize,
) -> Option<&'a [u32]> {
    let end_index = symbol_id.checked_add(1)?;
    if symbol_id >= symbol_count || end_index >= offsets.len() {
        return None;
    }
    let start = usize::try_from(*offsets.get(symbol_id)?).ok()?;
    let end = usize::try_from(*offsets.get(end_index)?).ok()?;
    if start > end || end > targets.len() {
        return None;
    }
    targets.get(start..end)
}

fn validate_offsets(
    offsets: &[u32],
    target_count: usize,
    symbol_count: usize,
    label: &str,
) -> Result<(), String> {
    let expected = symbol_count
        .checked_add(1)
        .ok_or_else(|| format!("{label} offset count overflow"))?;
    if offsets.len() != expected {
        return Err(format!(
            "{label} offsets length {} does not match {symbol_count} symbols",
            offsets.len()
        ));
    }
    let mut previous = 0u32;
    for (index, &offset) in offsets.iter().enumerate() {
        if index == 0 && offset != 0 {
            return Err(format!("{label} offsets must start at 0"));
        }
        if offset < previous {
            return Err(format!("{label} offsets are not monotonic at {index}"));
        }
        if usize::try_from(offset).unwrap_or(usize::MAX) > target_count {
            return Err(format!(
                "{label} offset {index} ({offset}) exceeds {target_count} entries"
            ));
        }
        previous = offset;
    }
    if usize::try_from(previous).unwrap_or(usize::MAX) != target_count {
        return Err(format!(
            "{label} offsets end at {previous} but found {target_count} entries"
        ));
    }
    Ok(())
}

fn file_stem_lower(path: &str) -> Option<String> {
    let name = path.rsplit('/').next()?;
    let stem = name.split('.').next()?;
    (stem.len() >= 2).then(|| stem.to_ascii_lowercase())
}

fn import_identifier_tokens(signature: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in signature.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            current.push(ch.to_ascii_lowercase());
        } else if !current.is_empty() {
            if current.len() >= 2 {
                tokens.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
        }
    }
    if current.len() >= 2 {
        tokens.push(current);
    }
    tokens
}

pub(crate) fn normalize_path_filter(input: &str) -> String {
    to_posix_path(std::path::Path::new(input))
        .trim_start_matches("./")
        .to_owned()
}

pub(crate) fn path_matches_filter(path: &str, filter: &str) -> bool {
    let clean = filter.trim_end_matches('/');
    if clean.is_empty() {
        return false;
    }
    path == clean
        || path.starts_with(&format!("{clean}/"))
        || path.ends_with(&format!("/{clean}"))
        || clean.ends_with(&format!("/{path}"))
}

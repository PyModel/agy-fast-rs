//! Incremental parallel pure-Rust CSR call-graph builder.
//!
//! Walks workspace code files respecting `.gitignore`, `O_NOFOLLOW`, and size caps,
//! reuses fingerprint-verified `ExtractedFile` entries for unchanged files, extracts only
//! changed/added files in parallel via `std::thread::scope`, and rebuilds CSR adjacency.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use indexmap::IndexMap;

use crate::utils::fs_utils::{
    DecodeTextBufferOptions, FileFingerprint, WalkOptions, WalkResult, decode_text_buffer,
    fingerprint_from_meta, read_regular_file_nofollow_bounded, to_posix_path, walk_files_sync,
};
use crate::utils::workspace_cache::{
    content_sha256, fingerprint_matches, is_racy_mtime, norm_cache_path, now_ms_u128,
};

use super::extract::{ExtractedFile, extract_file, language_for_path};
use super::schema::{CallGraph, GraphFile, GraphImport, GraphSymbol};

pub(crate) const MAX_INDEX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const MAX_GRAPH_FILES: usize = 12_000;
const MAX_GRAPH_DIRS: usize = 20_000;
const MAX_WORKERS: usize = 6;

/// Fingerprint-verified cached file extraction stored inside a workspace's graph state.
#[derive(Debug, Clone)]
pub(crate) struct CachedGraphFile {
    pub(crate) fingerprint: FileFingerprint,
    pub(crate) racy: bool,
    pub(crate) content_hash: [u8; 32],
    pub(crate) extracted: ExtractedFile,
    pub(crate) approx_bytes: usize,
}

/// Summary of an incremental workspace call-graph refresh.
pub(crate) struct BuiltWorkspaceGraph {
    pub(crate) files: IndexMap<String, CachedGraphFile>,
    pub(crate) graph: CallGraph,
    pub(crate) truncated: bool,
    pub(crate) approx_bytes: usize,
}

struct ExtractTask {
    file_key: String,
    rel_path: String,
    abs_path: PathBuf,
    language: &'static str,
    fp: FileFingerprint,
    racy_cached: Option<([u8; 32], CachedGraphFile)>,
}

fn walk_sources(root: &Path, timeout_ms: u64) -> WalkResult {
    walk_files_sync(
        root,
        &WalkOptions {
            max_files: MAX_GRAPH_FILES,
            max_dirs: Some(MAX_GRAPH_DIRS),
            respect_gitignore: true,
            require_git_for_gitignore: true,
            ignore_boundary_root: Some(root),
            include_hidden: false,
            timeout_ms: Some(timeout_ms.min(12_000)),
            ..WalkOptions::default()
        },
    )
}

/// An edit can race with changes outside the server. Validate the source set and
/// bytes once per edit batch, without rebuilding the graph or holding its lock.
pub(super) fn matches_workspace(root: &Path, graph: &CallGraph, deadline: Instant) -> bool {
    let remaining_ms = u64::try_from(
        deadline
            .saturating_duration_since(Instant::now())
            .as_millis(),
    )
    .unwrap_or(u64::MAX);
    if remaining_ms == 0 {
        return false;
    }
    let walked = walk_sources(root, remaining_ms);
    if walked.truncated
        || walked.timed_out
        || walked.dirs_truncated
        || walked.permission_denied_count > 0
    {
        return false;
    }
    let mut remaining = 8 * 1024 * 1024_u64;
    let mut files: HashMap<_, _> = graph
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.hash.as_str()))
        .collect();
    for rel in &walked.files {
        if Instant::now() >= deadline {
            return false;
        }
        let path = to_posix_path(Path::new(rel));
        if language_for_path(&path).is_none() {
            continue;
        }
        let Some(expected) = files.remove(path.as_str()) else {
            return false;
        };
        let Ok(bytes) = read_regular_file_nofollow_bounded(
            &root.join(rel),
            remaining.min(MAX_INDEX_FILE_BYTES),
            false,
        ) else {
            return false;
        };
        if hex::encode(content_sha256(&bytes)) != expected {
            return false;
        }
        remaining = remaining.saturating_sub(bytes.len() as u64);
    }
    files.is_empty() && Instant::now() < deadline
}

/// Incrementally build or refresh a workspace's `CallGraph`.
///
/// Returns `Ok(None)` when `existing` was supplied, `dirty_files` was empty, and every
/// source file on disk matched the cached fingerprints with zero additions or deletions.
///
/// # Errors
/// Returns an error if CSR edge assembly fails.
pub(crate) fn build_or_refresh_workspace_graph(
    root: &Path,
    existing: Option<&IndexMap<String, CachedGraphFile>>,
    dirty_files: &HashSet<String>,
    timeout_ms: u64,
) -> Result<Option<BuiltWorkspaceGraph>, String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    let walked = walk_sources(root, timeout_ms);
    let mut truncated = walked.truncated
        || walked.timed_out
        || walked.dirs_truncated
        || walked.permission_denied_count > 0;

    let now = now_ms_u128();
    let mut reused: HashMap<String, CachedGraphFile> = HashMap::new();
    let mut tasks: Vec<ExtractTask> = Vec::new();
    let mut current_keys: HashSet<String> = HashSet::new();

    for rel in &walked.files {
        if Instant::now() >= deadline {
            truncated = true;
            break;
        }
        let rel_posix = to_posix_path(Path::new(rel));
        let Some(language) = language_for_path(&rel_posix) else {
            continue;
        };
        let abs_path = root.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&abs_path) else {
            truncated = true;
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_INDEX_FILE_BYTES {
            truncated = true;
            continue;
        }
        let fp = fingerprint_from_meta(&meta);
        let file_key = norm_cache_path(&abs_path);
        current_keys.insert(file_key.clone());

        let is_dirty = dirty_files.contains(&file_key);
        if !is_dirty
            && let Some(prev) = existing.and_then(|map| map.get(&file_key))
            && fingerprint_matches(prev.fingerprint, fp)
            && prev.extracted.rel_path == rel_posix
        {
            if !prev.racy && !is_racy_mtime(fp, now) {
                reused.insert(file_key, prev.clone());
                continue;
            }
            tasks.push(ExtractTask {
                file_key,
                rel_path: rel_posix,
                abs_path,
                language,
                fp,
                racy_cached: Some((prev.content_hash, prev.clone())),
            });
            continue;
        }

        tasks.push(ExtractTask {
            file_key,
            rel_path: rel_posix,
            abs_path,
            language,
            fp,
            racy_cached: None,
        });
    }

    let deleted_any = existing.is_some_and(|map| map.keys().any(|k| !current_keys.contains(k)));
    if !truncated
        && existing.is_some()
        && dirty_files.is_empty()
        && !deleted_any
        && tasks.is_empty()
    {
        return Ok(None);
    }

    let (extracted_entries, any_racy_changed) = run_extract_tasks(&tasks, deadline);
    // A worker may skip queued files after a deadline, a read error or a failed join.
    // Never return the previous graph as complete when validation was partial.
    truncated |= extracted_entries.len() != tasks.len();
    if !truncated
        && existing.is_some()
        && dirty_files.is_empty()
        && !deleted_any
        && !any_racy_changed
        && tasks.iter().all(|t| t.racy_cached.is_some())
    {
        return Ok(None);
    }

    for (key, entry) in extracted_entries {
        reused.insert(key, entry);
    }

    let mut ordered: Vec<(String, CachedGraphFile)> = reused.into_iter().collect();
    ordered.sort_by(|(_, a), (_, b)| a.extracted.rel_path.cmp(&b.extracted.rel_path));

    let graph = assemble_call_graph(ordered.iter().map(|(_, entry)| &entry.extracted), &|| {
        if Instant::now() >= deadline {
            return Err("call graph assembly deadline exceeded".to_owned());
        }
        Ok(())
    })?;
    let files_bytes: usize = ordered.iter().map(|(_, entry)| entry.approx_bytes).sum();
    let approx_bytes = files_bytes.saturating_add(graph.approx_bytes());
    let files: IndexMap<String, CachedGraphFile> = ordered.into_iter().collect();

    Ok(Some(BuiltWorkspaceGraph {
        files,
        graph,
        truncated,
        approx_bytes,
    }))
}

fn run_extract_tasks(
    tasks: &[ExtractTask],
    deadline: Instant,
) -> (Vec<(String, CachedGraphFile)>, bool) {
    if tasks.is_empty() {
        return (Vec::new(), false);
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get().min(MAX_WORKERS))
        .min(tasks.len());
    if workers <= 1 {
        return extract_chunk(tasks, deadline);
    }

    let chunk_size = tasks.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles: Vec<_> = tasks
            .chunks(chunk_size)
            .map(|chunk| scope.spawn(move || extract_chunk(chunk, deadline)))
            .collect();
        let mut results = Vec::with_capacity(tasks.len());
        let mut any_changed = false;
        for handle in handles {
            if let Ok((part, changed)) = handle.join() {
                results.extend(part);
                any_changed |= changed;
            }
        }
        (results, any_changed)
    })
}

fn extract_chunk(
    tasks: &[ExtractTask],
    deadline: Instant,
) -> (Vec<(String, CachedGraphFile)>, bool) {
    let mut out = Vec::with_capacity(tasks.len());
    let mut any_changed = false;
    let now = now_ms_u128();

    for task in tasks {
        if Instant::now() >= deadline {
            break;
        }
        let Ok(bytes) =
            read_regular_file_nofollow_bounded(&task.abs_path, MAX_INDEX_FILE_BYTES, false)
        else {
            continue;
        };
        let hash = content_sha256(&bytes);
        if let Some((expected_hash, ref cached)) = task.racy_cached
            && hash == expected_hash
        {
            out.push((task.file_key.clone(), cached.clone()));
            continue;
        }
        any_changed = true;
        let Some(extracted) = extract_source(
            &task.abs_path.display().to_string(),
            &task.rel_path,
            task.language,
            hash,
            &bytes,
            &|| Instant::now() >= deadline,
        ) else {
            continue;
        };
        let approx_bytes = extracted.approx_bytes().saturating_add(96);
        out.push((
            task.file_key.clone(),
            CachedGraphFile {
                fingerprint: task.fp,
                racy: is_racy_mtime(task.fp, now),
                content_hash: hash,
                extracted,
                approx_bytes,
            },
        ));
    }

    (out, any_changed)
}

pub(crate) fn extract_source(
    label: &str,
    rel_path: &str,
    language: &str,
    hash: [u8; 32],
    bytes: &[u8],
    expired: &dyn Fn() -> bool,
) -> Option<ExtractedFile> {
    let decoded = decode_text_buffer(
        bytes,
        &DecodeTextBufferOptions {
            decode_utf16: true,
            allow_legacy_encoding: true,
            file_path: Some(label),
        },
    )
    .ok()?;
    let lines: Vec<String> = decoded
        .content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
        .collect();
    extract_file(
        label,
        rel_path,
        language,
        hex::encode(hash),
        &lines,
        expired,
    )
}

pub(crate) fn assemble_call_graph<'a>(
    entries: impl ExactSizeIterator<Item = &'a ExtractedFile>,
    check_budget: &dyn Fn() -> Result<(), String>,
) -> Result<CallGraph, String> {
    let mut files = Vec::with_capacity(entries.len());
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    let mut raw_call_offsets = vec![0u32];
    let mut raw_call_names = Vec::new();

    for (file_idx, ex) in entries.enumerate() {
        check_budget()?;
        let file_id =
            u32::try_from(file_idx).map_err(|_| "too many files in call graph".to_owned())?;
        files.push(GraphFile {
            path: ex.rel_path.clone(),
            language: ex.language.clone(),
            line_count: ex.line_count,
            hash: ex.hash_hex.clone(),
        });
        for (line, sig) in &ex.imports {
            imports.push(GraphImport {
                file_id,
                line: *line,
                signature: sig.clone(),
            });
        }
        for sym in &ex.symbols {
            check_budget()?;
            let sym_id = u32::try_from(symbols.len())
                .map_err(|_| "too many symbols in call graph".to_owned())?;
            symbols.push(GraphSymbol {
                id: sym_id,
                file_id,
                kind: sym.kind.clone(),
                is_inline_test: sym.is_inline_test,
                name: sym.name.clone(),
                signature: sym.signature.clone(),
                start_line: sym.start_line,
                end_line: sym.end_line,
            });
            raw_call_names.extend(sym.raw_calls.iter().cloned());
            let offset = u32::try_from(raw_call_names.len())
                .map_err(|_| "too many raw calls in call graph".to_owned())?;
            raw_call_offsets.push(offset);
        }
    }

    let mut graph = CallGraph::new(files, symbols, imports, raw_call_offsets, raw_call_names);
    graph.rebuild_edges(check_budget)?;
    check_budget()?;
    graph.validate()?;
    Ok(graph)
}

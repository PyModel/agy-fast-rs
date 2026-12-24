//! Bounded (`<= 16 MiB`) fingerprint-validated workspace chunk cache for BM25 ranking.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use indexmap::IndexMap;

use crate::tools::batch_search::dedup::has_generated_header;
use crate::utils::fs_utils::{
    DecodeTextBufferOptions, FileFingerprint, decode_text_buffer, fingerprint_from_meta,
    is_likely_binary, read_regular_file_nofollow_bounded,
};
use crate::utils::workspace_cache::{
    content_sha256, fingerprint_matches, get_cached_outline_with_hash, is_racy_mtime, lock_recover,
    norm_cache_path, now_ms_u128, set_cached_outline_with_hash,
};

use super::{CachedBm25Chunk, chunk_file_for_bm25_with_symbols};

const MAX_INDEXABLE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_BM25_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CACHED_WORKSPACES: usize = 8;

#[derive(Debug, Clone)]
struct CachedBm25File {
    fingerprint: FileFingerprint,
    racy: bool,
    content_hash: [u8; 32],
    chunks: Arc<[CachedBm25Chunk]>,
    approx_bytes: usize,
}

#[derive(Default)]
struct WorkspaceBm25Cache {
    files: IndexMap<String, CachedBm25File>,
    total_bytes: usize,
}

impl WorkspaceBm25Cache {
    fn evict_to_budget(&mut self, max_bytes: usize) {
        while self.total_bytes > max_bytes {
            let Some((_, removed)) = self.files.shift_remove_index(0) else {
                self.total_bytes = 0;
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
        }
    }

    fn insert(&mut self, key: String, entry: CachedBm25File) {
        if let Some(prev) = self.files.shift_remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.approx_bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(entry.approx_bytes);
        self.files.insert(key, entry);
        self.evict_to_budget(MAX_BM25_CACHE_BYTES);
    }

    fn remove(&mut self, key: &str) {
        if let Some(prev) = self.files.shift_remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.approx_bytes);
        }
    }
}

#[derive(Default)]
struct GlobalBm25Cache {
    workspaces: IndexMap<String, WorkspaceBm25Cache>,
    total_bytes: usize,
}

impl GlobalBm25Cache {
    fn enforce_global_budget(&mut self) {
        while self.workspaces.len() > MAX_CACHED_WORKSPACES {
            let Some((_, evicted)) = self.workspaces.shift_remove_index(0) else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.total_bytes);
        }
        while self.total_bytes > MAX_BM25_CACHE_BYTES {
            let Some((root_key, mut ws)) = self.workspaces.shift_remove_index(0) else {
                self.total_bytes = 0;
                break;
            };
            let old_bytes = ws.total_bytes;
            let excess = self.total_bytes.saturating_sub(MAX_BM25_CACHE_BYTES);
            let target = old_bytes.saturating_sub(excess);
            ws.evict_to_budget(target);
            self.total_bytes = self
                .total_bytes
                .saturating_sub(old_bytes.saturating_sub(ws.total_bytes));
            if !ws.files.is_empty() {
                self.workspaces.insert(root_key, ws);
            }
        }
    }
}

static BM25_CACHE: LazyLock<Mutex<GlobalBm25Cache>> =
    LazyLock::new(|| Mutex::new(GlobalBm25Cache::default()));

/// Evict BM25 cached chunks for files written by `apply_edits`.
pub(crate) fn invalidate_paths(paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let keys: Vec<String> = paths.iter().map(|p| norm_cache_path(p)).collect();
    let mut cache = lock_recover(&BM25_CACHE);
    let mut freed = 0usize;
    for ws in cache.workspaces.values_mut() {
        let before = ws.total_bytes;
        for key in &keys {
            ws.remove(key);
            if cfg!(target_os = "macos") {
                let lower = key.to_lowercase();
                let matches: Vec<String> = ws
                    .files
                    .keys()
                    .filter(|k| k.to_lowercase() == lower)
                    .cloned()
                    .collect();
                for matched in matches {
                    ws.remove(&matched);
                }
            }
        }
        freed = freed.saturating_add(before.saturating_sub(ws.total_bytes));
    }
    cache.total_bytes = cache.total_bytes.saturating_sub(freed);
}

/// Prune entries under `root` whose files disappeared during a full workspace walk.
pub(crate) fn prune_missing_files(root: &Path, live_abs_paths: &HashSet<String>) {
    let root_key = norm_cache_path(root);
    let mut cache = lock_recover(&BM25_CACHE);
    let Some(ws) = cache.workspaces.get_mut(&root_key) else {
        return;
    };
    let stale: Vec<String> = ws
        .files
        .keys()
        .filter(|key| !live_abs_paths.contains(key.as_str()))
        .cloned()
        .collect();
    if stale.is_empty() {
        return;
    }
    let before = ws.total_bytes;
    for key in stale {
        ws.remove(&key);
    }
    let freed = before.saturating_sub(ws.total_bytes);
    cache.total_bytes = cache.total_bytes.saturating_sub(freed);
}

/// Clear all in-memory BM25 caches across workspaces.
pub(crate) fn clear_cache() {
    let mut cache = lock_recover(&BM25_CACHE);
    cache.workspaces.clear();
    cache.total_bytes = 0;
}

/// Extract or reuse cached BM25 chunks (zero-clone `Arc` slice) for `(abs_path, rel_path)`
/// under `root`. Returns `None` for unreadable, oversized, binary, or non-regular files.
pub(crate) fn load_or_index_file_chunks_arc(
    root: &Path,
    abs_path: &Path,
    rel_path: &str,
) -> Option<Arc<[CachedBm25Chunk]>> {
    let meta = std::fs::symlink_metadata(abs_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_INDEXABLE_FILE_BYTES {
        return None;
    }
    let fp = fingerprint_from_meta(&meta);
    let root_key = norm_cache_path(root);
    let file_key = norm_cache_path(abs_path);
    let now = now_ms_u128();

    let cached_candidate = {
        let cache = lock_recover(&BM25_CACHE);
        cache
            .workspaces
            .get(&root_key)
            .and_then(|ws| ws.files.get(&file_key))
            .filter(|entry| fingerprint_matches(entry.fingerprint, fp))
            .map(|entry| (entry.racy, entry.content_hash, Arc::clone(&entry.chunks)))
    };

    if let Some((was_racy, cached_hash, chunks)) = cached_candidate {
        if !was_racy && !is_racy_mtime(fp, now) {
            return Some(chunks);
        }
        let bytes =
            read_regular_file_nofollow_bounded(abs_path, MAX_INDEXABLE_FILE_BYTES, false).ok()?;
        if content_sha256(&bytes) == cached_hash {
            return Some(chunks);
        }
        let rebuilt = build_file_entry(abs_path, rel_path, fp, &bytes)?;
        let out = Arc::clone(&rebuilt.chunks);
        store_file_entry(&root_key, file_key, rebuilt);
        return Some(out);
    }

    let bytes =
        read_regular_file_nofollow_bounded(abs_path, MAX_INDEXABLE_FILE_BYTES, false).ok()?;
    let built = build_file_entry(abs_path, rel_path, fp, &bytes)?;
    let out = Arc::clone(&built.chunks);
    store_file_entry(&root_key, file_key, built);
    Some(out)
}

fn store_file_entry(root_key: &str, file_key: String, entry: CachedBm25File) {
    let mut cache = lock_recover(&BM25_CACHE);
    let mut ws = cache.workspaces.shift_remove(root_key).unwrap_or_default();
    let before = ws.total_bytes;
    ws.insert(file_key, entry);
    let after = ws.total_bytes;
    cache.total_bytes = cache
        .total_bytes
        .saturating_sub(before)
        .saturating_add(after);
    cache.workspaces.insert(root_key.to_owned(), ws);
    cache.enforce_global_budget();
}

fn build_file_entry(
    abs_path: &Path,
    rel_path: &str,
    fp: FileFingerprint,
    bytes: &[u8],
) -> Option<CachedBm25File> {
    if is_likely_binary(bytes) {
        return None;
    }
    let label = abs_path.display().to_string();
    let decoded = decode_text_buffer(
        bytes,
        &DecodeTextBufferOptions {
            decode_utf16: true,
            allow_legacy_encoding: true,
            file_path: Some(&label),
        },
    )
    .ok()?;
    let lines: Vec<String> = decoded
        .content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
        .collect();
    if lines.is_empty() {
        return None;
    }

    let content_hash = content_sha256(bytes);
    let symbols =
        if let Some(cached) = get_cached_outline_with_hash(abs_path, fp, Some(content_hash)) {
            cached.symbols
        } else {
            let extracted = crate::outliners::extract_symbols_from_lines(&label, &lines);
            if !decoded.content.contains('\u{FFFD}') {
                set_cached_outline_with_hash(
                    abs_path,
                    fp,
                    lines.len(),
                    decoded.encoding,
                    extracted.clone(),
                    Some(content_hash),
                );
            }
            extracted
        };

    let generated_header = has_generated_header(rel_path, &decoded.content);
    let chunks_vec = chunk_file_for_bm25_with_symbols(rel_path, &lines, symbols, generated_header);
    let approx_bytes: usize = chunks_vec.iter().map(CachedBm25Chunk::approx_bytes).sum();
    Some(CachedBm25File {
        fingerprint: fp,
        racy: is_racy_mtime(fp, now_ms_u128()),
        content_hash,
        chunks: Arc::from(chunks_vec),
        approx_bytes: approx_bytes.saturating_add(128),
    })
}

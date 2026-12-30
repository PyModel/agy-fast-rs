//! Bounded (`<= 16 MiB`) fingerprint-validated workspace chunk cache for BM25 ranking.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use indexmap::IndexMap;

use crate::tools::batch_search::dedup::has_generated_header;
use crate::utils::fs_utils::{
    DecodeTextBufferOptions, FileFingerprint, decode_text_buffer, detect_utf16_bom,
    fingerprint_from_meta, is_likely_binary, open_regular_file_sync,
    read_regular_file_nofollow_bounded,
};
use crate::utils::workspace_cache::{
    content_sha256, fingerprint_matches, get_cached_outline_with_hash, is_racy_mtime, lock_recover,
    norm_cache_path, now_ms_u128, set_cached_outline_with_hash,
};

use super::{CachedBm25Chunk, chunk_file_for_bm25_with_symbols};

const MAX_INDEXABLE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_BM25_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CACHED_WORKSPACES: usize = 8;

/// Detailed outcome of loading or indexing one candidate file for BM25 ranking.
#[derive(Debug, Clone)]
pub(crate) enum Bm25LoadOutcome {
    Loaded {
        chunks: Arc<[CachedBm25Chunk]>,
        approx_bytes: usize,
    },
    Binary,
    SkippedOversized,
    SkippedSymlink,
    SkippedPermissionDenied,
    SkippedUnreadable,
}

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

fn invalidate_workspace_keys(
    ws: &mut WorkspaceBm25Cache,
    keys: &[String],
    lower_keys: &HashSet<String>,
    case_insensitive: bool,
) -> usize {
    let before = ws.total_bytes;
    for key in keys {
        ws.remove(key);
    }
    if case_insensitive && !ws.files.is_empty() {
        let matches: Vec<String> = ws
            .files
            .keys()
            .filter(|k| lower_keys.contains(&k.to_lowercase()))
            .cloned()
            .collect();
        for matched in matches {
            ws.remove(&matched);
        }
    }
    before.saturating_sub(ws.total_bytes)
}

/// Evict BM25 cached chunks for files written by `apply_edits`.
pub(crate) fn invalidate_paths(paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let keys: Vec<String> = paths.iter().map(|p| norm_cache_path(p)).collect();
    let case_insensitive = cfg!(target_os = "macos");
    let lower_keys: HashSet<String> = if case_insensitive {
        keys.iter().map(|k| k.to_lowercase()).collect()
    } else {
        HashSet::new()
    };
    let mut cache = lock_recover(&BM25_CACHE);
    let mut freed = 0usize;
    for ws in cache.workspaces.values_mut() {
        freed = freed.saturating_add(invalidate_workspace_keys(
            ws,
            &keys,
            &lower_keys,
            case_insensitive,
        ));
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

fn promote_entry_lru(cache: &mut GlobalBm25Cache, root_key: &str, file_key: &str) {
    let Some(ws_idx) = cache.workspaces.get_index_of(root_key) else {
        return;
    };
    let last_ws = cache.workspaces.len().saturating_sub(1);
    if ws_idx != last_ws {
        cache.workspaces.move_index(ws_idx, last_ws);
    }
    if let Some((_, ws)) = cache.workspaces.get_index_mut(last_ws)
        && let Some(file_idx) = ws.files.get_index_of(file_key)
    {
        let last_file = ws.files.len().saturating_sub(1);
        if file_idx != last_file {
            ws.files.move_index(file_idx, last_file);
        }
    }
}

/// Extract or reuse cached BM25 chunks for `(abs_path, rel_path)` under `root`,
/// preserving the distinction between binaries, searchable text and unreadable candidates.
pub(crate) fn load_or_index_file_chunks_detailed(
    root: &Path,
    abs_path: &Path,
    rel_path: &str,
) -> Bm25LoadOutcome {
    let meta = match std::fs::symlink_metadata(abs_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return Bm25LoadOutcome::SkippedPermissionDenied;
        }
        Err(_) => return Bm25LoadOutcome::SkippedUnreadable,
    };
    if meta.file_type().is_symlink() {
        return Bm25LoadOutcome::SkippedSymlink;
    }
    if !meta.is_file() {
        return Bm25LoadOutcome::SkippedUnreadable;
    }
    if meta.len() > MAX_INDEXABLE_FILE_BYTES {
        return Bm25LoadOutcome::SkippedOversized;
    }
    load_or_index_in(
        &BM25_CACHE,
        root,
        abs_path,
        rel_path,
        fingerprint_from_meta(&meta),
        now_ms_u128(),
    )
}

fn load_or_index_in(
    cache_store: &Mutex<GlobalBm25Cache>,
    root: &Path,
    abs_path: &Path,
    rel_path: &str,
    fp: FileFingerprint,
    now: u128,
) -> Bm25LoadOutcome {
    let root_key = norm_cache_path(root);
    let file_key = norm_cache_path(abs_path);

    let cached_candidate = lock_recover(cache_store)
        .workspaces
        .get(&root_key)
        .and_then(|ws| ws.files.get(&file_key))
        .filter(|entry| fingerprint_matches(entry.fingerprint, fp))
        .cloned();

    if let Some(cached) = &cached_candidate
        && !cached.racy
        && !is_racy_mtime(fp, now)
    {
        // An ACL change on Windows need not change any fingerprint field.
        // Check read access and identity on the opened file outside the mutex.
        return match open_regular_file_sync(abs_path, true) {
            Ok((_file, meta)) if fingerprint_matches(fp, fingerprint_from_meta(&meta)) => {
                validated_hit(cache_store, &root_key, &file_key, cached, now)
            }
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                Bm25LoadOutcome::SkippedPermissionDenied
            }
            _ => Bm25LoadOutcome::SkippedUnreadable,
        };
    }

    let bytes = match read_regular_file_nofollow_bounded(abs_path, MAX_INDEXABLE_FILE_BYTES, false)
    {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return Bm25LoadOutcome::SkippedPermissionDenied;
        }
        Err(_) => return Bm25LoadOutcome::SkippedUnreadable,
    };
    if let Some(cached) = &cached_candidate
        && content_sha256(&bytes) == cached.content_hash
    {
        return validated_hit(cache_store, &root_key, &file_key, cached, now);
    }
    match build_file_entry(abs_path, rel_path, fp, &bytes, now) {
        BuildFileOutcome::Built(built) => {
            let out = Arc::clone(&built.chunks);
            let out_bytes = built.approx_bytes;
            store_file_entry(cache_store, &root_key, file_key, built);
            Bm25LoadOutcome::Loaded {
                chunks: out,
                approx_bytes: out_bytes,
            }
        }
        BuildFileOutcome::Binary => Bm25LoadOutcome::Binary,
        BuildFileOutcome::Unreadable => Bm25LoadOutcome::SkippedUnreadable,
    }
}

fn validated_hit(
    cache_store: &Mutex<GlobalBm25Cache>,
    root_key: &str,
    file_key: &str,
    cached: &CachedBm25File,
    now: u128,
) -> Bm25LoadOutcome {
    // A concurrent invalidation or replacement must not promote a different entry.
    let mut cache = lock_recover(cache_store);
    if let Some(entry) = cache
        .workspaces
        .get_mut(root_key)
        .and_then(|ws| ws.files.get_mut(file_key))
        && Arc::ptr_eq(&entry.chunks, &cached.chunks)
    {
        if entry.racy && !is_racy_mtime(entry.fingerprint, now) {
            entry.racy = false;
        }
        promote_entry_lru(&mut cache, root_key, file_key);
    }
    Bm25LoadOutcome::Loaded {
        chunks: Arc::clone(&cached.chunks),
        approx_bytes: cached.approx_bytes,
    }
}

enum BuildFileOutcome {
    Built(CachedBm25File),
    Binary,
    Unreadable,
}

fn store_file_entry(
    cache_store: &Mutex<GlobalBm25Cache>,
    root_key: &str,
    file_key: String,
    entry: CachedBm25File,
) {
    let mut cache = lock_recover(cache_store);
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
    now: u128,
) -> BuildFileOutcome {
    let label = abs_path.display().to_string();
    let decoded = match decode_text_buffer(
        bytes,
        &DecodeTextBufferOptions {
            decode_utf16: true,
            allow_legacy_encoding: true,
            file_path: Some(&label),
        },
    ) {
        Ok(decoded) => decoded,
        Err(_) if detect_utf16_bom(bytes).is_none() && is_likely_binary(bytes) => {
            return BuildFileOutcome::Binary;
        }
        Err(_) => return BuildFileOutcome::Unreadable,
    };
    let lines: Vec<String> = decoded
        .content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
        .collect();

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
    let chunks_vec =
        chunk_file_for_bm25_with_symbols(rel_path, &lines, symbols, generated_header, content_hash);
    let approx_bytes: usize = chunks_vec.iter().map(CachedBm25Chunk::approx_bytes).sum();
    BuildFileOutcome::Built(CachedBm25File {
        fingerprint: fp,
        racy: is_racy_mtime(fp, now),
        content_hash,
        chunks: Arc::from(chunks_vec),
        approx_bytes: approx_bytes.saturating_add(std::mem::size_of::<CachedBm25File>()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bm25_cache_promotes_entries_on_hit_and_clears_racy_after_window()
    -> Result<(), Box<dyn std::error::Error>> {
        // Other tests may clear the process cache during timestamp validation.
        let cache_store = Mutex::new(GlobalBm25Cache::default());
        let tmp = tempfile::tempdir()?;
        let file_a = tmp.path().join("a.rs");
        let file_b = tmp.path().join("b.rs");
        std::fs::write(&file_a, "pub fn alpha_lru_probe() {}\n")?;
        std::fs::write(&file_b, "pub fn beta_lru_probe() {}\n")?;

        let fp_a = fingerprint_from_meta(&std::fs::symlink_metadata(&file_a)?);
        let fp_b = fingerprint_from_meta(&std::fs::symlink_metadata(&file_b)?);
        let start = fp_a.mtime_ms;
        assert!(matches!(
            load_or_index_in(&cache_store, tmp.path(), &file_a, "a.rs", fp_a, start),
            Bm25LoadOutcome::Loaded { .. }
        ));
        assert!(matches!(
            load_or_index_in(&cache_store, tmp.path(), &file_b, "b.rs", fp_b, start),
            Bm25LoadOutcome::Loaded { .. }
        ));

        let root_key = norm_cache_path(tmp.path());
        let key_a = norm_cache_path(&file_a);
        let key_b = norm_cache_path(&file_b);

        let bytes_before = {
            let cache = lock_recover(&cache_store);
            let ws = cache
                .workspaces
                .get(&root_key)
                .ok_or("missing workspace entry")?;
            let keys: Vec<&str> = ws.files.keys().map(String::as_str).collect();
            assert_eq!(keys, vec![key_a.as_str(), key_b.as_str()]);
            assert!(ws.files.get(&key_a).ok_or("missing file_a entry")?.racy);
            cache.total_bytes
        };

        assert!(matches!(
            load_or_index_in(&cache_store, tmp.path(), &file_a, "a.rs", fp_a, start + 251),
            Bm25LoadOutcome::Loaded { .. }
        ));
        {
            let cache = lock_recover(&cache_store);
            assert_eq!(cache.total_bytes, bytes_before);
            let ws = cache
                .workspaces
                .get(&root_key)
                .ok_or("missing workspace entry")?;
            let keys: Vec<&str> = ws.files.keys().map(String::as_str).collect();
            assert_eq!(
                keys,
                vec![key_b.as_str(), key_a.as_str()],
                "hitting file_a must promote it to MRU position"
            );
            let entry_a = ws.files.get(&key_a).ok_or("missing file_a entry")?;
            assert!(
                !entry_a.racy,
                "racy flag must clear after hash validation outside the 250ms window"
            );
        }
        Ok(())
    }

    #[test]
    fn stable_bm25_hit_requires_a_readable_file() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("a.rs");
        std::fs::write(&path, "pub fn alpha_probe() {}\n")?;
        let fp = fingerprint_from_meta(&std::fs::symlink_metadata(&path)?);
        let cache_store = Mutex::new(GlobalBm25Cache::default());
        let lookup = || {
            load_or_index_in(
                &cache_store,
                tmp.path(),
                &path,
                "a.rs",
                fp,
                fp.mtime_ms + 251,
            )
        };
        let Bm25LoadOutcome::Loaded { chunks: first, .. } = lookup() else {
            return Err("initial load failed".into());
        };
        let Bm25LoadOutcome::Loaded { chunks: second, .. } = lookup() else {
            return Err("stable hit failed".into());
        };
        assert!(Arc::ptr_eq(&first, &second));

        // Keep the stat result fixed, as with an ACL change on Windows.
        #[cfg(unix)]
        if rustix::process::geteuid().as_raw() != 0 {
            use std::os::unix::fs::PermissionsExt;
            let original = std::fs::metadata(&path)?.permissions();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))?;
            let denied = lookup();
            std::fs::set_permissions(&path, original)?;
            assert!(matches!(denied, Bm25LoadOutcome::SkippedPermissionDenied));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _exclusive = std::fs::File::options()
                .read(true)
                .share_mode(0)
                .open(&path)?;
            assert!(matches!(lookup(), Bm25LoadOutcome::SkippedUnreadable));
        }
        std::fs::rename(&path, tmp.path().join("moved.rs"))?;
        assert!(
            matches!(lookup(), Bm25LoadOutcome::SkippedUnreadable),
            "a matching fingerprint alone must not authorize cached contents"
        );
        std::fs::write(&path, "pub fn different_source_probe() {}\n")?;
        assert!(
            matches!(lookup(), Bm25LoadOutcome::SkippedUnreadable),
            "a replacement between stat and open must not return the old chunks"
        );
        Ok(())
    }

    #[test]
    fn bm25_cache_decodes_utf16_bom_files() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("utf16_notes.txt");
        let text = "UTF-16 deployment constellation beacon\n";
        let mut bytes = vec![0xFFu8, 0xFEu8];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(&path, &bytes)?;

        let outcome = load_or_index_file_chunks_detailed(tmp.path(), &path, "utf16_notes.txt");
        let Bm25LoadOutcome::Loaded { chunks, .. } = outcome else {
            return Err(format!("expected Loaded for UTF-16 BOM text, got {outcome:?}").into());
        };
        assert!(
            chunks
                .iter()
                .any(|c| c.term_weights.iter().any(|(t, _)| t == "constellation")),
            "UTF-16 BOM text must be tokenized into BM25 chunks"
        );
        Ok(())
    }

    #[test]
    fn case_insensitive_invalidation_removes_matching_keys_in_single_pass() {
        let make_entry = |bytes: usize| CachedBm25File {
            fingerprint: FileFingerprint {
                mtime_ms: 1,
                ctime_ms: 1,
                mtime_nsec: 0,
                ctime_nsec: 0,
                size: 1,
                ino: 0,
                dev: 0,
            },
            racy: false,
            content_hash: [0u8; 32],
            chunks: Arc::from([]),
            approx_bytes: bytes,
        };
        let mut ws = WorkspaceBm25Cache::default();
        ws.insert("/repo/Src/Alpha.rs".to_owned(), make_entry(100));
        ws.insert("/repo/src/Beta.rs".to_owned(), make_entry(200));
        ws.insert("/repo/src/Gamma.rs".to_owned(), make_entry(300));
        assert_eq!(ws.total_bytes, 600);

        let keys = vec![
            "/repo/src/alpha.rs".to_owned(),
            "/repo/SRC/BETA.RS".to_owned(),
        ];
        let lower_keys: HashSet<String> = keys.iter().map(|k| k.to_lowercase()).collect();
        let freed = invalidate_workspace_keys(&mut ws, &keys, &lower_keys, true);
        assert_eq!(freed, 300);
        assert_eq!(ws.total_bytes, 300);
        assert!(!ws.files.contains_key("/repo/Src/Alpha.rs"));
        assert!(!ws.files.contains_key("/repo/src/Beta.rs"));
        assert!(ws.files.contains_key("/repo/src/Gamma.rs"));
    }
}

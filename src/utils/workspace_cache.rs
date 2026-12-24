//! Port of `src/utils/workspace-cache.ts` and `src/utils/path-suggest.ts`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use sha2::{Digest, Sha256};

use crate::outliners::skeleton::BuiltSkeletonSection;
use crate::outliners::types::SymbolEntry;
use crate::utils::fs_utils::{
    FileFingerprint, TextFileEncoding, WalkResult, clear_listings, read_regular_file_bounded,
    resolve_path,
};

pub(crate) mod call_graph;
#[cfg(unix)]
mod catalog;
pub(crate) mod content_index;
mod suggest;
pub use suggest::bounded_edit_distance;
pub(crate) use suggest::format_did_you_mean_suffix_sync;

pub const OUTLINE_CACHE_MAX_ENTRIES: usize = 256;
/// Files one saved catalog may describe.
pub const FILE_INDEX_MAX_FILES: usize = 15_000;

#[derive(Debug, Clone)]
pub struct CachedOutlineEntry {
    pub fingerprint: FileFingerprint,
    pub line_count: usize,
    pub encoding: TextFileEncoding,
    pub symbols: Vec<SymbolEntry>,
}

#[derive(Debug, Clone)]
pub(crate) struct SharedWalkResult {
    pub files: Arc<[String]>,
    pub truncated: bool,
    pub timed_out: bool,
    pub dirs_truncated: bool,
    pub permission_denied_count: usize,
}

impl From<WalkResult> for SharedWalkResult {
    fn from(w: WalkResult) -> Self {
        Self {
            files: Arc::from(w.files),
            truncated: w.truncated,
            timed_out: w.timed_out,
            dirs_truncated: w.dirs_truncated,
            permission_denied_count: w.permission_denied_count,
        }
    }
}

const RACY_MTIME_WINDOW_MS: u128 = 250;
const MAX_RACY_HASH_BYTES: u64 = 5 * 1024 * 1024;

type OutlineCacheSlot = (CachedOutlineEntry, bool, Option<[u8; 32]>);
type SkeletonCacheSlot = (
    FileFingerprint,
    String,
    BuiltSkeletonSection,
    bool,
    Option<[u8; 32]>,
);

static OUTLINE_CACHE: LazyLock<Mutex<IndexMap<String, OutlineCacheSlot>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static SKELETON_CACHE: LazyLock<Mutex<IndexMap<String, SkeletonCacheSlot>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
pub(crate) fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn now_ms_u128() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

pub(crate) const fn is_racy_mtime(fp: FileFingerprint, now: u128) -> bool {
    fp.mtime_ms == 0 || now <= fp.mtime_ms.saturating_add(RACY_MTIME_WINDOW_MS)
}

#[must_use]
pub(crate) fn content_sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hash_file_for_racy_check(abs_path: &Path, fp: FileFingerprint) -> Option<[u8; 32]> {
    if fp.size > MAX_RACY_HASH_BYTES {
        return None;
    }
    let (bytes, _, _) = read_regular_file_bounded(abs_path, MAX_RACY_HASH_BYTES).ok()?;
    Some(content_sha256(&bytes))
}

pub(crate) fn norm_cache_path(p: &Path) -> String {
    let s = resolve_path(&p.to_string_lossy(), None)
        .to_string_lossy()
        .into_owned();
    if cfg!(windows) { s.to_lowercase() } else { s }
}

pub(crate) const fn fingerprint_matches(cached: FileFingerprint, fp: FileFingerprint) -> bool {
    cached.mtime_ms == fp.mtime_ms
        && cached.ctime_ms == fp.ctime_ms
        && cached.mtime_nsec == fp.mtime_nsec
        && cached.ctime_nsec == fp.ctime_nsec
        && cached.size == fp.size
        && (cached.ino == 0 || cached.ino == fp.ino)
        && (cached.dev == 0 || cached.dev == fp.dev)
}

pub(crate) fn get_cached_outline(
    abs_path: &Path,
    fp: FileFingerprint,
) -> Option<CachedOutlineEntry> {
    get_cached_outline_with_hash(abs_path, fp, None)
}

pub(crate) fn get_cached_outline_with_hash(
    abs_path: &Path,
    fp: FileFingerprint,
    known_hash: Option<[u8; 32]>,
) -> Option<CachedOutlineEntry> {
    let key = norm_cache_path(abs_path);
    let (entry, racy, hash) = {
        let mut cache = lock_recover(&OUTLINE_CACHE);
        let slot = cache.shift_remove(&key)?;
        if !fingerprint_matches(slot.0.fingerprint, fp) {
            return None;
        }
        let now = now_ms_u128();
        if !slot.1 && !is_racy_mtime(fp, now) {
            let out = slot.0.clone();
            cache.insert(key, (slot.0, false, slot.2));
            return Some(out);
        }
        slot
    };
    let expected = hash?;
    // Verify file content outside the cache mutex to avoid stalling concurrent lookups.
    let actual = known_hash.or_else(|| hash_file_for_racy_check(abs_path, fp))?;
    if actual != expected {
        return None;
    }
    let out = entry.clone();
    let mut cache = lock_recover(&OUTLINE_CACHE);
    cache.shift_remove(&key);
    while cache.len() >= OUTLINE_CACHE_MAX_ENTRIES {
        cache.shift_remove_index(0);
    }
    cache.insert(
        key,
        (entry, is_racy_mtime(fp, now_ms_u128()), Some(expected)),
    );
    let _ = racy;
    Some(out)
}

pub(crate) fn get_cached_skeleton(
    abs_path: &Path,
    fp: FileFingerprint,
    rel_path: &str,
) -> Option<BuiltSkeletonSection> {
    let key = norm_cache_path(abs_path);
    let (cached_fp, cached_rel, section, _racy, hash) = {
        let mut cache = lock_recover(&SKELETON_CACHE);
        let (cached_fp, cached_rel, section, racy, hash) = cache.shift_remove(&key)?;
        if !fingerprint_matches(cached_fp, fp) {
            return None;
        }
        if cached_rel != rel_path {
            cache.insert(key, (cached_fp, cached_rel, section, racy, hash));
            return None;
        }
        let now = now_ms_u128();
        if !racy && !is_racy_mtime(fp, now) {
            let out = section.clone();
            cache.insert(key, (cached_fp, cached_rel, section, false, hash));
            return Some(out);
        }
        (cached_fp, cached_rel, section, racy, hash)
    };
    let expected = hash?;
    let actual = hash_file_for_racy_check(abs_path, fp)?;
    if actual != expected {
        return None;
    }
    let out = section.clone();
    let mut cache = lock_recover(&SKELETON_CACHE);
    cache.shift_remove(&key);
    while cache.len() >= OUTLINE_CACHE_MAX_ENTRIES {
        cache.shift_remove_index(0);
    }
    cache.insert(
        key,
        (
            cached_fp,
            cached_rel,
            section,
            is_racy_mtime(fp, now_ms_u128()),
            Some(expected),
        ),
    );
    Some(out)
}

pub(crate) fn set_cached_skeleton(
    abs_path: &Path,
    fp: FileFingerprint,
    rel_path: String,
    section: BuiltSkeletonSection,
    content_hash: Option<[u8; 32]>,
) {
    let key = norm_cache_path(abs_path);
    let racy = is_racy_mtime(fp, now_ms_u128());
    let mut cache = lock_recover(&SKELETON_CACHE);
    cache.shift_remove(&key);
    while cache.len() >= OUTLINE_CACHE_MAX_ENTRIES {
        cache.shift_remove_index(0);
    }
    cache.insert(key, (fp, rel_path, section, racy, content_hash));
}

pub fn set_cached_outline(
    abs_path: &Path,
    fp: FileFingerprint,
    line_count: usize,
    encoding: TextFileEncoding,
    symbols: Vec<SymbolEntry>,
) {
    set_cached_outline_with_hash(abs_path, fp, line_count, encoding, symbols, None);
}

pub(crate) fn set_cached_outline_with_hash(
    abs_path: &Path,
    fp: FileFingerprint,
    line_count: usize,
    encoding: TextFileEncoding,
    symbols: Vec<SymbolEntry>,
    content_hash: Option<[u8; 32]>,
) {
    let key = norm_cache_path(abs_path);
    let racy = is_racy_mtime(fp, now_ms_u128());
    let mut cache = lock_recover(&OUTLINE_CACHE);
    cache.shift_remove(&key);
    while cache.len() >= OUTLINE_CACHE_MAX_ENTRIES {
        cache.shift_remove_index(0);
    }
    cache.insert(
        key,
        (
            CachedOutlineEntry {
                fingerprint: fp,
                line_count,
                encoding,
                symbols,
            },
            racy,
            content_hash,
        ),
    );
}

fn remove_path_keys<V>(cache: &mut IndexMap<String, V>, written_paths: &[PathBuf]) {
    for p in written_paths {
        let key = norm_cache_path(p);
        cache.shift_remove(&key);
        if cfg!(target_os = "macos") {
            let lower = key.to_lowercase();
            let to_drop: Vec<String> = cache
                .keys()
                .filter(|k| k.to_lowercase() == lower)
                .cloned()
                .collect();
            for k in to_drop {
                cache.shift_remove(&k);
            }
        }
    }
}

/// Drops outlines, read-session delta entries, BM25 entries, and call-graph entries for
/// files this process just wrote. Listings and the content index notice every change by themselves.
pub(crate) fn invalidate_caches_after_write(written_paths: &[PathBuf]) {
    remove_path_keys(&mut lock_recover(&OUTLINE_CACHE), written_paths);
    remove_path_keys(&mut lock_recover(&SKELETON_CACHE), written_paths);
    crate::utils::read_session::invalidate_paths(written_paths);
    crate::utils::bm25::invalidate_paths(written_paths);
    call_graph::invalidate_paths(written_paths);
}

pub fn clear_workspace_caches() {
    lock_recover(&OUTLINE_CACHE).clear();
    lock_recover(&SKELETON_CACHE).clear();
    crate::utils::read_session::clear();
    crate::utils::bm25::clear_cache();
    call_graph::clear();
    clear_listings();
    content_index::clear();
}

#[cfg(test)]
mod racy_cache_tests {
    use super::*;

    #[test]
    fn racy_mtime_verifies_content_hash_and_evicts_on_same_size_overwrite()
    -> Result<(), Box<dyn std::error::Error>> {
        clear_workspace_caches();
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("mod.rs");
        let v1 = b"pub fn alpha_one() -> i32 { 1 }\n";
        let v2 = b"pub fn bravo_two() -> i32 { 2 }\n";
        assert_eq!(v1.len(), v2.len());
        std::fs::write(&path, v1)?;
        let fp = FileFingerprint {
            mtime_ms: 0,
            ctime_ms: 0,
            mtime_nsec: 0,
            ctime_nsec: 0,
            size: u64::try_from(v1.len())?,
            ino: 0,
            dev: 0,
        };
        let hash1 = content_sha256(v1);
        let section = BuiltSkeletonSection::Static {
            full_text: "alpha_one".into(),
        };

        set_cached_outline_with_hash(&path, fp, 2, TextFileEncoding::Utf8, vec![], Some(hash1));
        set_cached_skeleton(&path, fp, "mod.rs".into(), section, Some(hash1));

        // Identical bytes under a racy mtime still hit both caches.
        assert!(get_cached_outline(&path, fp).is_some());
        assert!(get_cached_skeleton(&path, fp, "mod.rs").is_some());

        // Same-size overwrite with the exact same FileFingerprint must miss and evict.
        std::fs::write(&path, v2)?;
        assert!(get_cached_outline(&path, fp).is_none());
        assert!(get_cached_skeleton(&path, fp, "mod.rs").is_none());

        // Restoring v1 still misses because both entries were evicted.
        std::fs::write(&path, v1)?;
        assert!(get_cached_outline(&path, fp).is_none());
        assert!(get_cached_skeleton(&path, fp, "mod.rs").is_none());
        Ok(())
    }
}

//! Port of `src/utils/workspace-cache.ts` and `src/utils/path-suggest.ts`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use sha2::{Digest, Sha256};

use crate::outliners::skeleton::BuiltSkeletonSection;
use crate::outliners::types::SymbolEntry;
use crate::utils::fs_utils::{
    DirCache, FileFingerprint, TextFileEncoding, WalkOptions, WalkResult,
    read_regular_file_bounded, relative_path, resolve_path, to_posix_path, walk_files_sync,
};
use crate::utils::gitignore::IgnoreCache;
use crate::utils::session_workspace::is_same_or_subdir;
use crate::utils::trigram::{FileStamp, WorkspaceTrigramIndex};

#[cfg(unix)]
mod catalog;
mod suggest;
pub use suggest::bounded_edit_distance;
pub(crate) use suggest::format_did_you_mean_suffix_sync;

pub(crate) type PostingBatch = Vec<(String, FileStamp, Option<Vec<u32>>)>;

pub const OUTLINE_CACHE_MAX_ENTRIES: usize = 256;
pub const FILE_INDEX_CACHE_MAX_WORKSPACES: usize = 4;
pub const FILE_INDEX_CACHE_TTL_MS: u64 = 5_000;
pub const FILE_INDEX_MAX_FILES: usize = 15_000;
pub const FILE_INDEX_MAX_DIRS: usize = 2_000;

#[derive(Debug, Clone)]
pub struct CachedOutlineEntry {
    pub fingerprint: FileFingerprint,
    pub line_count: usize,
    pub encoding: TextFileEncoding,
    pub symbols: Vec<SymbolEntry>,
}

#[derive(Debug, Clone)]
pub struct CachedFileIndex {
    pub root_dir: PathBuf,
    pub real_root_dir: Option<PathBuf>,
    pub include_hidden: bool,
    pub respect_gitignore: bool,
    pub files: Vec<String>,
    pub truncated: bool,
    pub timed_out: bool,
    pub dirs_truncated: bool,
    pub created_at_ms: u64,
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

#[derive(Debug, Clone)]
struct StoredFileIndex {
    root_dir: PathBuf,
    real_root_dir: Option<PathBuf>,
    include_hidden: bool,
    respect_gitignore: bool,
    files: Arc<[String]>,
    truncated: bool,
    timed_out: bool,
    dirs_truncated: bool,
    created_at_ms: u64,
}

const RACY_MTIME_WINDOW_MS: u128 = 250;
const MAX_RACY_HASH_BYTES: u64 = 5 * 1024 * 1024;

type TrigramCacheEntry = (PathBuf, WorkspaceTrigramIndex, Instant);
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
static FILE_INDEX_CACHE: LazyLock<Mutex<IndexMap<String, (StoredFileIndex, Instant)>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static TRIGRAM_CACHE: LazyLock<Mutex<IndexMap<String, TrigramCacheEntry>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static FILE_INDEX_GEN: AtomicU64 = AtomicU64::new(0);
static TRIGRAM_CACHE_GEN: AtomicU64 = AtomicU64::new(0);

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms_u128() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

fn now_ms() -> u64 {
    u64::try_from(now_ms_u128()).unwrap_or(u64::MAX)
}

const fn is_racy_mtime(fp: FileFingerprint, now: u128) -> bool {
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

fn norm_cache_path(p: &Path) -> String {
    let s = resolve_path(&p.to_string_lossy(), None)
        .to_string_lossy()
        .into_owned();
    if cfg!(windows) { s.to_lowercase() } else { s }
}

const fn fingerprint_matches(cached: FileFingerprint, fp: FileFingerprint) -> bool {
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

pub(crate) fn invalidate_caches_after_write(written_paths: &[PathBuf], created_any: bool) {
    remove_path_keys(&mut lock_recover(&OUTLINE_CACHE), written_paths);
    remove_path_keys(&mut lock_recover(&SKELETON_CACHE), written_paths);

    // Invalidate per-file trigram postings for EVERY written path (contents changed!).
    if !written_paths.is_empty() {
        let resolved_writes: Vec<(PathBuf, Option<PathBuf>)> = written_paths
            .iter()
            .map(|p| {
                let resolved = resolve_path(&p.to_string_lossy(), None);
                let canon = std::fs::canonicalize(&resolved).ok();
                (resolved, canon)
            })
            .collect();
        let mut tcache = lock_recover(&TRIGRAM_CACHE);
        TRIGRAM_CACHE_GEN.fetch_add(1, Ordering::Release);
        for (_, (root_dir, idx, _)) in tcache.iter_mut() {
            let root_canon = std::fs::canonicalize(root_dir.as_path()).ok();
            for (resolved, canon) in &resolved_writes {
                if is_same_or_subdir(resolved, root_dir) {
                    let rel = to_posix_path(&relative_path(root_dir, resolved));
                    idx.invalidate_path(&rel);
                }
                if let (Some(rc), Some(tc)) = (root_canon.as_ref(), canon.as_ref())
                    && is_same_or_subdir(tc, rc)
                {
                    let rel = to_posix_path(&relative_path(rc, tc));
                    idx.invalidate_path(&rel);
                }
            }
        }
    }

    let index_paths: Vec<(PathBuf, Option<PathBuf>, bool)> = written_paths
        .iter()
        .filter_map(|p| {
            let is_ignore_file = p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|b| crate::utils::gitignore::IGNORE_FILENAMES.contains(&b));
            if !created_any && !is_ignore_file {
                return None;
            }
            let resolved = resolve_path(&p.to_string_lossy(), None);
            let canon = std::fs::canonicalize(&resolved).ok();
            Some((resolved, canon, is_ignore_file))
        })
        .collect();

    if index_paths.is_empty() {
        return;
    }

    let mut fcache = lock_recover(&FILE_INDEX_CACHE);
    FILE_INDEX_GEN.fetch_add(1, Ordering::Release);
    let to_drop: Vec<String> = fcache
        .iter()
        .filter(|(_, (entry, _))| {
            index_paths.iter().any(|(resolved, canon, is_ignore_file)| {
                let under_r = is_same_or_subdir(resolved, &entry.root_dir)
                    || canon
                        .as_ref()
                        .is_some_and(|tc| is_same_or_subdir(tc, &entry.root_dir));
                let under_real = entry.real_root_dir.as_ref().is_some_and(|rr| {
                    is_same_or_subdir(resolved, rr)
                        || canon.as_ref().is_some_and(|tc| is_same_or_subdir(tc, rr))
                });
                // Editing an ancestor ignore file (e.g., workspace `.gitignore`/`.ignore`) also
                // invalidates cached subdirectory listings beneath its parent directory.
                let ancestor_ignore = *is_ignore_file && {
                    let parent_r = resolved.parent();
                    let parent_c = canon.as_deref().and_then(Path::parent);
                    let affects_r = parent_r.is_some_and(|p| is_same_or_subdir(&entry.root_dir, p))
                        || parent_c.is_some_and(|p| is_same_or_subdir(&entry.root_dir, p));
                    let affects_real = entry.real_root_dir.as_ref().is_some_and(|rr| {
                        parent_r.is_some_and(|p| is_same_or_subdir(rr, p))
                            || parent_c.is_some_and(|p| is_same_or_subdir(rr, p))
                    });
                    affects_r || affects_real
                };
                under_r || under_real || ancestor_ignore
            })
        })
        .map(|(k, _)| k.clone())
        .collect();
    for k in to_drop {
        fcache.shift_remove(&k);
    }
}

pub fn clear_workspace_caches() {
    lock_recover(&OUTLINE_CACHE).clear();
    lock_recover(&SKELETON_CACHE).clear();
    let mut fcache = lock_recover(&FILE_INDEX_CACHE);
    FILE_INDEX_GEN.fetch_add(1, Ordering::Release);
    fcache.clear();
    let mut tcache = lock_recover(&TRIGRAM_CACHE);
    TRIGRAM_CACHE_GEN.fetch_add(1, Ordering::Release);
    tcache.clear();
}

/// Returns the current monotonic trigram cache generation before starting a file scan.
pub(crate) fn current_trigram_gen() -> u64 {
    TRIGRAM_CACHE_GEN.load(Ordering::Acquire)
}

/// Snapshot of which `rel_paths` are already present in the warm per-workspace `TrigramIndex`,
/// plus optional candidate masks for one or more queries (`None` for queries that cannot prune).
/// Filesystem checks run outside the cache lock.
pub(crate) async fn query_workspace_trigram_masks(
    root_dir: &Path,
    rel_paths: Arc<[String]>,
    query_trigrams: &[Option<&[u32]>],
) -> (Vec<Option<FileStamp>>, Vec<Option<Vec<bool>>>) {
    let persistent =
        cfg!(unix) && crate::utils::env_flags::env_var_is_truthy("AGY_FAST_INDEX_DISK_CACHE");
    // Without Unix change times, a same-size overwrite can restore every available stamp field.
    if !cfg!(unix)
        || (!persistent && std::env::args_os().nth(1).is_some_and(|arg| arg == "--cli"))
        || query_trigrams.iter().all(Option::is_none)
    {
        return (Vec::new(), vec![None; query_trigrams.len()]);
    }
    let resolved = resolve_path(&root_dir.to_string_lossy(), None);
    let queries: Vec<_> = query_trigrams
        .iter()
        .map(|q| q.map(<[_]>::to_vec))
        .collect();
    let call_stats = crate::utils::telemetry::current_call_stats();
    tokio::task::spawn_blocking(move || {
        let _guard = call_stats.map(crate::utils::telemetry::SyncCallStatsGuard::enter);
        let tris: Vec<_> = queries.iter().map(Option::as_deref).collect();
        candidate_masks(&resolved, &rel_paths, &tris)
    })
    .await
    .unwrap_or_else(|_| (Vec::new(), vec![None; query_trigrams.len()]))
}

fn candidate_masks(
    resolved: &Path,
    rel_paths: &[String],
    query_trigrams: &[Option<&[u32]>],
) -> (Vec<Option<FileStamp>>, Vec<Option<Vec<bool>>>) {
    let key = norm_cache_path(resolved);
    let ttl = Duration::from_millis(FILE_INDEX_CACHE_TTL_MS);
    #[cfg(unix)]
    if crate::utils::env_flags::env_var_is_truthy("AGY_FAST_INDEX_DISK_CACHE") {
        let generation = current_trigram_gen();
        let warm = lock_recover(&TRIGRAM_CACHE)
            .get(&key)
            .is_some_and(|(_, _, time)| time.elapsed() <= ttl);
        if !warm && let Some(batch) = catalog::location(resolved).and_then(|cache| cache.load()) {
            insert_postings(resolved, generation, batch);
        }
    }
    let mut tcache = lock_recover(&TRIGRAM_CACHE);
    let Some((rdir, idx, inserted_at)) = tcache.shift_remove(&key) else {
        crate::utils::telemetry::record_cache_event(
            crate::utils::telemetry::TelemetryCacheKind::Trigram,
            false,
        );
        return (
            vec![None; rel_paths.len()],
            vec![None; query_trigrams.len()],
        );
    };
    if inserted_at.elapsed() > ttl {
        crate::utils::telemetry::record_cache_event(
            crate::utils::telemetry::TelemetryCacheKind::Trigram,
            false,
        );
        return (
            vec![None; rel_paths.len()],
            vec![None; query_trigrams.len()],
        );
    }
    crate::utils::telemetry::record_cache_event(
        crate::utils::telemetry::TelemetryCacheKind::Trigram,
        true,
    );
    let mut stamps: Vec<_> = rel_paths
        .iter()
        .map(|p| idx.stamps.get(p).copied())
        .collect();
    let mut masks: Vec<Option<Vec<bool>>> = query_trigrams
        .iter()
        .map(|maybe_tris| {
            let tris = (*maybe_tris)?;
            if tris.is_empty() {
                return None;
            }
            let candidates = idx.candidate_paths(tris);
            Some(rel_paths.iter().map(|p| candidates.contains(p)).collect())
        })
        .collect();
    tcache.insert(key, (rdir, idx, inserted_at));
    drop(tcache);
    validate_stamps(resolved, rel_paths, &mut stamps);
    for mask in masks.iter_mut().flatten() {
        for (candidate, indexed) in mask.iter_mut().zip(&stamps) {
            *candidate |= indexed.is_none();
        }
    }
    (stamps, masks)
}

fn validate_stamps(root: &Path, paths: &[String], stamps: &mut [Option<FileStamp>]) {
    let validate = |paths: &[String], stamps: &mut [Option<FileStamp>]| {
        if let Some(root_str) = root.to_str() {
            let mut buf = String::with_capacity(root_str.len() + 65);
            buf.push_str(root_str);
            if !buf.ends_with('/') && !buf.ends_with('\\') {
                buf.push(std::path::MAIN_SEPARATOR);
            }
            let root_len = buf.len();
            for (path, stamp) in paths.iter().zip(stamps) {
                if stamp.is_some() {
                    buf.truncate(root_len);
                    buf.push_str(path);
                    if *stamp != FileStamp::read(Path::new(&buf)) {
                        *stamp = None;
                    }
                }
            }
        } else {
            for (path, stamp) in paths.iter().zip(stamps) {
                if stamp.is_some() && *stamp != FileStamp::read(&root.join(path)) {
                    *stamp = None;
                }
            }
        }
    };
    // Bound metadata fan-out and keep small searches on the current blocking worker.
    let workers = (paths.len() / 256).min(6);
    if workers < 2 {
        return validate(paths, stamps);
    }
    let size = paths.len().div_ceil(workers);
    let result = std::thread::scope(|scope| {
        let (first, rest) = paths.split_at(size);
        let (local, others) = stamps.split_at_mut(size);
        for (files, batch) in rest.chunks(size).zip(others.chunks_mut(size)) {
            std::thread::Builder::new().spawn_scoped(scope, move || validate(files, batch))?;
        }
        validate(first, local);
        std::io::Result::Ok(())
    });
    if result.is_err() {
        // A worker could not start. No unchecked stamp can justify skipping a file.
        validate(paths, stamps);
    }
}

/// Records extracted trigrams for freshly read files into the workspace `TrigramIndex`
/// if no concurrent write invalidated `TRIGRAM_CACHE_GEN` since `start_gen`.
pub(crate) async fn record_workspace_trigrams(
    root_dir: &Path,
    start_gen: u64,
    batch: PostingBatch,
    deadline: Instant,
) {
    if Instant::now() >= deadline {
        return;
    }
    let root = root_dir.to_path_buf();
    // Cache failure only costs a future scan. Never discard exact results.
    let publication = tokio::task::spawn_blocking(move || {
        if Instant::now() >= deadline {
            return;
        }
        insert_postings(&root, start_gen, batch);
        #[cfg(unix)]
        if crate::utils::env_flags::env_var_is_truthy("AGY_FAST_INDEX_DISK_CACHE")
            && current_trigram_gen() == start_gen
            && let Some(cache) = catalog::location(&root)
        {
            cache.save_workspace(&root, start_gen);
        }
    });
    let _ = tokio::time::timeout_at(deadline.into(), publication).await;
}

fn insert_postings(root_dir: &Path, start_gen: u64, batch: PostingBatch) {
    let resolved = resolve_path(&root_dir.to_string_lossy(), None);
    let key = norm_cache_path(&resolved);
    let ttl = Duration::from_millis(FILE_INDEX_CACHE_TTL_MS);
    let mut tcache = lock_recover(&TRIGRAM_CACHE);
    if TRIGRAM_CACHE_GEN.load(Ordering::Acquire) != start_gen {
        return;
    }
    let (rdir, mut idx, inserted_at) = match tcache.shift_remove(&key) {
        Some((r, i, ts)) if ts.elapsed() <= ttl => (r, i, ts),
        _ => (resolved, WorkspaceTrigramIndex::default(), Instant::now()),
    };
    for (rel_path, stamp, maybe_tris) in batch {
        idx.stamps.insert(rel_path.clone(), stamp);
        idx.upsert_file(rel_path, maybe_tris);
    }
    while tcache.len() >= FILE_INDEX_CACHE_MAX_WORKSPACES {
        tcache.shift_remove_index(0);
    }
    tcache.insert(key, (rdir, idx, inserted_at));
}

pub(crate) fn get_or_build_workspace_file_index_sync(
    root_dir: &Path,
    include_hidden: bool,
    respect_gitignore: bool,
    max_files: usize,
    max_dirs: usize,
    timeout_ms: u64,
) -> CachedFileIndex {
    let resolved = resolve_path(&root_dir.to_string_lossy(), None);
    let key = format!(
        "{}\0{}\0{}",
        norm_cache_path(&resolved),
        u8::from(include_hidden),
        u8::from(respect_gitignore)
    );
    let ttl = Duration::from_millis(FILE_INDEX_CACHE_TTL_MS);
    {
        let mut cache = lock_recover(&FILE_INDEX_CACHE);
        if let Some((entry, inserted_at)) = cache.shift_remove(&key)
            && inserted_at.elapsed() <= ttl
        {
            let cap = max_files.min(FILE_INDEX_MAX_FILES);
            let over = entry.files.len() > cap;
            let out = CachedFileIndex {
                root_dir: entry.root_dir.clone(),
                real_root_dir: entry.real_root_dir.clone(),
                include_hidden: entry.include_hidden,
                respect_gitignore: entry.respect_gitignore,
                files: if over {
                    entry.files.get(..cap).unwrap_or(&[]).to_vec()
                } else {
                    entry.files.to_vec()
                },
                truncated: entry.truncated || over,
                timed_out: entry.timed_out,
                dirs_truncated: entry.dirs_truncated,
                created_at_ms: entry.created_at_ms,
            };
            cache.insert(key, (entry, inserted_at));
            crate::utils::telemetry::record_cache_event(
                crate::utils::telemetry::TelemetryCacheKind::FileIndex,
                true,
            );
            return out;
        }
    }
    crate::utils::telemetry::record_cache_event(
        crate::utils::telemetry::TelemetryCacheKind::FileIndex,
        false,
    );
    let start_gen = FILE_INDEX_GEN.load(Ordering::Acquire);
    let real_root = std::fs::canonicalize(&resolved).ok();
    if !resolved.is_dir() {
        return CachedFileIndex {
            root_dir: resolved,
            real_root_dir: real_root,
            include_hidden,
            respect_gitignore,
            files: Vec::new(),
            truncated: false,
            timed_out: false,
            dirs_truncated: false,
            created_at_ms: now_ms(),
        };
    }
    let walked = walk_files_sync(
        &resolved,
        &WalkOptions {
            max_files: max_files.min(FILE_INDEX_MAX_FILES),
            max_dirs: Some(max_dirs.min(FILE_INDEX_MAX_DIRS)),
            include_hidden,
            respect_gitignore,
            timeout_ms: Some(timeout_ms),
            ..WalkOptions::default()
        },
    );
    let inserted_at = Instant::now();
    let created_at_ms = now_ms();
    let index = CachedFileIndex {
        root_dir: resolved.clone(),
        real_root_dir: real_root.clone(),
        include_hidden,
        respect_gitignore,
        files: walked.files,
        truncated: walked.truncated,
        timed_out: walked.timed_out,
        dirs_truncated: walked.dirs_truncated,
        created_at_ms,
    };
    if !index.truncated && !index.timed_out && !index.dirs_truncated {
        let mut cache = lock_recover(&FILE_INDEX_CACHE);
        if FILE_INDEX_GEN.load(Ordering::Acquire) == start_gen {
            let stored = StoredFileIndex {
                root_dir: resolved,
                real_root_dir: real_root,
                include_hidden,
                respect_gitignore,
                files: Arc::from(index.files.clone()),
                truncated: index.truncated,
                timed_out: index.timed_out,
                dirs_truncated: index.dirs_truncated,
                created_at_ms,
            };
            cache.shift_remove(&key);
            while cache.len() >= FILE_INDEX_CACHE_MAX_WORKSPACES {
                cache.shift_remove_index(0);
            }
            cache.insert(key, (stored, inserted_at));
        }
    }
    index
}

/// Cached directory file listing for content searches (keys include `require_git_for_gitignore`
/// and `ignore_boundary_root` so semantics match uncached `walk_files_sync` exactly).
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors WalkOptions fields required for exact cache keying"
)]
pub(crate) fn get_or_build_content_file_index_sync(
    root_dir: &Path,
    include_hidden: bool,
    require_git_for_gitignore: bool,
    ignore_boundary_root: &Path,
    max_files: usize,
    max_dirs: usize,
    timeout_ms: u64,
    dir_cache: Option<&DirCache>,
    ignore_cache: Option<&IgnoreCache>,
) -> SharedWalkResult {
    let resolved = resolve_path(&root_dir.to_string_lossy(), None);
    let boundary_norm = norm_cache_path(ignore_boundary_root);
    let key = format!(
        "{}\0{}\01\0{}\0{}",
        norm_cache_path(&resolved),
        u8::from(include_hidden),
        u8::from(require_git_for_gitignore),
        boundary_norm,
    );
    let ttl = Duration::from_millis(FILE_INDEX_CACHE_TTL_MS);
    {
        let mut cache = lock_recover(&FILE_INDEX_CACHE);
        if let Some((entry, inserted_at)) = cache.shift_remove(&key)
            && inserted_at.elapsed() <= ttl
        {
            let over = entry.files.len() > max_files;
            let files = if over {
                Arc::from(entry.files.get(..max_files).unwrap_or(&[]).to_vec())
            } else {
                Arc::clone(&entry.files)
            };
            let truncated = entry.truncated || over;
            let timed_out = entry.timed_out;
            let dirs_truncated = entry.dirs_truncated;
            cache.insert(key, (entry, inserted_at));
            crate::utils::telemetry::record_cache_event(
                crate::utils::telemetry::TelemetryCacheKind::FileIndex,
                true,
            );
            return SharedWalkResult {
                files,
                truncated,
                timed_out,
                dirs_truncated,
                permission_denied_count: 0,
            };
        }
    }
    crate::utils::telemetry::record_cache_event(
        crate::utils::telemetry::TelemetryCacheKind::FileIndex,
        false,
    );
    let start_gen = FILE_INDEX_GEN.load(Ordering::Acquire);
    let real_root = std::fs::canonicalize(&resolved).ok();
    let walked: SharedWalkResult = walk_files_sync(
        &resolved,
        &WalkOptions {
            max_files,
            include_hidden,
            require_git_for_gitignore,
            timeout_ms: Some(timeout_ms),
            max_dirs: Some(max_dirs),
            dir_cache,
            respect_gitignore: true,
            ignore_cache,
            ignore_boundary_root: Some(ignore_boundary_root),
            ..WalkOptions::default()
        },
    )
    .into();
    if !walked.truncated
        && !walked.timed_out
        && !walked.dirs_truncated
        && walked.permission_denied_count == 0
        && walked.files.len() <= FILE_INDEX_MAX_FILES
    {
        let mut cache = lock_recover(&FILE_INDEX_CACHE);
        if FILE_INDEX_GEN.load(Ordering::Acquire) == start_gen {
            let inserted_at = Instant::now();
            let entry = StoredFileIndex {
                root_dir: resolved,
                real_root_dir: real_root,
                include_hidden,
                respect_gitignore: true,
                files: Arc::clone(&walked.files),
                truncated: walked.truncated,
                timed_out: walked.timed_out,
                dirs_truncated: walked.dirs_truncated,
                created_at_ms: now_ms(),
            };
            cache.shift_remove(&key);
            while cache.len() >= FILE_INDEX_CACHE_MAX_WORKSPACES {
                cache.shift_remove_index(0);
            }
            cache.insert(key, (entry, inserted_at));
        }
    }
    walked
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
            mtime_ms: now_ms_u128(),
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

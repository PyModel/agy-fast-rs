//! Port of `src/utils/workspace-cache.ts` and `src/utils/path-suggest.ts`.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;

use crate::outliners::types::SymbolEntry;
use crate::utils::fs_utils::{
    DEFAULT_IGNORE_DIRS, DirCache, FileFingerprint, TextFileEncoding, WalkOptions, WalkResult,
    relative_path, resolve_path, to_posix_path, walk_files_sync,
};
use crate::utils::fuzzy_match::fuzzy_score_path;
use crate::utils::gitignore::IgnoreCache;
use crate::utils::session_workspace::is_same_or_subdir;
use crate::utils::trigram::{FileStamp, WorkspaceTrigramIndex};
use crate::utils::utf16::utf16_len;

#[cfg(unix)]
mod catalog;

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

type TrigramCacheEntry = (PathBuf, WorkspaceTrigramIndex, Instant);

static OUTLINE_CACHE: LazyLock<Mutex<IndexMap<String, CachedOutlineEntry>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static FILE_INDEX_CACHE: LazyLock<Mutex<IndexMap<String, (CachedFileIndex, Instant)>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static TRIGRAM_CACHE: LazyLock<Mutex<IndexMap<String, TrigramCacheEntry>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static FILE_INDEX_GEN: AtomicU64 = AtomicU64::new(0);
static TRIGRAM_CACHE_GEN: AtomicU64 = AtomicU64::new(0);

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn norm_cache_path(p: &Path) -> String {
    let s = resolve_path(&p.to_string_lossy(), None)
        .to_string_lossy()
        .into_owned();
    if cfg!(windows) { s.to_lowercase() } else { s }
}

pub(crate) fn get_cached_outline(
    abs_path: &Path,
    fp: FileFingerprint,
) -> Option<CachedOutlineEntry> {
    let key = norm_cache_path(abs_path);
    let mut cache = lock_recover(&OUTLINE_CACHE);
    let entry = cache.shift_remove(&key)?;
    if entry.fingerprint.mtime_ms != fp.mtime_ms
        || entry.fingerprint.ctime_ms != fp.ctime_ms
        || entry.fingerprint.size != fp.size
        || (entry.fingerprint.ino != 0 && entry.fingerprint.ino != fp.ino)
        || (entry.fingerprint.dev != 0 && entry.fingerprint.dev != fp.dev)
    {
        return None;
    }
    cache.insert(key, entry.clone());
    Some(entry)
}

pub fn set_cached_outline(
    abs_path: &Path,
    fp: FileFingerprint,
    line_count: usize,
    encoding: TextFileEncoding,
    symbols: Vec<SymbolEntry>,
) {
    let key = norm_cache_path(abs_path);
    let mut cache = lock_recover(&OUTLINE_CACHE);
    cache.shift_remove(&key);
    while cache.len() >= OUTLINE_CACHE_MAX_ENTRIES {
        cache.shift_remove_index(0);
    }
    cache.insert(
        key,
        CachedOutlineEntry {
            fingerprint: fp,
            line_count,
            encoding,
            symbols,
        },
    );
}

pub(crate) fn invalidate_caches_after_write(written_paths: &[PathBuf], created_any: bool) {
    {
        let mut cache = lock_recover(&OUTLINE_CACHE);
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
    rel_paths: &[String],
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
    let paths = rel_paths.to_vec();
    let queries: Vec<_> = query_trigrams
        .iter()
        .map(|q| q.map(<[_]>::to_vec))
        .collect();
    tokio::task::spawn_blocking(move || {
        let tris: Vec<_> = queries.iter().map(Option::as_deref).collect();
        candidate_masks(&resolved, &paths, &tris)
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
        return (
            vec![None; rel_paths.len()],
            vec![None; query_trigrams.len()],
        );
    };
    if inserted_at.elapsed() > ttl {
        return (
            vec![None; rel_paths.len()],
            vec![None; query_trigrams.len()],
        );
    }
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
        for (path, stamp) in paths.iter().zip(stamps) {
            if stamp.is_some() && *stamp != FileStamp::read(&root.join(path)) {
                *stamp = None;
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
            cache.insert(key, (entry.clone(), inserted_at));
            return entry;
        }
    }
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
    let index = CachedFileIndex {
        root_dir: resolved,
        real_root_dir: real_root,
        include_hidden,
        respect_gitignore,
        files: walked.files,
        truncated: walked.truncated,
        timed_out: walked.timed_out,
        dirs_truncated: walked.dirs_truncated,
        created_at_ms: now_ms(),
    };
    if !index.truncated && !index.timed_out && !index.dirs_truncated {
        let mut cache = lock_recover(&FILE_INDEX_CACHE);
        if FILE_INDEX_GEN.load(Ordering::Acquire) == start_gen {
            cache.shift_remove(&key);
            while cache.len() >= FILE_INDEX_CACHE_MAX_WORKSPACES {
                cache.shift_remove_index(0);
            }
            cache.insert(key, (index.clone(), inserted_at));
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
) -> WalkResult {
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
            let files = entry.files.clone();
            let truncated = entry.truncated;
            let timed_out = entry.timed_out;
            let dirs_truncated = entry.dirs_truncated;
            cache.insert(key, (entry, inserted_at));
            return WalkResult {
                files,
                truncated,
                timed_out,
                dirs_truncated,
                permission_denied_count: 0,
            };
        }
    }
    let start_gen = FILE_INDEX_GEN.load(Ordering::Acquire);
    let real_root = std::fs::canonicalize(&resolved).ok();
    let walked = walk_files_sync(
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
    );
    if !walked.truncated
        && !walked.timed_out
        && !walked.dirs_truncated
        && walked.permission_denied_count == 0
        && walked.files.len() <= FILE_INDEX_MAX_FILES
    {
        let mut cache = lock_recover(&FILE_INDEX_CACHE);
        if FILE_INDEX_GEN.load(Ordering::Acquire) == start_gen {
            let inserted_at = Instant::now();
            let entry = CachedFileIndex {
                root_dir: resolved,
                real_root_dir: real_root,
                include_hidden,
                respect_gitignore: true,
                files: walked.files.clone(),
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

// ---- path-suggest.ts ----

const GENERIC_TOKENS: &[&str] = &[
    "index", "main", "test", "tests", "spec", "types", "utils", "util", "common", "helper",
    "helpers",
];

fn strip_ext(name: &str) -> &str {
    match name.rfind('.') {
        Some(idx) if idx > 0 => name.get(..idx).unwrap_or(name),
        _ => name,
    }
}

fn ext_of(name: &str) -> String {
    match name.rfind('.') {
        Some(idx) if idx > 0 => name.get(idx..).unwrap_or("").to_ascii_lowercase(),
        _ => String::new(),
    }
}

fn split_identifier_tokens(name: &str) -> Vec<String> {
    let stem = strip_ext(name);
    let chars: Vec<char> = stem.chars().collect();
    let mut spaced = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if i > 0 {
            let prev = chars.get(i - 1).copied().unwrap_or(' ');
            let next = chars.get(i + 1).copied().unwrap_or(' ');
            if ((prev.is_ascii_lowercase() || prev.is_ascii_digit()) && c.is_ascii_uppercase())
                || (prev.is_ascii_uppercase()
                    && c.is_ascii_uppercase()
                    && next.is_ascii_lowercase())
            {
                spaced.push(' ');
            }
        }
        spaced.push(c.to_ascii_lowercase());
    }
    spaced
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= 2)
        .map(str::to_string)
        .collect()
}

#[must_use]
pub fn bounded_edit_distance(a: &str, b: &str, max_dist: usize) -> usize {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let m = ac.len();
    let n = bc.len();
    if m.abs_diff(n) > max_dist {
        return max_dist + 1;
    }
    if ac == bc {
        return 0;
    }
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut prev2 = vec![0usize; n + 1];
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];
    for i in 1..=m {
        if let Some(c0) = curr.first_mut() {
            *c0 = i;
        }
        let mut row_min = i;
        let ai = ac.get(i - 1).copied().unwrap_or('\0');
        for j in 1..=n {
            let bj = bc.get(j - 1).copied().unwrap_or('\0');
            let cost = usize::from(ai != bj);
            let mut val = (prev.get(j).copied().unwrap_or(max_dist) + 1)
                .min(curr.get(j - 1).copied().unwrap_or(max_dist) + 1)
                .min(prev.get(j - 1).copied().unwrap_or(max_dist) + cost);
            if i > 1
                && j > 1
                && ai == bc.get(j - 2).copied().unwrap_or('\0')
                && ac.get(i - 2).copied().unwrap_or('\0') == bj
            {
                val = val.min(prev2.get(j - 2).copied().unwrap_or(max_dist) + 1);
            }
            if let Some(slot) = curr.get_mut(j) {
                *slot = val;
            }
            row_min = row_min.min(val);
        }
        if row_min > max_dist {
            return max_dist + 1;
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut curr);
    }
    prev.get(n).copied().unwrap_or(max_dist + 1)
}

fn score_basename_similarity(query_base: &str, cand_base: &str) -> i64 {
    let ql = query_base.to_lowercase();
    let cl = cand_base.to_lowercase();
    if ql == cl {
        return 2000;
    }
    let q_stem = strip_ext(&ql);
    let c_stem = strip_ext(&cl);
    let q_ext = ext_of(&ql);
    let c_ext = ext_of(&cl);
    if utf16_len(q_stem) >= 2 && q_stem == c_stem {
        return 1850;
    }
    let mut best = -1i64;
    let max_len = utf16_len(&ql).max(utf16_len(&cl));
    if (3..=64).contains(&max_len) {
        let allowed = (max_len * 35 / 100).clamp(1, 3);
        let dist = bounded_edit_distance(&ql, &cl, allowed);
        if dist <= allowed && max_len.saturating_sub(dist) >= 2 {
            best = best.max(1750 - i64::try_from(dist).unwrap_or(10) * 160);
        }
    }
    let max_stem = utf16_len(q_stem).max(utf16_len(c_stem));
    if (3..=64).contains(&max_stem) {
        let allowed = (max_stem * 35 / 100).clamp(1, 3);
        let dist = bounded_edit_distance(q_stem, c_stem, allowed);
        if dist <= allowed && max_stem.saturating_sub(dist) >= 2 {
            let ext_bonus = if !q_ext.is_empty() && q_ext == c_ext {
                60
            } else {
                0
            };
            best = best.max(1620 - i64::try_from(dist).unwrap_or(10) * 160 + ext_bonus);
        }
    }
    if utf16_len(&ql) >= 3 {
        let sub = fuzzy_score_path(query_base, cand_base);
        if sub >= 980 {
            best = best.max(sub + 200);
        }
        if utf16_len(q_stem) >= 3 {
            let stem_score = fuzzy_score_path(q_stem, c_stem);
            if stem_score >= 1020 {
                let ext_bonus = if !q_ext.is_empty() && q_ext == c_ext {
                    60
                } else {
                    0
                };
                best = best.max(stem_score + 140 + ext_bonus);
            }
        }
    }
    let qt = split_identifier_tokens(query_base);
    let ct = split_identifier_tokens(cand_base);
    if !qt.is_empty() && !ct.is_empty() {
        let cset: HashSet<&str> = ct.iter().map(String::as_str).collect();
        let shared: Vec<&str> = qt
            .iter()
            .map(String::as_str)
            .filter(|t| cset.contains(t))
            .collect();
        let meaningful: Vec<&str> = shared
            .iter()
            .copied()
            .filter(|t| t.len() >= 3 && !GENERIC_TOKENS.contains(t))
            .collect();
        let mut union = cset;
        for t in &qt {
            union.insert(t.as_str());
        }
        let same_ext = !q_ext.is_empty() && q_ext == c_ext;
        #[expect(clippy::cast_precision_loss, reason = "Jaccard ratio calculation")]
        let jaccard = if union.is_empty() {
            0.0
        } else {
            shared.len() as f64 / union.len() as f64
        };
        if meaningful.len() >= 2
            || (meaningful.len() == 1
                && meaningful.first().is_some_and(|m| m.len() >= 4)
                && same_ext
                && jaccard >= 0.34)
        {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "bounded 0..=200 Jaccard score"
            )]
            let j_pts = (jaccard * 200.0).round() as i64;
            best = best.max(
                1050 + i64::try_from(meaningful.len()).unwrap_or(0) * 90
                    + j_pts
                    + if same_ext { 50 } else { 0 },
            );
        }
    }
    best
}

fn is_within_dir(root: &Path, cand: &Path) -> bool {
    let rel = relative_path(root, cand);
    !rel.as_os_str().is_empty()
        && !rel.is_absolute()
        && !rel.components().any(|c| matches!(c, Component::ParentDir))
}

pub(crate) fn suggest_similar_paths_sync(
    abs_target: &Path,
    base_cwd: &Path,
    max_suggestions: usize,
    allow_dirs: bool,
) -> Vec<String> {
    let resolved_cwd = resolve_path(&base_cwd.to_string_lossy(), None);
    let resolved_target = resolve_path(&abs_target.to_string_lossy(), None);
    if !is_within_dir(&resolved_cwd, &resolved_target) {
        return Vec::new();
    }
    let rel_posix = to_posix_path(&relative_path(&resolved_cwd, &resolved_target));
    if rel_posix.is_empty() || rel_posix.split('/').any(|s| s.eq_ignore_ascii_case(".git")) {
        return Vec::new();
    }
    let Some(target_base) = resolved_target.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    if target_base.is_empty() || target_base == "." || target_base == ".." {
        return Vec::new();
    }
    let include_hidden = target_base.starts_with('.')
        || rel_posix
            .split('/')
            .any(|s| s.starts_with('.') && s != ".agents");

    let mut tier1: Vec<(String, i64)> = Vec::new();
    if let Some(parent) = resolved_target.parent()
        && let Ok(entries) = std::fs::read_dir(parent)
    {
        let parent_rel = to_posix_path(&relative_path(&resolved_cwd, parent));
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.eq_ignore_ascii_case(".git") {
                continue;
            }
            if !include_hidden && name.starts_with('.') && name != ".agents" {
                continue;
            }
            let Ok(ft) = ent.file_type() else {
                continue;
            };
            if ft.is_dir() && (!allow_dirs || DEFAULT_IGNORE_DIRS.contains(name.as_str())) {
                continue;
            }
            if !ft.is_dir() && !ft.is_file() {
                continue;
            }
            let rel_cand = if parent_rel.is_empty() {
                name.clone()
            } else {
                format!("{parent_rel}/{name}")
            };
            if rel_cand == rel_posix {
                continue;
            }
            let score = score_basename_similarity(target_base, &name);
            if score >= 0 {
                tier1.push((rel_cand, score + 220));
            }
        }
    }
    if !tier1.is_empty() {
        tier1.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.0.len().cmp(&b.0.len()))
                .then_with(|| a.0.cmp(&b.0))
        });
        if tier1.first().is_some_and(|x| x.1 >= 1650) {
            return tier1
                .into_iter()
                .take(max_suggestions)
                .map(|(p, _)| p)
                .collect();
        }
    }

    let index = get_or_build_workspace_file_index_sync(
        &resolved_cwd,
        include_hidden,
        false,
        4_000,
        600,
        40,
    );
    let mut merged: HashMap<String, i64> = tier1.into_iter().collect();
    let query_dir = rel_posix.rsplit_once('/').map_or("", |(d, _)| d);
    for file_rel in &index.files {
        if file_rel == &rel_posix || file_rel.split('/').any(|s| s.eq_ignore_ascii_case(".git")) {
            continue;
        }
        let (cand_dir, cand_base) = file_rel.rsplit_once('/').unwrap_or(("", file_rel));
        let base_score = score_basename_similarity(target_base, cand_base);
        let score = if base_score >= 0 {
            let dir_bonus = if !query_dir.is_empty() && !cand_dir.is_empty() {
                if query_dir.eq_ignore_ascii_case(cand_dir) {
                    220
                } else if fuzzy_score_path(query_dir, cand_dir) >= 950 {
                    110
                } else if bounded_edit_distance(
                    &query_dir.to_lowercase(),
                    &cand_dir.to_lowercase(),
                    2,
                ) <= 2
                {
                    140
                } else {
                    0
                }
            } else {
                0
            };
            base_score + dir_bonus
        } else if rel_posix.contains('/') && utf16_len(&rel_posix) >= 6 {
            let ff = fuzzy_score_path(&rel_posix, file_rel);
            if ff >= 1030 { ff } else { -1 }
        } else {
            -1
        };
        if score >= 0 {
            merged
                .entry(file_rel.clone())
                .and_modify(|e| *e = (*e).max(score))
                .or_insert(score);
        }
    }
    let mut list: Vec<(String, i64)> = merged.into_iter().collect();
    list.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.len().cmp(&b.0.len()))
            .then_with(|| a.0.cmp(&b.0))
    });
    list.into_iter()
        .take(max_suggestions)
        .map(|(p, _)| p)
        .collect()
}

#[must_use]
pub(crate) fn format_did_you_mean_suffix_sync(
    abs_target: &Path,
    base_cwd: &Path,
    allow_dirs: bool,
) -> String {
    let suggestions = suggest_similar_paths_sync(abs_target, base_cwd, 3, allow_dirs);
    if suggestions.is_empty() {
        String::new()
    } else {
        format!(" (did you mean: {}?)", suggestions.join(", "))
    }
}

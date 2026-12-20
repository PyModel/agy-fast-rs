//! Directory listings that stay valid until the directory itself changes.
//!
//! Creating, deleting or renaming an entry updates its directory's times, so an unchanged stamp
//! proves an unchanged listing. That makes a listing reusable for as long as the process lives,
//! where a time limit would both discard good listings and serve stale ones.

use std::collections::HashMap;
use std::fs::Metadata;
use std::hash::{BuildHasher, RandomState};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{FileFingerprint, fingerprint_from_meta};
use crate::utils::gitignore::IGNORE_FILENAMES;
use crate::utils::utf16::cmp_utf16;

/// A change that lands in the same filesystem clock tick as the previous one leaves the stamp
/// alone, so nothing this recent is trusted until it is read again.
const UNSETTLED_WINDOW: Duration = Duration::from_millis(250);

/// Only Unix reports a change time that programs cannot set. Elsewhere a stamp is strong evidence
/// but no proof, so a listing also expires.
const UNPROVEN_LIFETIME: Duration = Duration::from_secs(5);

/// Bounds process memory across every workspace a session visits. One walk visits at most 2,000
/// directories.
const MAX_STORED_DIRS: usize = 16_384;
const MAX_STORED_ENTRIES: usize = 500_000;

#[cfg(unix)]
fn last_change(meta: &Metadata) -> Option<Duration> {
    use std::os::unix::fs::MetadataExt;
    Some(Duration::new(
        u64::try_from(meta.ctime()).ok()?,
        u32::try_from(meta.ctime_nsec()).ok()?,
    ))
}

#[cfg(not(unix))]
fn last_change(meta: &Metadata) -> Option<Duration> {
    meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()
}

/// `true` when `meta` was already old enough at `as_of` that any later change must move its times.
pub(crate) fn is_settled(meta: &Metadata, as_of: SystemTime) -> bool {
    // A filesystem with whole-second times reports zero here and can hide a change for a second.
    last_change(meta).is_some_and(|changed| {
        changed.subsec_nanos() != 0
            && as_of
                .duration_since(UNIX_EPOCH + changed)
                .is_ok_and(|age| age >= UNSETTLED_WINDOW)
    })
}

fn settled_stamp(dir: &Path) -> Option<FileFingerprint> {
    let now = SystemTime::now();
    let meta = std::fs::metadata(dir).ok()?;
    is_settled(&meta, now).then(|| fingerprint_from_meta(&meta))
}

#[derive(Debug, Clone)]
pub struct WalkDirEntry {
    pub name: String,
    pub is_directory: bool,
    pub is_file: bool,
    pub is_symlink: bool,
}

/// One directory's entries in UTF-16 order, plus what a walk derives from them alone.
#[derive(Debug)]
pub struct DirListing {
    pub entries: Box<[WalkDirEntry]>,
    pub(super) has_git: bool,
    /// Ignore files present here, regular or symlinked.
    pub(super) ignore_files: Box<[&'static str]>,
    /// Per-entry ignore verdicts under the rule chain that last visited this directory.
    verdicts: Mutex<Option<(u64, Arc<[bool]>)>>,
}

impl DirListing {
    fn read(dir: &Path) -> std::io::Result<Self> {
        let mut entries = Vec::new();
        for item in std::fs::read_dir(dir)?.flatten() {
            if let Ok(ft) = item.file_type() {
                entries.push(WalkDirEntry {
                    name: item.file_name().to_string_lossy().into_owned(),
                    is_directory: ft.is_dir(),
                    is_file: ft.is_file(),
                    is_symlink: ft.is_symlink(),
                });
            }
        }
        entries.sort_by(|a, b| cmp_utf16(&a.name, &b.name));
        let ignore_files = IGNORE_FILENAMES
            .into_iter()
            .filter(|name| {
                entries
                    .iter()
                    .any(|e| e.name == *name && (e.is_file || e.is_symlink))
            })
            .collect();
        Ok(Self {
            has_git: entries.iter().any(|e| e.name == ".git"),
            entries: entries.into_boxed_slice(),
            ignore_files,
            verdicts: Mutex::new(None),
        })
    }

    /// Returns the ignore verdict of every entry under rule chain `chain_id`, reusing the last
    /// answer when the same chain asks again.
    pub(super) fn verdicts(
        &self,
        chain_id: u64,
        judge: impl Fn(&WalkDirEntry) -> bool,
    ) -> Arc<[bool]> {
        let mut slot = self.verdicts.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((id, verdicts)) = slot.as_ref()
            && *id == chain_id
        {
            return Arc::clone(verdicts);
        }
        let verdicts: Arc<[bool]> = self.entries.iter().map(judge).collect();
        *slot = Some((chain_id, Arc::clone(&verdicts)));
        verdicts
    }
}

struct StoredListing {
    stamp: FileFingerprint,
    read_at: Instant,
    listing: Arc<DirListing>,
}

#[derive(Default)]
struct ListingStore {
    dirs: HashMap<PathBuf, StoredListing>,
    entries: usize,
}

static STORE: LazyLock<RwLock<ListingStore>> = LazyLock::new(RwLock::default);

/// Lists `dir`, reusing the stored listing while the directory is unchanged. The flag is `true`
/// when nothing had to be read.
pub(super) fn load_listing(dir: &Path) -> std::io::Result<(Arc<DirListing>, bool)> {
    // Stamp first: a change during the read then leaves a stamp that no longer matches.
    let read_at = Instant::now();
    let stamp = settled_stamp(dir);
    if let Some(stamp) = stamp
        && let Some(stored) = STORE
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .dirs
            .get(dir)
        && stored.stamp == stamp
        && (cfg!(unix) || stored.read_at.elapsed() < UNPROVEN_LIFETIME)
    {
        return Ok((Arc::clone(&stored.listing), true));
    }
    let listing = Arc::new(DirListing::read(dir)?);
    if let Some(stamp) = stamp {
        let mut store = STORE.write().unwrap_or_else(PoisonError::into_inner);
        if store.dirs.len() >= MAX_STORED_DIRS || store.entries >= MAX_STORED_ENTRIES {
            *store = ListingStore::default();
        }
        store.entries += listing.entries.len();
        let stored = StoredListing {
            stamp,
            read_at,
            listing: Arc::clone(&listing),
        };
        if let Some(old) = store.dirs.insert(dir.to_path_buf(), stored) {
            store.entries -= old.listing.entries.len();
        }
    }
    Ok((listing, false))
}

pub(crate) fn clear_listings() {
    *STORE.write().unwrap_or_else(PoisonError::into_inner) = ListingStore::default();
}

const DEFAULT_DIR_CACHE_MAX_ENTRIES: usize = 4096;

/// Listings already validated during one tool call, so that all its queries see one tree.
#[derive(Debug)]
pub struct DirCache {
    /// Split by path, because a parallel walk has every worker here at once.
    shards: [Mutex<HashMap<PathBuf, Option<Arc<DirListing>>>>; 16],
    hasher: RandomState,
    max_shard_entries: usize,
}

impl Default for DirCache {
    fn default() -> Self {
        Self::new(DEFAULT_DIR_CACHE_MAX_ENTRIES)
    }
}

impl DirCache {
    #[must_use]
    pub fn new(max_entries: usize) -> Self {
        let shards: [Mutex<_>; 16] = std::array::from_fn(|_| Mutex::default());
        Self {
            max_shard_entries: max_entries.div_ceil(shards.len()),
            shards,
            hasher: RandomState::new(),
        }
    }

    fn shard(
        &self,
        dir: &Path,
    ) -> Option<MutexGuard<'_, HashMap<PathBuf, Option<Arc<DirListing>>>>> {
        let index = self.hasher.hash_one(dir) % 16;
        self.shards.get(usize::try_from(index).ok()?)?.lock().ok()
    }

    pub fn get(&self, dir: &Path) -> Option<Option<Arc<DirListing>>> {
        self.shard(dir)?.get(dir).cloned()
    }

    pub fn insert(&self, dir: PathBuf, listing: Option<Arc<DirListing>>) {
        if let Some(mut shard) = self.shard(&dir)
            && shard.len() < self.max_shard_entries
        {
            shard.insert(dir, listing);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_cache_default_accepts_entries() {
        let cache = DirCache::default();
        cache.insert(PathBuf::from("/tmp/a"), None);
        assert!(cache.get(Path::new("/tmp/a")).is_some());
    }

    #[test]
    fn listings_are_reused_only_while_the_directory_is_unchanged() -> std::io::Result<()> {
        let names =
            |l: &DirListing| -> Vec<String> { l.entries.iter().map(|e| e.name.clone()).collect() };
        let tmp = tempfile::tempdir()?;
        std::fs::write(tmp.path().join("a"), "")?;
        // Too new to trust: a second change in the same clock tick could keep the same stamp.
        load_listing(tmp.path())?;
        assert!(!load_listing(tmp.path())?.1);

        std::thread::sleep(UNSETTLED_WINDOW * 2);
        load_listing(tmp.path())?;
        let (listing, reused) = load_listing(tmp.path())?;
        assert!(reused);
        assert_eq!(names(&listing), ["a"]);

        std::fs::rename(tmp.path().join("a"), tmp.path().join("b"))?;
        let (listing, reused) = load_listing(tmp.path())?;
        assert!(!reused);
        assert_eq!(names(&listing), ["b"]);
        Ok(())
    }
}

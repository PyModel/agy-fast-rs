//! Process-wide index of file contents, keyed by absolute path.
//!
//! Every entry carries the stamp of the version it describes. Searches compare that stamp with
//! the file before they trust the entry, so no writer has to announce its changes.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use crate::utils::trigram::{FileStamp, GramQuery, IndexedFile, WorkspaceTrigramIndex};

static INDEX: LazyLock<RwLock<WorkspaceTrigramIndex>> = LazyLock::new(RwLock::default);
static TEXTS: LazyLock<RwLock<TextCache>> = LazyLock::new(RwLock::default);
static ONESHOT_CLI: AtomicBool = AtomicBool::new(false);

/// RAII guard restoring the previous one-shot CLI flag on drop.
pub(crate) struct OneshotCliGuard {
    prev: bool,
}

impl Drop for OneshotCliGuard {
    fn drop(&mut self) {
        ONESHOT_CLI.store(self.prev, Ordering::Relaxed);
    }
}

/// Marks the process as a one-shot `--cli` invocation so cold searches skip building an in-memory
/// trigram index that would be discarded on exit unless the disk index cache is enabled.
#[must_use]
pub(crate) fn enter_oneshot_cli() -> OneshotCliGuard {
    let prev = ONESHOT_CLI.swap(true, Ordering::Relaxed);
    OneshotCliGuard { prev }
}

/// Whether content searches should build and consult the trigram index.
pub(crate) fn should_index() -> bool {
    cfg!(unix) && (!ONESHOT_CLI.load(Ordering::Relaxed) || is_persistent())
}

struct CachedText {
    stamp: FileStamp,
    text: Arc<[u8]>,
    last_used: AtomicU64,
}

/// The bytes of files that searches keep opening, up to a fixed total.
#[derive(Default)]
struct TextCache {
    files: HashMap<String, CachedText>,
    bytes: usize,
    clock: AtomicU64,
}

const MAX_TEXT_BYTES: usize = 32 * 1024 * 1024;

impl TextCache {
    fn next_tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    fn get(&self, path: &str, stamp: FileStamp) -> Option<Arc<[u8]>> {
        let entry = self.files.get(path)?;
        if entry.stamp != stamp {
            return None;
        }
        entry.last_used.store(self.next_tick(), Ordering::Relaxed);
        Some(Arc::clone(&entry.text))
    }

    fn record(&mut self, path: String, stamp: FileStamp, text: Arc<[u8]>) {
        if text.len() > MAX_TEXT_BYTES / 16 {
            return;
        }
        if let Some(old) = self.files.remove(&path) {
            self.bytes = self.bytes.saturating_sub(old.text.len());
        }
        if self.bytes + text.len() > MAX_TEXT_BYTES {
            let target = (MAX_TEXT_BYTES.saturating_mul(3) / 4).saturating_sub(text.len());
            let mut order: Vec<(u64, String)> = self
                .files
                .iter()
                .map(|(k, v)| (v.last_used.load(Ordering::Relaxed), k.clone()))
                .collect();
            order.sort_unstable_by_key(|(tick, _)| *tick);
            for (_, key) in order {
                if self.bytes <= target {
                    break;
                }
                if let Some(evicted) = self.files.remove(&key) {
                    self.bytes = self.bytes.saturating_sub(evicted.text.len());
                }
            }
        }
        let tick = self.next_tick();
        self.bytes += text.len();
        self.files.insert(
            path,
            CachedText {
                stamp,
                text,
                last_used: AtomicU64::new(tick),
            },
        );
    }
}

/// The index answer for one file, valid only while the file still matches `stamp`.
#[derive(Debug, Clone)]
pub(crate) struct KnownFile {
    pub(crate) stamp: FileStamp,
    /// Bit `n` is set when query `n` may match.
    pub(crate) admits: u64,
    /// The file's bytes, when some query may match and they are in memory.
    pub(crate) text: Option<Arc<[u8]>>,
}

/// One bit per query in [`KnownFile::admits`].
pub(crate) const MAX_INDEXED_QUERIES: usize = 64;

/// Looks up `paths` for up to [`MAX_INDEXED_QUERIES`] queries. A query of `None` admits all files.
pub(crate) fn lookup<'p>(
    paths: impl Iterator<Item = &'p str>,
    queries: &[Option<GramQuery>],
) -> Vec<Option<KnownFile>> {
    let index = INDEX.read().unwrap_or_else(PoisonError::into_inner);
    let texts = TEXTS.read().unwrap_or_else(PoisonError::into_inner);
    paths
        .map(|path| {
            let file = index.get(path)?;
            let stamp = file.stamp?;
            let admits = queries.iter().enumerate().fold(0, |mask, (bit, query)| {
                let may_match = query
                    .as_ref()
                    .is_none_or(|query| file.contents.admits(query));
                mask | (u64::from(may_match) << bit)
            });
            let text = (admits != 0).then(|| texts.get(path, stamp)).flatten();
            Some(KnownFile {
                stamp,
                admits,
                text,
            })
        })
        .collect()
}

pub(crate) fn record(files: Vec<(String, IndexedFile)>) {
    if files.is_empty() {
        return;
    }
    let mut index = INDEX.write().unwrap_or_else(PoisonError::into_inner);
    for (path, file) in files {
        index.record(path, file);
    }
}

/// Records `files` unless that would fill the index. Returns whether it did.
pub(crate) fn record_if_room(files: Vec<(String, IndexedFile)>) -> bool {
    let mut index = INDEX.write().unwrap_or_else(PoisonError::into_inner);
    let fits = index.has_room_for(&files);
    if fits {
        for (path, file) in files {
            index.record(path, file);
        }
    }
    fits
}

/// Keeps the bytes of files that the index already described when they were read again.
pub(crate) fn record_texts(files: Vec<(String, FileStamp, Arc<[u8]>)>) {
    if files.is_empty() {
        return;
    }
    let mut texts = TEXTS.write().unwrap_or_else(PoisonError::into_inner);
    for (path, stamp, text) in files {
        texts.record(path, stamp, text);
    }
}

pub(super) fn clear() {
    *TEXTS.write().unwrap_or_else(PoisonError::into_inner) = TextCache::default();
    *INDEX.write().unwrap_or_else(PoisonError::into_inner) = WorkspaceTrigramIndex::default();
}

/// Loads the files of `root` that an earlier process saved. Does nothing unless the user enabled
/// the disk cache, and does its work once per root.
#[cfg(unix)]
pub(crate) fn load_saved(root: &Path) {
    static LOADED: LazyLock<std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>> =
        LazyLock::new(std::sync::Mutex::default);
    if !is_persistent() || !super::lock_recover(&LOADED).insert(root.to_path_buf()) {
        return;
    }
    if let Some(files) = super::catalog::location(root).and_then(|catalog| catalog.load()) {
        record(
            files
                .into_iter()
                .filter_map(|(rel, file)| Some((root.join(rel).to_str()?.to_owned(), file)))
                .collect(),
        );
    }
}

/// Saves what the index knows about files under `root` for the next process.
#[cfg(unix)]
pub(crate) fn save(root: &Path) {
    if is_persistent()
        && let Some(catalog) = super::catalog::location(root)
    {
        let files: Vec<(String, IndexedFile)> = INDEX
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(|(path, file)| {
                let rel = Path::new(path).strip_prefix(root).ok()?.to_str()?;
                Some((rel.to_owned(), file.clone()))
            })
            .collect();
        // A failed save only costs the next process a scan.
        let _ = catalog.save(files);
    }
}

#[cfg(unix)]
fn is_persistent() -> bool {
    if let Ok(Some(flag)) =
        crate::utils::env_flags::read_optional_env_bool("AGY_FAST_INDEX_DISK_CACHE")
    {
        return flag;
    }
    crate::utils::saved_settings::saved_setting(
        None,
        "indexDiskCache",
        crate::utils::env_flags::parse_bool_value,
    )
    .unwrap_or(false)
}

#[cfg(not(unix))]
const fn is_persistent() -> bool {
    false
}

#[cfg(not(unix))]
pub(crate) const fn load_saved(_root: &Path) {}

#[cfg(not(unix))]
pub(crate) const fn save(_root: &Path) {}

#[cfg(all(test, unix))]
#[test]
fn texts_stay_within_their_budget_and_match_the_indexed_version() -> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let stamp_of = |name: &str| {
        let path = tmp.path().join(name);
        std::fs::write(&path, name)?;
        FileStamp::read(&path).ok_or_else(|| std::io::Error::other("no stamp"))
    };
    let (one, two) = (stamp_of("one")?, stamp_of("two")?);

    let mut cache = TextCache::default();
    let chunk = Arc::<[u8]>::from(vec![b'x'; MAX_TEXT_BYTES / 16]);
    cache.record(
        "big".into(),
        one,
        Arc::from(vec![0; MAX_TEXT_BYTES / 16 + 1]),
    );
    assert!(cache.files.is_empty());
    for n in 0..40 {
        cache.record(format!("f{n}"), one, Arc::clone(&chunk));
        cache.record(format!("f{n}"), one, Arc::clone(&chunk));
        let held: usize = cache.files.values().map(|entry| entry.text.len()).sum();
        assert_eq!(cache.bytes, held);
        assert!(held <= MAX_TEXT_BYTES);
        assert!(cache.files.contains_key(&format!("f{n}")));
    }
    // LRU eviction preserves hot entries when capacity is exceeded.
    let mut lru = TextCache::default();
    lru.record("hot".into(), one, Arc::clone(&chunk));
    for n in 0..15 {
        lru.record(format!("cold{n}"), one, Arc::clone(&chunk));
    }
    assert!(lru.get("hot", one).is_some(), "touch hot entry");
    lru.record("overflow".into(), one, Arc::clone(&chunk));
    assert!(
        lru.files.contains_key("hot"),
        "hot entry must survive LRU overflow"
    );
    assert!(
        !lru.files.contains_key("cold0"),
        "oldest cold entry should be evicted first"
    );
    assert!(lru.bytes <= MAX_TEXT_BYTES);

    // Bytes of another version than the one that the index describes are never handed out.
    let key = tmp.path().join("one").to_string_lossy().into_owned();
    let contents = crate::utils::trigram::IndexedContents::Opaque;
    let indexed = |stamp| IndexedFile {
        stamp: Some(stamp),
        contents: contents.clone(),
    };
    let text_for = || {
        lookup(std::iter::once(key.as_str()), &[None])
            .pop()
            .flatten()
            .and_then(|known| known.text)
    };
    record(vec![(key.clone(), indexed(one))]);
    record_texts(vec![(key.clone(), one, Arc::from(*b"one"))]);
    assert_eq!(text_for().as_deref(), Some(b"one".as_slice()));
    record(vec![(key.clone(), indexed(two))]);
    assert_eq!(text_for(), None);
    Ok(())
}

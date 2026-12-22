//! Process-wide index of file contents, keyed by absolute path.
//!
//! Every entry carries the stamp of the version it describes. Searches compare that stamp with
//! the file before they trust the entry, so no writer has to announce its changes.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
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

/// The bytes of files that searches keep opening, up to a fixed total.
#[derive(Default)]
struct TextCache {
    files: HashMap<String, (FileStamp, Arc<[u8]>)>,
    bytes: usize,
}

const MAX_TEXT_BYTES: usize = 32 * 1024 * 1024;

impl TextCache {
    fn record(&mut self, path: String, stamp: FileStamp, text: Arc<[u8]>) {
        if text.len() > MAX_TEXT_BYTES / 16 {
            return;
        }
        if self.bytes + text.len() > MAX_TEXT_BYTES {
            *self = Self::default();
        }
        self.bytes += text.len();
        if let Some((_, old)) = self.files.insert(path, (stamp, text)) {
            self.bytes -= old.len();
        }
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
            let text = texts
                .files
                .get(path)
                .filter(|(of, _)| admits != 0 && *of == stamp)
                .map(|(_, text)| Arc::clone(text));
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
    crate::utils::env_flags::env_var_is_truthy("AGY_FAST_INDEX_DISK_CACHE")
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
        let held: usize = cache.files.values().map(|(_, text)| text.len()).sum();
        assert_eq!(cache.bytes, held);
        assert!(held <= MAX_TEXT_BYTES);
        assert!(cache.files.contains_key(&format!("f{n}")));
    }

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

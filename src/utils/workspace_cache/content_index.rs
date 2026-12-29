//! Process-wide index of file contents, keyed by absolute path.
//!
//! Every entry carries the stamp of the version it describes. Searches compare that stamp with
//! the file before they trust the entry, so no writer has to announce its changes.

use std::collections::HashMap;
#[cfg(unix)]
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, PoisonError, RwLock};
#[cfg(unix)]
use std::sync::{Mutex, OnceLock};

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

/// Whether the current process is a one-shot `--cli` invocation whose disk saves must finish
/// before returning to avoid dropping writes on process exit.
pub(crate) fn is_oneshot_cli() -> bool {
    ONESHOT_CLI.load(Ordering::Relaxed)
}

/// Whether content searches should build and consult the trigram index.
pub(crate) fn should_index() -> bool {
    cfg!(unix) && (!is_oneshot_cli() || is_persistent())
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

#[cfg(unix)]
const MAX_LOADED_ROOTS: usize = 1024;
#[cfg(unix)]
const MAX_PENDING_SAVES: usize = super::catalog::MAX_SLOTS;

#[cfg(unix)]
static LOADED: LazyLock<Mutex<HashMap<PathBuf, Arc<OnceLock<()>>>>> = LazyLock::new(Mutex::default);

#[cfg(unix)]
#[derive(Default)]
struct PendingSaves {
    running: bool,
    roots: VecDeque<PathBuf>,
}

#[cfg(unix)]
impl PendingSaves {
    fn enqueue(&mut self, root: PathBuf) -> bool {
        if !self.roots.contains(&root) {
            if self.roots.len() >= MAX_PENDING_SAVES {
                self.roots.pop_front();
            }
            self.roots.push_back(root);
        }
        if self.running {
            false
        } else {
            self.running = true;
            true
        }
    }
}

#[cfg(unix)]
static PENDING_SAVES: LazyLock<Mutex<PendingSaves>> = LazyLock::new(Mutex::default);

#[cfg(unix)]
struct PendingSaveGuard {
    armed: bool,
}

#[cfg(unix)]
impl PendingSaveGuard {
    const fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for PendingSaveGuard {
    fn drop(&mut self) {
        if self.armed {
            super::lock_recover(&PENDING_SAVES).running = false;
        }
    }
}

pub(super) fn clear() {
    *TEXTS.write().unwrap_or_else(PoisonError::into_inner) = TextCache::default();
    *INDEX.write().unwrap_or_else(PoisonError::into_inner) = WorkspaceTrigramIndex::default();
    #[cfg(unix)]
    super::lock_recover(&LOADED).clear();
}

/// Fast non-blocking precheck before spawning `load_saved` onto a blocking worker.
#[cfg(unix)]
pub(crate) fn might_need_load(root: &Path) -> bool {
    if let Ok(Some(false)) =
        crate::utils::env_flags::read_optional_env_bool("AGY_FAST_INDEX_DISK_CACHE")
    {
        return false;
    }
    super::lock_recover(&LOADED)
        .get(root)
        .is_none_or(|cell| cell.get().is_none())
}

/// Loads the files of `root` that an earlier process saved. Does nothing unless the user enabled
/// the disk cache, and coalesces concurrent callers for the same root via single-flight `OnceLock`.
#[cfg(unix)]
pub(crate) fn load_saved(root: &Path) {
    if !is_persistent() {
        return;
    }
    let cell = {
        let mut loaded = super::lock_recover(&LOADED);
        if loaded.len() >= MAX_LOADED_ROOTS && !loaded.contains_key(root) {
            // Prune only idle entries so active single-flight loaders keep sharing their OnceLock.
            loaded.retain(|_, entry| Arc::strong_count(entry) > 1);
        }
        Arc::clone(
            loaded
                .entry(root.to_path_buf())
                .or_insert_with(|| Arc::new(OnceLock::new())),
        )
    };
    cell.get_or_init(|| {
        if let Some(files) = super::catalog::location(root).and_then(|catalog| catalog.load()) {
            record(
                files
                    .into_iter()
                    .filter_map(|(rel, file)| Some((root.join(rel).to_str()?.to_owned(), file)))
                    .collect(),
            );
        }
    });
}

#[cfg(unix)]
fn collect_files_for_root(root: &Path, canon_root: Option<&Path>) -> Vec<(String, IndexedFile)> {
    let alternate = canon_root.filter(|canon| *canon != root);
    let index = INDEX.read().unwrap_or_else(PoisonError::into_inner);
    let Some(alt) = alternate else {
        return index
            .iter()
            .filter_map(|(path, file)| {
                let rel = Path::new(path).strip_prefix(root).ok()?.to_str()?;
                (!rel.is_empty()).then(|| (rel.to_owned(), file.clone()))
            })
            .collect();
    };
    let mut by_rel: HashMap<String, (bool, IndexedFile)> = HashMap::new();
    for (path, file) in index.iter() {
        let p = Path::new(path);
        let (exact, rel) = if let Ok(rel) = p.strip_prefix(root) {
            (true, rel)
        } else if let Ok(rel) = p.strip_prefix(alt) {
            (false, rel)
        } else {
            continue;
        };
        let Some(rel_str) = rel.to_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        match by_rel.get(rel_str) {
            Some((true, _)) if !exact => {}
            _ => {
                by_rel.insert(rel_str.to_owned(), (exact, file.clone()));
            }
        }
    }
    by_rel
        .into_iter()
        .map(|(rel, (_, file))| (rel, file))
        .collect()
}

/// Saves what the index knows about files under `root` for the next process.
#[cfg(unix)]
pub(crate) fn save(root: &Path) {
    if is_persistent()
        && let Some(catalog) = super::catalog::location(root)
    {
        let canon_root = root.canonicalize().ok();
        let files = collect_files_for_root(root, canon_root.as_deref());
        // A failed save only costs the next process a scan.
        let _ = catalog.save(files);
    }
}

/// Queues `root` for persistence on a single bounded coalescing background worker so long-lived
/// MCP replies never block on disk writes and rapid searches cannot spawn unbounded save tasks.
#[cfg(unix)]
pub(crate) fn schedule_save(root: PathBuf) {
    if let Ok(Some(false)) =
        crate::utils::env_flags::read_optional_env_bool("AGY_FAST_INDEX_DISK_CACHE")
    {
        return;
    }
    let should_spawn = enqueue_pending_save(root);
    if !should_spawn {
        return;
    }
    let mut guard = PendingSaveGuard { armed: true };
    let mut worker = move || {
        loop {
            let next = {
                let mut state = super::lock_recover(&PENDING_SAVES);
                let Some(next) = state.roots.pop_front() else {
                    state.running = false;
                    guard.disarm();
                    return;
                };
                next
            };
            save(&next);
        }
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        drop(handle.spawn_blocking(worker));
    } else {
        worker();
    }
}

#[cfg(unix)]
fn enqueue_pending_save(root: PathBuf) -> bool {
    super::lock_recover(&PENDING_SAVES).enqueue(root)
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
pub(crate) const fn might_need_load(_root: &Path) -> bool {
    false
}

#[cfg(not(unix))]
pub(crate) const fn load_saved(_root: &Path) {}

#[cfg(not(unix))]
pub(crate) const fn save(_root: &Path) {}

#[cfg(not(unix))]
pub(crate) fn schedule_save(_root: PathBuf) {}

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

#[cfg(all(test, unix))]
#[test]
fn pending_save_queue_coalesces_duplicates_and_bounds_depth() {
    let mut state = PendingSaves::default();

    assert!(state.enqueue(PathBuf::from("/ws/a")));
    // Duplicate saves while a worker is already running coalesce to one pending entry.
    for _ in 0..50 {
        assert!(!state.enqueue(PathBuf::from("/ws/a")));
    }
    assert_eq!(state.roots.len(), 1);

    // Distinct roots past MAX_PENDING_SAVES stay strictly bounded and drop the oldest entries.
    for idx in 0..(MAX_PENDING_SAVES + 10) {
        assert!(!state.enqueue(PathBuf::from(format!("/ws/{idx}"))));
    }
    assert_eq!(state.roots.len(), MAX_PENDING_SAVES);
    assert!(!state.roots.contains(&PathBuf::from("/ws/a")));
    assert!(
        state
            .roots
            .contains(&PathBuf::from(format!("/ws/{}", MAX_PENDING_SAVES + 9)))
    );
}

#[cfg(all(test, unix))]
#[test]
fn collect_files_for_root_handles_workspace_subdirs_and_canonical_aliases()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let real_ws = tmp.path().join("real_ws");
    let alias_ws = tmp.path().join("alias_ws");
    std::fs::create_dir_all(real_ws.join("pkg_a"))?;
    std::fs::create_dir_all(real_ws.join("pkg_b"))?;
    std::os::unix::fs::symlink(&real_ws, &alias_ws)?;

    let file_a = real_ws.join("pkg_a/a.rs");
    let file_b = real_ws.join("pkg_b/b.rs");
    std::fs::write(&file_a, "alpha")?;
    std::fs::write(&file_b, "beta")?;
    let entry_a = IndexedFile {
        stamp: FileStamp::read(&file_a),
        contents: crate::utils::trigram::IndexedContents::Opaque,
    };
    let entry_b = IndexedFile {
        stamp: FileStamp::read(&file_b),
        contents: crate::utils::trigram::IndexedContents::Opaque,
    };
    record(vec![
        (
            alias_ws.join("pkg_a/a.rs").to_string_lossy().into_owned(),
            entry_a,
        ),
        (
            real_ws
                .canonicalize()?
                .join("pkg_b/b.rs")
                .to_string_lossy()
                .into_owned(),
            entry_b,
        ),
    ]);

    let canon = alias_ws.canonicalize()?;
    let collected = collect_files_for_root(&alias_ws, Some(&canon));
    let mut rels: Vec<String> = collected.into_iter().map(|(rel, _)| rel).collect();
    rels.sort();
    assert_eq!(rels, vec!["pkg_a/a.rs", "pkg_b/b.rs"]);

    // Oneshot CLI guard sets and restores the flag cleanly.
    let before = is_oneshot_cli();
    {
        let _guard = enter_oneshot_cli();
        assert!(is_oneshot_cli());
    }
    assert_eq!(is_oneshot_cli(), before);

    // Pruning LOADED at MAX_LOADED_ROOTS must preserve entries held by active callers.
    {
        let active_root = tmp.path().join("active_root");
        let active_cell = Arc::new(OnceLock::new());
        let mut loaded = super::lock_recover(&LOADED);
        loaded.clear();
        loaded.insert(active_root.clone(), Arc::clone(&active_cell));
        for idx in 1..MAX_LOADED_ROOTS {
            loaded.insert(
                tmp.path().join(format!("idle_{idx}")),
                Arc::new(OnceLock::new()),
            );
        }
        assert_eq!(loaded.len(), MAX_LOADED_ROOTS);
        loaded.retain(|_, entry| Arc::strong_count(entry) > 1);
        assert_eq!(loaded.len(), 1);
        assert!(
            loaded
                .get(&active_root)
                .is_some_and(|kept| Arc::ptr_eq(kept, &active_cell))
        );
        loaded.clear();
    }
    Ok(())
}

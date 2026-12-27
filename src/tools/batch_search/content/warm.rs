//! Indexes a repository in the background after its first content search, so that the first
//! search of each further folder does not have to read it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use super::{
    MAX_ORDINARY_FILE_BYTES, QueryBudgetContext, read_scannable_file, walk_content_files_sync,
};
use crate::tools::batch_search::{DEFAULT_WALK_MAX_DIRS, DEFAULT_WALK_TIMEOUT_MS};
use crate::utils::arg_validation::{ParsedArrayResult, parse_maybe_json_array};
use crate::utils::fs_utils::resolve_path;
use crate::utils::gitignore::{DEFAULT_MAX_IGNORE_CACHE_ENTRIES, IgnoreCache};
use crate::utils::workspace_cache::content_index;

const MAX_DURATION: Duration = Duration::from_secs(30);
const MAX_READ_BYTES: usize = 256 * 1024 * 1024;
const FILES_PER_BATCH: usize = 64;

static FOREGROUND_SEARCHES: AtomicUsize = AtomicUsize::new(0);

/// Holds back background indexing while a search runs.
pub(crate) struct ForegroundSearch(());

impl ForegroundSearch {
    pub(crate) fn enter() -> Self {
        FOREGROUND_SEARCHES.fetch_add(1, Ordering::Relaxed);
        Self(())
    }
}

impl Drop for ForegroundSearch {
    fn drop(&mut self) {
        FOREGROUND_SEARCHES.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Set while a workspace is being indexed. One indexing thread at a time bounds the work.
static INDEXING: AtomicBool = AtomicBool::new(false);

/// Clears [`INDEXING`] when the indexing ends, also by a panic.
struct IndexingSlot(());

impl IndexingSlot {
    fn take() -> Option<Self> {
        INDEXING
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(Self(()))
    }
}

impl Drop for IndexingSlot {
    fn drop(&mut self) {
        INDEXING.store(false, Ordering::Release);
    }
}

/// Starts indexing the workspace of a finished `batch_search` call. Each workspace is indexed
/// once per process, and only when the call searched contents inside a repository. A workspace
/// that arrives while another one is being indexed waits for a later call.
pub(crate) fn index_workspace_in_background(args: &Map<String, Value>, default_cwd: &Path) {
    // Detach the worker so a search never waits for indexing.
    drop(start_indexing(args, default_cwd));
}

fn start_indexing(
    args: &Map<String, Value>,
    default_cwd: &Path,
) -> Option<std::thread::JoinHandle<()>> {
    static STARTED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
    if !cfg!(unix) || !searches_contents(args) {
        return None;
    }
    let slot = IndexingSlot::take()?;
    let cwd = match args.get("cwd").and_then(Value::as_str) {
        Some(cwd) if !cwd.is_empty() => resolve_path(cwd, Some(default_cwd)),
        _ => default_cwd.to_path_buf(),
    };
    let is_new = STARTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(cwd.clone());
    if !is_new || !cwd.ancestors().any(|dir| dir.join(".git").exists()) {
        return None;
    }
    std::thread::Builder::new()
        .name("index-workspace".to_owned())
        .spawn(move || {
            index_workspace(&cwd, MAX_READ_BYTES);
            drop(slot);
        })
        .ok()
}

fn searches_contents(args: &Map<String, Value>) -> bool {
    let ParsedArrayResult::Ok(queries) = parse_maybe_json_array(args.get("queries")) else {
        return false;
    };
    queries.iter().any(|query| {
        matches!(
            query.get("type").and_then(Value::as_str),
            Some("text" | "regex" | "symbol")
        )
    })
}

fn index_workspace(root: &Path, max_read_bytes: usize) {
    let deadline = Instant::now() + MAX_DURATION;
    let yield_to_searches = || {
        while FOREGROUND_SEARCHES.load(Ordering::Relaxed) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    yield_to_searches();
    let budget = QueryBudgetContext {
        call_deadline: deadline,
        walk_timeout_ms: DEFAULT_WALK_TIMEOUT_MS,
        walk_max_dirs: DEFAULT_WALK_MAX_DIRS,
        dir_cache: None,
        ignore_cache: Some(Arc::new(IgnoreCache::new(DEFAULT_MAX_IGNORE_CACHE_ENTRIES))),
        walk_cache: None,
    };
    let walked = walk_content_files_sync(root, root, false, DEFAULT_WALK_TIMEOUT_MS, &budget);
    let mut read_bytes = 0usize;
    for batch in walked.files.chunks(FILES_PER_BATCH) {
        let paths: Vec<PathBuf> = batch.iter().map(|rel| root.join(rel)).collect();
        let known = content_index::lookup(
            paths.iter().map(|path| path.to_str().unwrap_or_default()),
            &[],
        );
        let mut fresh = Vec::new();
        for (path, known) in paths.iter().zip(known) {
            yield_to_searches();
            if Instant::now() >= deadline || read_bytes >= max_read_bytes {
                return;
            }
            if known.is_none()
                && let Some(key) = path.to_str()
                && let Ok(read) = read_scannable_file(path, None, true, MAX_ORDINARY_FILE_BYTES)
            {
                read_bytes += read.bytes;
                fresh.extend(read.fresh.map(|file| (key.to_owned(), file)));
            }
        }
        // A full index starts over, which would undo the work for the files searched most.
        if !content_index::record_if_room(fresh) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn indexed(path: &Path) -> bool {
        path.to_str().is_some_and(|key| {
            content_index::lookup(std::iter::once(key), &[])
                .first()
                .is_some_and(Option::is_some)
        })
    }

    #[test]
    fn binary_files_count_toward_the_read_budget() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        for n in 0..4 {
            std::fs::write(
                tmp.path().join(format!("blob{n}.txt")),
                vec![0u8; 64 * 1024],
            )?;
        }
        std::fs::create_dir(tmp.path().join("sub"))?;
        // The index keys a file by its root joined with the `/`-separated path from the walk.
        let text = tmp.path().join("sub/notes.txt");
        std::fs::write(&text, "plain text\n")?;

        index_workspace(tmp.path(), 64 * 1024);
        assert!(!indexed(&text), "a binary file read past the budget");
        index_workspace(tmp.path(), usize::MAX);
        assert!(indexed(&text), "the text file is indexed within the budget");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_workspace_waits_while_another_one_is_indexed() -> std::io::Result<()> {
        use serde_json::json;

        let tmp = tempfile::tempdir()?;
        std::fs::create_dir(tmp.path().join(".git"))?;
        let file = tmp.path().join("main.txt");
        std::fs::write(&file, "fn main() {}\n")?;
        let mut args = Map::new();
        args.insert(
            "queries".to_owned(),
            json!([{"type": "text", "pattern": "main"}]),
        );

        let busy =
            IndexingSlot::take().ok_or_else(|| std::io::Error::other("slot already busy"))?;
        assert!(start_indexing(&args, tmp.path()).is_none());
        assert!(
            IndexingSlot::take().is_none(),
            "a rejected call freed the busy slot"
        );
        assert!(!indexed(&file), "a second indexing thread ran");
        drop(busy);

        // The workspace was not marked as started, so a later call indexes it.
        let worker = start_indexing(&args, tmp.path())
            .ok_or_else(|| std::io::Error::other("workspace did not start indexing"))?;
        worker
            .join()
            .map_err(|_| std::io::Error::other("indexer panicked"))?;
        assert!(indexed(&file));
        assert!(start_indexing(&args, tmp.path()).is_none(), "indexed twice");
        Ok(())
    }
}

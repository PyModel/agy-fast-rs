//! Gitignore-aware directory walk over reusable listings.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::listing::{DirCache, DirListing, load_listing};
use super::{DEFAULT_IGNORE_DIRS, resolve_path};
use crate::utils::gitignore::{
    EntryKind, IgnoreCache, RuleChain, is_ignored_by, load_ancestor_ignore_context_sync,
    load_dir_ignore_rules_sync,
};

pub struct WalkOptions<'a> {
    pub max_files: usize,
    pub max_depth: usize,
    pub include_hidden: bool,
    pub ignore_dirs: Option<&'a HashSet<String>>,
    pub file_filter: Option<&'a (dyn Fn(&str) -> bool + Sync)>,
    pub timeout_ms: Option<u64>,
    pub max_dirs: Option<usize>,
    pub dir_cache: Option<&'a DirCache>,
    pub respect_gitignore: bool,
    pub require_git_for_gitignore: bool,
    pub file_filter_overrides_ignore: bool,
    pub ignore_cache: Option<&'a IgnoreCache>,
    pub ignore_boundary_root: Option<&'a Path>,
    pub unignore_gitignore_dir: Option<DirUnignoreFn<'a>>,
}

impl std::fmt::Debug for WalkOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalkOptions")
            .field("max_files", &self.max_files)
            .field("max_depth", &self.max_depth)
            .field("include_hidden", &self.include_hidden)
            .field("ignore_dirs", &self.ignore_dirs)
            .field("file_filter", &self.file_filter.map(|_| "<fn>"))
            .field("timeout_ms", &self.timeout_ms)
            .field("max_dirs", &self.max_dirs)
            .field("dir_cache", &self.dir_cache)
            .field("respect_gitignore", &self.respect_gitignore)
            .field("require_git_for_gitignore", &self.require_git_for_gitignore)
            .field(
                "file_filter_overrides_ignore",
                &self.file_filter_overrides_ignore,
            )
            .field("ignore_cache", &self.ignore_cache)
            .field("ignore_boundary_root", &self.ignore_boundary_root)
            .field(
                "unignore_gitignore_dir",
                &self.unignore_gitignore_dir.map(|_| "<fn>"),
            )
            .finish()
    }
}

pub type DirUnignoreFn<'a> = &'a (dyn Fn(&str, &str) -> bool + Sync);

impl Default for WalkOptions<'_> {
    fn default() -> Self {
        Self {
            max_files: 5000,
            max_depth: 32,
            include_hidden: false,
            ignore_dirs: None,
            file_filter: None,
            timeout_ms: None,
            max_dirs: None,
            dir_cache: None,
            respect_gitignore: false,
            require_git_for_gitignore: false,
            file_filter_overrides_ignore: false,
            ignore_cache: None,
            ignore_boundary_root: None,
            unignore_gitignore_dir: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WalkResult {
    pub files: Vec<String>,
    pub truncated: bool,
    pub timed_out: bool,
    pub dirs_truncated: bool,
    pub permission_denied_count: usize,
    /// Directories listed from memory because they had not changed since an earlier call.
    pub dirs_reused: usize,
    /// Directories that had to be read.
    pub dirs_read: usize,
}

impl WalkResult {
    /// Counts this walk as a cache hit when it reused more listings than it read. A walk served
    /// entirely by another query of the same call counts as neither.
    pub(crate) fn record_reuse(&self) {
        if self.dirs_reused + self.dirs_read > 0 {
            crate::utils::telemetry::record_cache_event(
                crate::utils::telemetry::TelemetryCacheKind::FileIndex,
                self.dirs_reused > self.dirs_read,
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IgnoreMode {
    Off,
    NonGit,
    All,
}

/// A directory waiting to be expanded, with the ignore state its parent hands down.
#[derive(Clone)]
struct Frame {
    dir: PathBuf,
    rel: String,
    depth: usize,
    chain: RuleChain,
    mode: IgnoreMode,
}

/// What one directory contributes to the walk, in output order.
#[derive(Default)]
struct Expanded {
    files: Vec<String>,
    subdirs: Vec<Frame>,
}

fn join_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else if name.is_empty() {
        parent.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

struct Walker<'a> {
    opts: &'a WalkOptions<'a>,
    deadline: Option<Instant>,
    root_prefix: String,
    denied: AtomicUsize,
    reused: AtomicUsize,
    read: AtomicUsize,
    /// Set when the deadline cut a directory's own ignore rules short.
    rules_cut: AtomicBool,
}

impl Walker<'_> {
    fn is_expired(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }

    fn is_ignored_dir_name(&self, name: &str) -> bool {
        match self.opts.ignore_dirs {
            Some(set) => set.contains(name),
            None => DEFAULT_IGNORE_DIRS.contains(name),
        }
    }

    fn list(&self, dir: &Path) -> Option<Arc<DirListing>> {
        if let Some(cache) = self.opts.dir_cache
            && let Some(hit) = cache.get(dir)
        {
            return hit;
        }
        let listing = match load_listing(dir) {
            Ok((listing, reused)) => {
                let counter = if reused { &self.reused } else { &self.read };
                counter.fetch_add(1, Ordering::Relaxed);
                Some(listing)
            }
            Err(err) => {
                if err.kind() == std::io::ErrorKind::PermissionDenied {
                    self.denied.fetch_add(1, Ordering::Relaxed);
                }
                None
            }
        };
        if let Some(cache) = self.opts.dir_cache {
            cache.insert(dir.to_path_buf(), listing.clone());
        }
        listing
    }

    /// Applies every filter to one directory. Depends only on `frame` and the filesystem, so
    /// directories can be expanded in any order and on any thread.
    fn expand(&self, frame: &Frame) -> Expanded {
        let mut out = Expanded::default();
        let Some(listing) = self.list(&frame.dir) else {
            return out;
        };
        let mut mode = frame.mode;
        let mut chain = &frame.chain;
        let with_local;
        if mode != IgnoreMode::Off {
            if listing.has_git {
                mode = IgnoreMode::All;
            }
            let present: HashSet<String> = listing
                .ignore_files
                .iter()
                .filter(|name| mode == IgnoreMode::All || **name != ".gitignore")
                .map(|name| (*name).to_string())
                .collect();
            if !present.is_empty() {
                let local = load_dir_ignore_rules_sync(
                    &frame.dir,
                    &join_rel(&self.root_prefix, &frame.rel),
                    &present,
                    self.opts.ignore_cache,
                    self.deadline,
                );
                if self.is_expired() {
                    self.rules_cut.store(true, Ordering::Relaxed);
                }
                with_local = frame.chain.child(&frame.dir, local);
                chain = &with_local;
            }
        }
        let verdicts = (mode != IgnoreMode::Off && !chain.is_empty()).then(|| {
            let parts = chain.parts();
            listing.verdicts(chain.id(), |entry| {
                !entry.is_symlink
                    && is_ignored_by(
                        &join_rel(&frame.rel, &entry.name),
                        EntryKind::from_is_dir(entry.is_directory),
                        parts.iter().flat_map(|part| part.iter()),
                        &self.root_prefix,
                    )
            })
        });
        let is_ignored = |idx: usize| {
            verdicts
                .as_ref()
                .is_some_and(|v| v.get(idx).copied().unwrap_or(false))
        };
        let filter_beats_ignore =
            self.opts.file_filter.is_some() && self.opts.file_filter_overrides_ignore;

        for (idx, entry) in listing.entries.iter().enumerate() {
            let name = entry.name.as_str();
            if !self.opts.include_hidden
                && name.starts_with('.')
                && !(entry.is_directory && name == ".agents")
            {
                continue;
            }
            if entry.is_directory {
                if frame.depth >= self.opts.max_depth || self.is_ignored_dir_name(name) {
                    continue;
                }
                let rel = join_rel(&frame.rel, name);
                let mut child_mode = mode;
                if is_ignored(idx) {
                    if self
                        .opts
                        .unignore_gitignore_dir
                        .is_some_and(|f| f(name, &rel))
                    {
                        child_mode = IgnoreMode::Off;
                    } else {
                        continue;
                    }
                }
                out.subdirs.push(Frame {
                    dir: frame.dir.join(name),
                    rel,
                    depth: frame.depth + 1,
                    chain: chain.clone(),
                    mode: child_mode,
                });
            } else if entry.is_file {
                if !filter_beats_ignore && is_ignored(idx) {
                    continue;
                }
                let rel = join_rel(&frame.rel, name);
                if self.opts.file_filter.is_none_or(|filter| filter(&rel)) {
                    out.files.push(rel);
                }
            }
        }
        out
    }

    /// Expands directories ahead of [`Self::assemble`]. Small trees stay on this thread.
    fn prefetch(&self, root: Frame) -> HashMap<PathBuf, Expanded> {
        let limit = self.opts.max_dirs.unwrap_or(usize::MAX);
        let mut done = HashMap::new();
        let mut files = 0usize;
        let mut pending = vec![root];
        while done.len() < limit && files <= self.opts.max_files && !self.is_expired() {
            let Some(frame) = pending.pop() else {
                break;
            };
            let node = self.expand(&frame);
            files += node.files.len();
            pending.extend(node.subdirs.iter().rev().cloned());
            done.insert(frame.dir, node);
            if done.len() >= SERIAL_DIRS && pending.len() >= MIN_PARALLEL_FRONTIER {
                let frontier = Frontier::new(pending, limit.saturating_sub(done.len()));
                done.extend(self.expand_in_parallel(&frontier));
                break;
            }
        }
        done
    }

    fn expand_in_parallel(&self, frontier: &Frontier) -> Vec<(PathBuf, Expanded)> {
        let drain = || {
            let mut out = Vec::new();
            while let Some(mut batch) = frontier.take() {
                for frame in std::mem::take(&mut batch.frames) {
                    if self.is_expired() {
                        frontier.close();
                        break;
                    }
                    let node = self.expand(&frame);
                    batch.children.extend(node.subdirs.iter().cloned());
                    out.push((frame.dir, node));
                }
            }
            out
        };
        std::thread::scope(|scope| {
            // A thread that cannot start only leaves more work for the others.
            let helpers: Vec<_> = (1..WALK_WORKERS)
                .filter_map(|_| std::thread::Builder::new().spawn_scoped(scope, drain).ok())
                .collect();
            let mut all = drain();
            for helper in helpers {
                all.extend(helper.join().unwrap_or_default());
            }
            all
        })
    }

    /// Replays the expansions depth-first, so that limits cut the same files whatever order the
    /// directories were read in. Returns `false` once a limit ends the walk.
    fn assemble(
        &self,
        frame: &Frame,
        done: &mut HashMap<PathBuf, Expanded>,
        visited: &mut usize,
        result: &mut WalkResult,
    ) -> bool {
        let ready = done.remove(&frame.dir);
        if ready.is_none() && self.is_expired() {
            result.timed_out = true;
            result.truncated = true;
            // Keep going: later directories that were read in time still hold valid results.
            return true;
        }
        if self.opts.max_dirs.is_some_and(|max| *visited >= max) {
            result.dirs_truncated = true;
            result.truncated = true;
            return false;
        }
        *visited += 1;
        let node = ready.unwrap_or_else(|| self.expand(frame));
        for file in node.files {
            if result.files.len() >= self.opts.max_files {
                result.truncated = true;
                return false;
            }
            result.files.push(file);
        }
        node.subdirs
            .iter()
            .all(|sub| self.assemble(sub, done, visited, result))
    }
}

/// Directories to expand on this thread before paying for helpers.
const SERIAL_DIRS: usize = 64;
const MIN_PARALLEL_FRONTIER: usize = 16;
const WALK_WORKERS: usize = 8;

struct FrontierState {
    queue: Vec<Frame>,
    active_batches: usize,
    remaining: usize,
}

/// The shared list of directories still to expand.
struct Frontier {
    state: Mutex<FrontierState>,
    changed: Condvar,
}

impl Frontier {
    const fn new(queue: Vec<Frame>, remaining: usize) -> Self {
        Self {
            state: Mutex::new(FrontierState {
                queue,
                active_batches: 0,
                remaining,
            }),
            changed: Condvar::new(),
        }
    }

    /// Waits for work. Returns `None` when no batch is left that could still add any.
    fn take(&self) -> Option<Batch<'_>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if state.remaining == 0 {
                return None;
            }
            if !state.queue.is_empty() {
                let share = state.queue.len().div_ceil(WALK_WORKERS * 2).min(16);
                let count = share.min(state.remaining);
                let start = state.queue.len().saturating_sub(count);
                let frames: Vec<Frame> = state.queue.drain(start..).rev().collect();
                state.remaining -= frames.len();
                state.active_batches += 1;
                return Some(Batch {
                    frontier: self,
                    frames,
                    children: Vec::new(),
                });
            }
            if state.active_batches == 0 {
                return None;
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn close(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remaining = 0;
        self.changed.notify_all();
    }
}

/// Work taken from a [`Frontier`]. Dropping it hands over the children, also while unwinding, so
/// a panic in one worker cannot leave the others waiting.
struct Batch<'f> {
    frontier: &'f Frontier,
    frames: Vec<Frame>,
    children: Vec<Frame>,
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        let mut state = self
            .frontier
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.queue.extend(self.children.drain(..).rev());
        state.active_batches -= 1;
        drop(state);
        self.frontier.changed.notify_all();
    }
}

#[must_use]
pub fn walk_files_sync(root_dir: &Path, opts: &WalkOptions<'_>) -> WalkResult {
    let resolved_root = resolve_path(&root_dir.to_string_lossy(), None);
    let deadline = opts
        .timeout_ms
        .filter(|&ms| ms > 0)
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    let (root_prefix, mode, rules) = if opts.respect_gitignore {
        let ctx = load_ancestor_ignore_context_sync(
            &resolved_root,
            opts.ignore_cache,
            opts.ignore_boundary_root,
            deadline,
        );
        let mode = if opts.require_git_for_gitignore && !ctx.in_git_repo {
            IgnoreMode::NonGit
        } else {
            IgnoreMode::All
        };
        (ctx.root_prefix, mode, ctx.rules)
    } else {
        (String::new(), IgnoreMode::Off, Vec::new())
    };
    let mut base = resolved_root.clone();
    for _ in root_prefix.split('/').filter(|seg| !seg.is_empty()) {
        base.pop();
    }
    let walker = Walker {
        opts,
        deadline,
        root_prefix,
        denied: AtomicUsize::new(0),
        reused: AtomicUsize::new(0),
        read: AtomicUsize::new(0),
        rules_cut: AtomicBool::new(false),
    };
    let root = Frame {
        dir: resolved_root,
        rel: String::new(),
        depth: 0,
        chain: RuleChain::root(&base, rules),
        mode,
    };
    let mut done = walker.prefetch(root.clone());
    let mut result = WalkResult::default();
    walker.assemble(&root, &mut done, &mut 0, &mut result);
    if walker.rules_cut.into_inner() {
        result.timed_out = true;
        result.truncated = true;
    }
    result.permission_denied_count = walker.denied.into_inner();
    result.dirs_reused = walker.reused.into_inner();
    result.dirs_read = walker.read.into_inner();
    result
}

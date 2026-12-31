//! Scans a list of files for one or more queries: one read per file, in display order, on a
//! bounded set of workers, skipping every file that the content index rules out.

use super::scan::read_large_binary;
use super::{
    Arc, AtomicBool, AtomicUsize, BTreeMap, CompiledContentFilter, ContentSearchResult,
    FileContents, FileMatches, Instant, JoinSet, LazyDecodedBuffer, MAX_CONTENT_FILE_BYTES,
    MAX_CONTEXT_LINES, MAX_LARGE_FILE_BYTES_PER_SCAN, MAX_LARGE_FILE_MICROS,
    MAX_ORDINARY_FILE_BYTES, Ordering, OutputMode, Path, PathBuf, ReadFile, ScanPlan, ScannedFile,
    SearchQuery, SharedWalkResult, SkipReason, SkippedFile, SkippedFiles, TextFileEncoding,
    build_file_matches, build_scan_plan, clamp_usize_opt, cmp_utf16, read_scannable_file,
    relative_file, scan_file_bytes,
};
use crate::tools::batch_search::fit::{DEFAULT_TEXT_MATCHES, MAX_LOCATED_MATCHES};
use crate::utils::telemetry::{TelemetryCacheKind, record_cache_event};
use crate::utils::trigram::{FileStamp, GramQuery, IndexedFile};
use crate::utils::workspace_cache::content_index::{self, MAX_INDEXED_QUERIES};
use std::sync::atomic::AtomicU64;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

const FILES_PER_BATCH: usize = 64;
const MAX_WAITING_MULTIPLIER: usize = 4;
const MIN_MAX_WAITING: usize = 8;

const fn max_waiting_batches(workers: usize) -> usize {
    let scaled = workers.saturating_mul(MAX_WAITING_MULTIPLIER);
    if scaled > MIN_MAX_WAITING {
        scaled
    } else {
        MIN_MAX_WAITING
    }
}

enum ScanBuf<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
}

impl ScanBuf<'_> {
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Owned(bytes) => bytes.as_slice(),
            Self::Shared(bytes) => bytes.as_ref(),
        }
    }
}

/// One query, compiled for scanning.
pub(super) struct ContentSpec {
    max_results: usize,
    context_lines: usize,
    summary: bool,
    /// Absent when the file list already satisfies the query's path filters.
    filter: Option<CompiledContentFilter>,
    plan: ScanPlan,
    stop: AtomicBool,
    /// The time that the query may still spend on large files that it does not name.
    large_file_micros: AtomicU64,
}

impl ContentSpec {
    /// A directory search with a requested maximum also caps the matches per file, so that one
    /// file cannot use up the results.
    pub(super) fn compile(
        query: &SearchQuery,
        filter: Option<CompiledContentFilter>,
        is_file_target: bool,
    ) -> Result<Self, String> {
        let requested = query
            .max_results
            .as_ref()
            .map(|max| clamp_usize_opt(Some(max), 1, 200, DEFAULT_TEXT_MATCHES));
        let max_results = requested.unwrap_or(MAX_LOCATED_MATCHES);
        let per_file_cap = match requested {
            Some(max) if !is_file_target => max.min(50),
            _ => max_results,
        };
        let context_lines = clamp_usize_opt(query.context_lines.as_ref(), 0, MAX_CONTEXT_LINES, 0);
        Ok(Self {
            max_results,
            context_lines,
            summary: matches!(
                query.output_mode,
                OutputMode::Count | OutputMode::FilesWithMatches
            ),
            filter,
            plan: build_scan_plan(query, per_file_cap, context_lines)?,
            stop: AtomicBool::new(false),
            large_file_micros: AtomicU64::new(MAX_LARGE_FILE_MICROS),
        })
    }
}

/// The files to scan, in the order their matches are reported.
pub(super) struct ScanFiles {
    root: PathBuf,
    /// Workspace root used to key the on-disk content index catalog so multi-directory batches
    /// share one workspace catalog instead of fragmenting slots per subdirectory.
    catalog_root: PathBuf,
    files: Arc<[String]>,
    /// Positions in `files`, sorted by display path.
    order: Vec<usize>,
    display: Display,
    /// Whether results may come from, and feed, the content index.
    indexed: bool,
    /// The query names this one file, so the answer must say why it was not searched.
    is_named: bool,
}

enum Display {
    /// Every display path is this prefix plus the path below the root.
    Prefixed(String),
    Each(Vec<String>),
}

impl ScanFiles {
    pub(super) fn single(file: &Path, display: String) -> Self {
        Self {
            root: file.to_path_buf(),
            catalog_root: file.to_path_buf(),
            files: Arc::from([String::new()]),
            order: vec![0],
            display: Display::Each(vec![display]),
            indexed: false,
            is_named: true,
        }
    }

    /// `prefix` is the root relative to the workspace, or `None` when it lies outside.
    pub(super) fn under(
        root: &Path,
        files: Arc<[String]>,
        base_cwd: &Path,
        prefix: Option<&str>,
    ) -> Self {
        let mut order: Vec<usize> = (0..files.len()).collect();
        let sort = |order: &mut Vec<usize>, paths: &[String]| {
            order.sort_by(|&a, &b| match (paths.get(a), paths.get(b)) {
                (Some(a), Some(b)) => cmp_utf16(a, b),
                _ => a.cmp(&b),
            });
        };
        let display = if let Some(prefix) = prefix {
            sort(&mut order, &files);
            Display::Prefixed(if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}/")
            })
        } else {
            let each: Vec<String> = files
                .iter()
                .map(|rel| relative_file(base_cwd, &root.join(rel)))
                .collect();
            sort(&mut order, &each);
            Display::Each(each)
        };
        let catalog_root = if prefix.is_some() && root.starts_with(base_cwd) {
            base_cwd.to_path_buf()
        } else {
            root.to_path_buf()
        };
        Self {
            root: root.to_path_buf(),
            catalog_root,
            files,
            order,
            display,
            // Without a change time (or in one-shot CLI mode without disk cache), indexing is wasted work.
            indexed: content_index::should_index(),
            is_named: false,
        }
    }

    fn relative(&self, idx: usize) -> &str {
        self.files.get(idx).map_or("", String::as_str)
    }

    fn path(&self, idx: usize) -> PathBuf {
        match self.relative(idx) {
            "" => self.root.clone(),
            rel => self.root.join(rel),
        }
    }

    fn display(&self, idx: usize) -> String {
        match &self.display {
            Display::Prefixed(prefix) => format!("{prefix}{}", self.relative(idx)),
            Display::Each(each) => each.get(idx).cloned().unwrap_or_default(),
        }
    }
}

/// State shared by every worker of one scan.
struct Scan {
    specs: Vec<ContentSpec>,
    /// The gram condition of each query. Empty when the index is not in use.
    conditions: Vec<Option<GramQuery>>,
    files: ScanFiles,
    deadline: Instant,
    open_queries: AtomicUsize,
    stop: AtomicBool,
    reused: AtomicUsize,
    indexed: AtomicUsize,
    large_bytes_left: AtomicU64,
    /// Lets the workers of this scan take their large files one after the other. Without it, they
    /// would use up the time to wait for other searches on each other.
    large_file_lane: Mutex<()>,
}

/// The matches of each query, or the files it could not search.
type BatchHits = Vec<(usize, Result<ScannedFile, SkippedFile>)>;

/// Held while a large file is in memory. One at a time bounds the memory of all searches together.
///
/// The fields drop after the turn is released.
struct LargeFileTurn<'a> {
    _lane: MutexGuard<'a, ()>,
}

static LARGE_FILE_IN_MEMORY: Mutex<bool> = Mutex::new(false);
static LARGE_FILE_DONE: Condvar = Condvar::new();

impl<'a> LargeFileTurn<'a> {
    /// `None` means that other searches kept the turn until `end`.
    fn wait(lane: MutexGuard<'a, ()>, end: Instant) -> Option<Self> {
        let in_memory = LARGE_FILE_IN_MEMORY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let time = end.saturating_duration_since(Instant::now());
        let (mut in_memory, _) = LARGE_FILE_DONE
            .wait_timeout_while(in_memory, time, |in_memory| *in_memory)
            .unwrap_or_else(PoisonError::into_inner);
        if *in_memory {
            return None;
        }
        *in_memory = true;
        Some(Self { _lane: lane })
    }
}

impl Drop for LargeFileTurn<'_> {
    fn drop(&mut self) {
        *LARGE_FILE_IN_MEMORY
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = false;
        LARGE_FILE_DONE.notify_one();
    }
}

struct BatchOutput {
    timed_out: bool,
    hits: BatchHits,
}

impl Scan {
    /// Whether no query needs further results, or the time of the call is over.
    fn is_over(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || Instant::now() >= self.deadline
    }

    /// When a wait for the large files of other searches has to end. A search of one named file
    /// may wait for the whole call. Other searches also have small files to report.
    fn large_file_wait_end(&self) -> Instant {
        if self.files.is_named {
            self.deadline
        } else {
            let limit = Duration::from_micros(MAX_LARGE_FILE_MICROS);
            self.deadline.min(Instant::now() + limit)
        }
    }

    /// Reads a file of any supported size. A large file comes with the turn to keep it in memory,
    /// and is never indexed.
    fn read(
        &self,
        path: &Path,
        known: Option<FileStamp>,
    ) -> Result<(ReadFile, Option<LargeFileTurn<'_>>), SkipReason> {
        let use_index = !self.conditions.is_empty();
        match read_scannable_file(path, known, use_index, MAX_ORDINARY_FILE_BYTES) {
            Err(SkipReason::TooLarge) => {}
            read => return Ok((read?, None)),
        }
        // A binary file needs no search, so it must not use up the limits for large files.
        if let Some(binary) = read_large_binary(path)? {
            return Ok((binary, None));
        }
        let bytes = path.metadata().map_err(|_| SkipReason::Unreadable)?.len();
        if bytes > MAX_CONTENT_FILE_BYTES {
            return Err(SkipReason::TooLarge);
        }
        let lane = self
            .large_file_lane
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let left = self.large_bytes_left.load(Ordering::Relaxed);
        let left = left.checked_sub(bytes).ok_or(SkipReason::LargeFileLimit)?;
        if self.is_over() {
            return Err(SkipReason::LargeFileLimit);
        }
        let Some(turn) = LargeFileTurn::wait(lane, self.large_file_wait_end()) else {
            self.large_bytes_left.store(0, Ordering::Relaxed);
            return Err(SkipReason::LargeFileLimit);
        };
        self.large_bytes_left.store(left, Ordering::Relaxed);
        let read = read_scannable_file(path, None, false, MAX_CONTENT_FILE_BYTES)?;
        Ok((read, Some(turn)))
    }

    #[optimize(speed)]
    fn scan_batch(&self, range: std::ops::Range<usize>) -> BatchOutput {
        let positions = self.files.order.get(range).unwrap_or(&[]);
        let paths: Vec<PathBuf> = positions.iter().map(|&idx| self.files.path(idx)).collect();
        let use_index = !self.conditions.is_empty();
        let known = if use_index {
            content_index::lookup(
                paths.iter().map(|path| path.to_str().unwrap_or_default()),
                &self.conditions,
            )
        } else {
            Vec::new()
        };
        let mut out = BatchOutput {
            timed_out: false,
            hits: Vec::new(),
        };
        let mut fresh: Vec<(String, IndexedFile)> = Vec::new();
        let mut reread: Vec<(String, FileStamp, Arc<[u8]>)> = Vec::new();
        let mut reused = 0usize;
        'files: for (n, (&idx, path)) in positions.iter().zip(&paths).enumerate() {
            if self.stop.load(Ordering::Relaxed) || self.open_queries.load(Ordering::Relaxed) == 0 {
                break;
            }
            if Instant::now() >= self.deadline {
                out.timed_out = true;
                break;
            }
            let known = known.get(n).and_then(Option::as_ref);
            let wanted: Vec<usize> = self
                .specs
                .iter()
                .enumerate()
                .filter(|(_, spec)| {
                    !spec.stop.load(Ordering::Relaxed)
                        && spec
                            .filter
                            .as_ref()
                            .is_none_or(|f| f.matches_rel(self.files.relative(idx), false))
                })
                .map(|(query, _)| query)
                .collect();
            if wanted.is_empty() {
                continue;
            }
            let admitted = |query: &usize| known.is_none_or(|k| k.admits & (1 << *query) != 0);
            let skip = |queries: Vec<usize>, reason: SkipReason| {
                let file = self.files.display(idx);
                queries.into_iter().map(move |query| {
                    let file = file.clone();
                    (query, Err(SkippedFile { file, reason }))
                })
            };
            let mut unchanged = false;
            let mut large_file_turn = None;
            let mut text: Option<ScanBuf<'_>> = None;
            if let Some(known) = known {
                let ruled_out = !wanted.iter().any(admitted);
                if (ruled_out || known.text.is_some())
                    && FileStamp::read(path).is_some_and(|now| known.stamp.proves(&now))
                {
                    reused += 1;
                    if ruled_out {
                        continue;
                    }
                    unchanged = true;
                    text = known.text.as_deref().map(ScanBuf::Borrowed);
                }
            }
            if !unchanged {
                let read = match self.read(path, known.map(|k| k.stamp)) {
                    Ok((read, turn)) => {
                        large_file_turn = turn;
                        read
                    }
                    Err(SkipReason::LargeFileLimit) if self.is_over() => {
                        out.timed_out = true;
                        break;
                    }
                    Err(reason) => {
                        out.hits.extend(skip(wanted, reason));
                        continue;
                    }
                };
                unchanged = read.unchanged;
                reused += usize::from(unchanged);
                let raw_bytes = match read.contents {
                    FileContents::Text(bytes) => Some(bytes),
                    FileContents::Binary if self.files.is_named => {
                        out.hits.extend(skip(wanted, SkipReason::Binary));
                        continue;
                    }
                    FileContents::Binary | FileContents::Gone => None,
                };
                text = if let Some(bytes) = raw_bytes {
                    if let Some(key) = path.to_str() {
                        if let Some(file) = read.fresh {
                            fresh.push((key.to_owned(), file));
                            Some(ScanBuf::Owned(bytes))
                        } else if let (true, Some(known)) = (unchanged, known) {
                            let shared: Arc<[u8]> = Arc::from(bytes);
                            reread.push((key.to_owned(), known.stamp, Arc::clone(&shared)));
                            Some(ScanBuf::Shared(shared))
                        } else {
                            Some(ScanBuf::Owned(bytes))
                        }
                    } else {
                        Some(ScanBuf::Owned(bytes))
                    }
                } else {
                    if let (Some(key), Some(file)) = (path.to_str(), read.fresh) {
                        fresh.push((key.to_owned(), file));
                    }
                    None
                };
            }
            let Some(buf) = text else {
                continue;
            };
            let is_large = large_file_turn.is_some();
            let mut decoded = LazyDecodedBuffer::Unloaded;
            for query in wanted {
                let Some(spec) = self.specs.get(query) else {
                    continue;
                };
                if (unchanged && !admitted(&query)) || spec.stop.load(Ordering::Relaxed) {
                    continue;
                }
                // Only the worker that has the turn for large files changes this time.
                let time_left =
                    Duration::from_micros(spec.large_file_micros.load(Ordering::Relaxed));
                let is_limited = is_large && !self.files.is_named;
                if is_limited && time_left.is_zero() {
                    out.hits
                        .extend(skip(vec![query], SkipReason::LargeFileLimit));
                    continue;
                }
                let start = Instant::now();
                let end = if is_limited {
                    self.deadline.min(start + time_left)
                } else {
                    self.deadline
                };
                let is_over = || self.is_over() || Instant::now() >= end;
                let scanned = scan_file_bytes(
                    path,
                    || self.files.display(idx),
                    buf.as_bytes(),
                    &mut decoded,
                    &spec.plan,
                    &is_over,
                );
                if is_limited {
                    let left = time_left.saturating_sub(start.elapsed()).as_micros();
                    let left = u64::try_from(left).unwrap_or(u64::MAX);
                    spec.large_file_micros.store(left, Ordering::Relaxed);
                }
                match scanned {
                    Ok(Some(hit)) => out.hits.push((query, Ok(hit))),
                    Ok(None) => {}
                    Err(SkipReason::LargeFileLimit) => {
                        if self.is_over() {
                            out.timed_out = true;
                            break 'files;
                        }
                        out.hits
                            .extend(skip(vec![query], SkipReason::LargeFileLimit));
                    }
                    Err(reason) => out.hits.extend(skip(vec![query], reason)),
                }
            }
            drop((buf, decoded));
            drop(large_file_turn);
        }
        self.reused.fetch_add(reused, Ordering::Relaxed);
        self.indexed.fetch_add(fresh.len(), Ordering::Relaxed);
        content_index::record(fresh);
        content_index::record_texts(reread);
        out
    }

    fn finish_query(&self, query: usize) {
        if self
            .specs
            .get(query)
            .is_some_and(|spec| !spec.stop.swap(true, Ordering::Relaxed))
            && self.open_queries.fetch_sub(1, Ordering::Relaxed) == 1
        {
            self.stop.store(true, Ordering::Relaxed);
        }
    }
}

/// Collects one query's matches in display order until its result cap.
#[derive(Default)]
struct Collector {
    files: Vec<FileMatches>,
    total_matches: usize,
    any_file_truncated: bool,
    cap_reached: bool,
    permission_denied: bool,
    skipped: SkippedFiles,
}

impl Collector {
    fn skip(&mut self, skipped: SkippedFile) {
        if skipped.reason == SkipReason::PermissionDenied {
            self.permission_denied = true;
        } else {
            self.skipped.add(skipped);
        }
    }

    fn add(&mut self, spec: &ContentSpec, item: ScannedFile) {
        if spec.summary {
            if self.files.len() == spec.max_results {
                self.cap_reached = true;
                return;
            }
            self.files.push(FileMatches {
                file: item.rel_file,
                lines: Vec::new(),
                count: Some(item.count),
                encoding: (item.encoding == TextFileEncoding::Gb18030).then_some(item.encoding),
                is_generated_header: item.is_generated_header,
            });
            return;
        }
        self.any_file_truncated |= item.file_truncated;
        let room = spec.max_results.saturating_sub(self.total_matches);
        self.cap_reached = item.matched_lines.len() > room;
        let kept = item
            .matched_lines
            .get(..room)
            .unwrap_or(&item.matched_lines);
        if kept.is_empty() {
            return;
        }
        self.total_matches += kept.len();
        self.files.push(build_file_matches(
            item.rel_file,
            &item.lines,
            kept,
            spec.context_lines,
            item.encoding,
            item.is_generated_header,
        ));
    }

    fn into_result(self, scan_timed_out: bool, discovery: &Discovery) -> ContentSearchResult {
        // A query that reached its cap has its full answer, however the scan ended.
        let timed_out = scan_timed_out && !self.cap_reached;
        ContentSearchResult {
            files: self.files,
            total_matches: self.total_matches,
            truncated: self.cap_reached
                || timed_out
                || self.any_file_truncated
                || discovery.truncated,
            budget_exceeded: discovery.budget_exceeded || timed_out,
            permission_denied: self.permission_denied || discovery.permission_denied,
            skipped: self.skipped,
            reached_file_limit: discovery.truncated && !discovery.budget_exceeded,
        }
    }
}

/// What finding the files already says about the completeness of the results.
#[derive(Default)]
pub(super) struct Discovery {
    pub(super) truncated: bool,
    budget_exceeded: bool,
    permission_denied: bool,
}

impl From<&SharedWalkResult> for Discovery {
    fn from(walked: &SharedWalkResult) -> Self {
        Self {
            truncated: walked.truncated,
            budget_exceeded: walked.timed_out || walked.dirs_truncated,
            permission_denied: walked.permission_denied_count > 0,
        }
    }
}

/// Runs `specs` over `files` and returns one result per query.
pub(super) async fn scan_files(
    specs: Vec<ContentSpec>,
    files: ScanFiles,
    discovery: &Discovery,
    deadline: Instant,
) -> Result<Vec<ContentSearchResult>, String> {
    let conditions: Vec<Option<GramQuery>> = specs
        .iter()
        .map(|spec| spec.plan.required_grams.clone())
        .collect();
    let use_index = files.indexed
        && conditions.len() <= MAX_INDEXED_QUERIES
        && conditions.iter().any(Option::is_some);
    let file_count = files.order.len();
    let batch_count = file_count.div_ceil(FILES_PER_BATCH);
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get().clamp(2, 8))
        .min(batch_count.max(1));
    let scan = Arc::new(Scan {
        open_queries: AtomicUsize::new(specs.len()),
        specs,
        conditions: if use_index { conditions } else { Vec::new() },
        files,
        deadline,
        stop: AtomicBool::new(false),
        reused: AtomicUsize::new(0),
        indexed: AtomicUsize::new(0),
        large_bytes_left: AtomicU64::new(MAX_LARGE_FILE_BYTES_PER_SCAN),
        large_file_lane: Mutex::new(()),
    });
    if use_index && content_index::might_need_load(&scan.files.catalog_root) {
        let root = scan.files.catalog_root.clone();
        let load = tokio::task::spawn_blocking(move || content_index::load_saved(&root));
        // Loading the optional disk catalog runs off the async worker and must honor the deadline.
        let _ = tokio::time::timeout_at(deadline.into(), load).await;
    }

    let mut collectors: Vec<Collector> = scan.specs.iter().map(|_| Collector::default()).collect();
    let mut running: JoinSet<(usize, BatchOutput)> = JoinSet::new();
    let mut waiting: BTreeMap<usize, BatchOutput> = BTreeMap::new();
    let max_waiting = max_waiting_batches(workers);
    let mut next_to_start = 0usize;
    let mut next_to_collect = 0usize;
    let mut timed_out = false;

    let outcome = loop {
        while next_to_start < batch_count
            && running.len() < workers
            && waiting.len() < max_waiting
            && !scan.stop.load(Ordering::Relaxed)
        {
            if Instant::now() >= deadline {
                timed_out = true;
                break;
            }
            let (batch, worker) = (next_to_start, Arc::clone(&scan));
            running.spawn_blocking(move || {
                let start = batch * FILES_PER_BATCH;
                let end = (start + FILES_PER_BATCH).min(worker.files.order.len());
                (batch, worker.scan_batch(start..end))
            });
            next_to_start += 1;
        }
        if timed_out {
            break Ok(());
        }
        let joined = match tokio::time::timeout_at(deadline.into(), running.join_next()).await {
            Ok(Some(joined)) => joined,
            Ok(None) => break Ok(()),
            Err(_) => {
                timed_out = true;
                break Ok(());
            }
        };
        match joined {
            Ok((batch, output)) => waiting.insert(batch, output),
            Err(err) => break Err(format!("content scan batch failed: {err}")),
        };
        while let Some(output) = waiting.remove(&next_to_collect) {
            next_to_collect += 1;
            for (query, hit) in output.hits {
                let (Some(spec), Some(collector)) =
                    (scan.specs.get(query), collectors.get_mut(query))
                else {
                    continue;
                };
                if collector.cap_reached {
                    continue;
                }
                match hit {
                    Ok(item) => collector.add(spec, item),
                    Err(skipped) => collector.skip(skipped),
                }
                if collector.cap_reached {
                    scan.finish_query(query);
                }
            }
            timed_out |= output.timed_out;
        }
        if timed_out || scan.stop.load(Ordering::Relaxed) {
            break Ok(());
        }
    };
    scan.stop.store(true, Ordering::Relaxed);
    running.abort_all();
    outcome?;

    let (reused, indexed) = (
        scan.reused.load(Ordering::Relaxed),
        scan.indexed.load(Ordering::Relaxed),
    );
    if reused + indexed > 0 {
        record_cache_event(TelemetryCacheKind::Trigram, reused > indexed);
    }
    if indexed > 0 {
        let root = scan.files.catalog_root.clone();
        if content_index::is_oneshot_cli() {
            let save = tokio::task::spawn_blocking(move || content_index::save(&root));
            // One-shot `--cli` processes exit right after replying, so finish the save before
            // returning without holding results back past the deadline.
            let _ = tokio::time::timeout_at(deadline.into(), save).await;
        } else {
            // Long-lived MCP replies must not wait for disk writes; coalesce on one bounded
            // background worker.
            content_index::schedule_save(root);
        }
    }
    Ok(collectors
        .into_iter()
        .map(|collector| collector.into_result(timed_out, discovery))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_files_keys_subdirectories_by_workspace_root_and_external_paths_by_self() {
        let base = Path::new("/workspace/repo");
        let sub = Path::new("/workspace/repo/src/tools");
        let external = Path::new("/other/lib");
        let files: Arc<[String]> = Arc::from([String::from("mod.rs")]);

        let in_ws = ScanFiles::under(sub, Arc::clone(&files), base, Some("src/tools"));
        assert_eq!(in_ws.root, sub);
        assert_eq!(in_ws.catalog_root, base);
        assert_eq!(in_ws.display(0), "src/tools/mod.rs");

        let at_root = ScanFiles::under(base, Arc::clone(&files), base, Some(""));
        assert_eq!(at_root.catalog_root, base);
        assert_eq!(at_root.display(0), "mod.rs");

        let outside = ScanFiles::under(external, files, base, None);
        assert_eq!(outside.root, external);
        assert_eq!(outside.catalog_root, external);
    }

    #[test]
    fn waiting_backpressure_cap_scales_with_workers_and_stays_bounded() {
        assert_eq!(max_waiting_batches(1), 8);
        assert_eq!(max_waiting_batches(2), 8);
        assert_eq!(max_waiting_batches(4), 16);
        assert_eq!(max_waiting_batches(8), 32);
    }

    #[tokio::test]
    async fn ordered_multi_batch_scan_preserves_display_order_and_respects_cap()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let total_files = FILES_PER_BATCH * 3 + 11;
        let mut names = Vec::with_capacity(total_files);
        for i in 0..total_files {
            let name = format!("f_{i:04}.txt");
            let content = if i % 7 == 0 {
                format!("needle_hit_{i:04}\n")
            } else {
                format!("filler_line_{i:04}\n")
            };
            std::fs::write(tmp.path().join(&name), content)?;
            names.push(name);
        }
        let make_query = |max_results: Option<serde_json::Value>| SearchQuery {
            query_type: super::super::SearchQueryType::Text,
            pattern: "needle_hit_".to_owned(),
            case_sensitive: Some(true),
            output_mode: OutputMode::Content,
            path: None,
            cwd: None,
            glob: None,
            file_type: None,
            multiline: None,
            enclosing: None,
            dedup: None,
            group_noisy: None,
            sort_by: None,
            context_lines: None,
            max_results,
        };

        let files_arc: Arc<[String]> = Arc::from(names);
        let scan_all = ScanFiles::under(tmp.path(), Arc::clone(&files_arc), tmp.path(), Some(""));
        let specs_all = vec![ContentSpec::compile(&make_query(None), None, false)?];
        let deadline = Instant::now() + Duration::from_secs(10);
        let results = scan_files(specs_all, scan_all, &Discovery::default(), deadline).await?;
        let first = results.first().ok_or("missing result")?;
        let expected: Vec<String> = (0..total_files)
            .filter(|i| i % 7 == 0)
            .map(|i| format!("f_{i:04}.txt"))
            .collect();
        let actual: Vec<String> = first.files.iter().map(|f| f.file.clone()).collect();
        assert_eq!(actual, expected);

        let scan_capped = ScanFiles::under(tmp.path(), files_arc, tmp.path(), Some(""));
        let specs_capped = vec![ContentSpec::compile(
            &make_query(Some(serde_json::json!(5))),
            None,
            false,
        )?];
        let capped = scan_files(specs_capped, scan_capped, &Discovery::default(), deadline).await?;
        let capped_first = capped.first().ok_or("missing capped result")?;
        assert_eq!(capped_first.total_matches, 5);
        assert!(capped_first.truncated);
        let capped_files: Vec<String> = capped_first.files.iter().map(|f| f.file.clone()).collect();
        assert_eq!(capped_files, expected.get(..5).unwrap_or(&[]));
        Ok(())
    }
}

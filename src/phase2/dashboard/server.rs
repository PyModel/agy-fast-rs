//! Zero-dependency loopback-only HTTP/1.1 + live SSE dashboard server (`std::net::TcpListener`).

#![forbid(unsafe_code)]

use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::phase2::benchmark::discover_local_brain_dirs;
use crate::phase2::telemetry::{
    SourceEvents, TelemetrySource, discover_telemetry_sources, read_all_sources,
};
use crate::utils::telemetry::{connections::ConnectionSummary, is_telemetry_enabled, read_events};

use super::http::{
    SSE_RESPONSE_HEADER, finish_connection, finish_rejected_connection_nonblocking,
    parse_query_filter, read_http_request, respond_text, validate_local_request, write_json_error,
    write_simple_response, write_sse_event,
};
use super::ledger::{
    DashboardSnapshot, ScanProgress, StageTimings, TranscriptCorpusCache, TranscriptStatus,
    build_dashboard_snapshot_shared, serialize_snapshot_compact,
};
use super::{
    DashboardDataSources, DashboardQueryFilter, DashboardTimeWindow, EMBED_APP_JS,
    EMBED_INDEX_HTML, EMBED_STYLE_CSS,
};

mod cache;
mod watcher;
use cache::{
    CachedWindowSnapshot, SnapshotCacheKey, SnapshotJsonCache, SnapshotVersions, WindowCacheKey,
    WindowViewStore, snap_from_refresh, window_snapshot_unchanged,
};
use watcher::{compute_telemetry_fingerprint, run_watcher_loop};

const DEFAULT_PORT: u16 = 4878;
const MAX_HTTP_CONNS: usize = 32;
const MAX_SSE_CONNS: usize = 16;
const MAX_CACHED_WINDOWS: usize = 4;
const SSE_KEEPALIVE: Duration = Duration::from_secs(15);
const DEFAULT_POLL_MS: u64 = 250;
const TRANSCRIPT_POLL_EVERY_TICKS: u32 = 12;
const REDISCOVER_EVERY_TICKS: u32 = 40;

/// Configuration for [`DashboardServer`].
#[derive(Debug, Clone)]
pub struct DashboardServerConfig {
    pub port: Option<u16>,
    pub initial_window: DashboardTimeWindow,
    pub sources: DashboardDataSources,
    pub poll_interval_ms: u64,
}

impl Default for DashboardServerConfig {
    fn default() -> Self {
        Self {
            port: None,
            initial_window: DashboardTimeWindow {
                since_ms: None,
                until_ms: None,
                days: Some(super::DEFAULT_LIVE_DAYS),
            },
            sources: DashboardDataSources::default(),
            poll_interval_ms: DEFAULT_POLL_MS,
        }
    }
}

/// One `active_sse` slot. Dropping it releases the slot on early return or panic.
struct SseSlot<'a>(&'a SharedDashboardState);

impl<'a> SseSlot<'a> {
    fn acquire(state: &'a SharedDashboardState) -> Self {
        state.active_sse.fetch_add(1, Ordering::Relaxed);
        Self(state)
    }
}

impl Drop for SseSlot<'_> {
    fn drop(&mut self) {
        self.0.active_sse.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One `active_http` slot. Dropping it releases the slot, so a connection
/// thread that panics, or never starts (its closure is dropped unrun), cannot
/// leak the slot and push the server toward permanent 503s.
struct HttpSlot(Arc<SharedDashboardState>);

impl HttpSlot {
    fn acquire(state: &Arc<SharedDashboardState>) -> Self {
        state.active_http.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(state))
    }
}

impl Drop for HttpSlot {
    fn drop(&mut self) {
        self.0.active_http.fetch_sub(1, Ordering::Relaxed);
    }
}

struct SharedDashboardState {
    port: u16,
    sources_cfg: DashboardDataSources,
    telemetry_enabled: bool,
    telemetry_dir_display: String,
    transcript_roots: Vec<PathBuf>,
    telemetry_stores: RwLock<Vec<SourceEvents>>,
    connections: RwLock<ConnectionSummary>,
    telemetry_ms: Mutex<f64>,
    telemetry_version: AtomicU64,
    corpus: Mutex<TranscriptCorpusCache>,
    window_access_seq: AtomicU64,
    windows: RwLock<WindowViewStore>,
    cached_unfiltered_json: RwLock<SnapshotJsonCache>,
    #[cfg(test)]
    json_cache_hits: AtomicU64,
    initial_window: DashboardTimeWindow,
    init_key: WindowCacheKey,
    transcript_ready: AtomicBool,
    /// The first scan panicked, so the watcher has to do it.
    first_scan_failed: AtomicBool,
    transcript_version: AtomicU64,
    scan_progress: RwLock<ScanProgress>,
    notify_lock: Mutex<u64>,
    notify_cv: Condvar,
    shutdown: AtomicBool,
    active_http: AtomicUsize,
    active_sse: AtomicUsize,
}

impl SharedDashboardState {
    /// The transcripts on disk are the source, so a cache that a panic left behind is built again.
    fn lock_corpus(&self) -> MutexGuard<'_, TranscriptCorpusCache> {
        self.corpus.lock().unwrap_or_else(|poisoned| {
            let mut corpus = poisoned.into_inner();
            *corpus = corpus.rebuilt();
            self.corpus.clear_poison();
            corpus
        })
    }

    fn run_first_scan(&self, scan: impl FnOnce()) {
        if catch_unwind(AssertUnwindSafe(scan)).is_err() {
            self.first_scan_failed.store(true, Ordering::Release);
        }
    }

    fn bump_notify(&self) {
        if let Ok(mut seq) = self.notify_lock.lock() {
            *seq = seq.saturating_add(1);
            self.notify_cv.notify_all();
        }
    }

    pub(super) fn publish_transcript_version(&self) {
        self.transcript_version.fetch_add(1, Ordering::AcqRel);
        self.bump_notify();
    }

    fn current_notify_seq(&self) -> u64 {
        self.notify_lock.lock().map_or(0, |s| *s)
    }

    fn wait_for_change(&self, last_seq: u64, timeout: Duration) -> u64 {
        let Ok(guard) = self.notify_lock.lock() else {
            return last_seq;
        };
        let (guard, _) = self
            .notify_cv
            .wait_timeout_while(guard, timeout, |seq| {
                *seq == last_seq && !self.shutdown.load(Ordering::Acquire)
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard
    }

    fn active_telemetry_sources(&self) -> Vec<TelemetrySource> {
        self.sources_cfg
            .telemetry_sources
            .clone()
            .unwrap_or_else(discover_telemetry_sources)
    }

    fn read_telemetry_now(&self) -> (Vec<SourceEvents>, f64) {
        let start = Instant::now();
        let stores = match &self.sources_cfg.telemetry_sources {
            Some(list) => list
                .iter()
                .map(|src| SourceEvents {
                    source: src.clone(),
                    read: read_events(&src.paths),
                })
                .collect(),
            None => read_all_sources(),
        };
        let ms = (start.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
        (stores, ms)
    }

    fn next_access_seq(&self) -> u64 {
        self.window_access_seq
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1)
    }

    #[inline(never)]
    fn ensure_window_loaded(
        &self,
        window: DashboardTimeWindow,
        force_sync: bool,
    ) -> Arc<CachedWindowSnapshot> {
        let key = WindowCacheKey::from_window(window);
        let already = self.windows.read().ok().and_then(|store| store.get(key));
        if let Some(pinned) = already
            && !force_sync
            && pinned.window == window
        {
            pinned
                .last_used
                .store(self.next_access_seq(), Ordering::Relaxed);
            return pinned;
        }
        let mut corpus = self.lock_corpus();
        // Re-check under lock to avoid duplicate scans from concurrent tabs.
        let prev_snap = self.windows.read().ok().and_then(|store| store.get(key));
        if !force_sync
            && let Some(pinned) = prev_snap.as_ref()
            && pinned.window == window
        {
            pinned
                .last_used
                .store(self.next_access_seq(), Ordering::Relaxed);
            return Arc::clone(pinned);
        }

        let result = corpus.refresh_corpus(&self.transcript_roots, window, None);
        let corpus_gen = corpus.generation();
        let view_changed = prev_snap.as_deref().is_some_and(|prev| {
            !window_snapshot_unchanged(prev, &result.sessions, &result.skipped_files)
        });
        let pinned = snap_from_refresh(window, result, corpus_gen, self.next_access_seq());
        let evicted = self
            .windows
            .write()
            .is_ok_and(|mut store| store.upsert(key, Arc::clone(&pinned)));
        let is_init_key = key == self.init_key;
        let was_ready = if is_init_key {
            self.transcript_ready.swap(true, Ordering::AcqRel)
        } else {
            true
        };
        // Avoid invalidating other cached windows or broadcasting SSE updates on a pure cold load
        // of a secondary window or a no-op rolling minute rollover that changed zero sessions.
        // Release `corpus` before notifying SSE waiters so waiters never contend on scans.
        let should_bump_version = evicted || (is_init_key && !was_ready) || view_changed;
        drop(corpus);
        if should_bump_version {
            self.publish_transcript_version();
        }
        pinned
    }

    fn build_snapshot(
        &self,
        filter: &DashboardQueryFilter,
        wait_for_transcripts: bool,
    ) -> DashboardSnapshot {
        self.build_snapshot_with_window(filter, wait_for_transcripts, None)
    }

    #[inline(never)]
    fn build_snapshot_with_window(
        &self,
        filter: &DashboardQueryFilter,
        wait_for_transcripts: bool,
        pinned: Option<Arc<CachedWindowSnapshot>>,
    ) -> DashboardSnapshot {
        let key = WindowCacheKey::from_window(filter.window);
        let mut cached_win =
            pinned.or_else(|| self.windows.read().ok().and_then(|store| store.get(key)));
        let needs_refresh = match cached_win.as_deref() {
            None => wait_for_transcripts || key != self.init_key,
            Some(cw) => cw.window != filter.window,
        };
        if needs_refresh {
            cached_win = Some(self.ensure_window_loaded(filter.window, false));
        }

        let telemetry_ms = self.telemetry_ms.lock().map_or(0.0, |g| *g);
        let stores_guard = self.telemetry_stores.read().ok();
        let stores_slice: &[SourceEvents] = stores_guard.as_deref().map_or(&[], Vec::as_slice);
        let (sessions, skipped, progress, walk_ms, parse_ms, status) =
            if let Some(cw) = cached_win.as_deref() {
                (
                    cw.sessions.as_slice(),
                    cw.skipped_files.as_slice(),
                    cw.progress.clone(),
                    cw.walk_ms,
                    cw.parse_ms,
                    TranscriptStatus::Ready,
                )
            } else {
                let prog = self.scan_progress.read().map_or_default(|g| g.clone());
                let st = if self.transcript_ready.load(Ordering::Acquire) {
                    TranscriptStatus::Ready
                } else {
                    TranscriptStatus::Scanning
                };
                (&[][..], &[][..], prog, 0.0, 0.0, st)
            };

        build_dashboard_snapshot_shared(
            stores_slice,
            self.connections
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            self.telemetry_enabled,
            &self.telemetry_dir_display,
            sessions,
            skipped,
            filter,
            StageTimings {
                telemetry_ms,
                walk_ms,
                parse_ms,
                aggregate_ms: 0.0,
                total_ms: 0.0,
            },
            status,
            progress,
        )
    }

    fn snapshot_versions(&self) -> SnapshotVersions {
        SnapshotVersions {
            telemetry: self.telemetry_version.load(Ordering::Acquire),
            transcript: self.transcript_version.load(Ordering::Acquire),
            transcript_ready: self.transcript_ready.load(Ordering::Acquire),
        }
    }

    fn build_snapshot_json(
        &self,
        filter: &DashboardQueryFilter,
        wait_for_transcripts: bool,
    ) -> Result<Arc<str>, String> {
        let is_unfiltered = filter.tool.is_none()
            && filter.telemetry_surface.is_none()
            && filter.host_surface.is_none()
            && filter.model.is_none()
            && filter.session_kind.is_none();
        let key = WindowCacheKey::from_window(filter.window);
        if is_unfiltered {
            let needs_ensure = if wait_for_transcripts || key != self.init_key {
                true
            } else {
                self.windows
                    .read()
                    .ok()
                    .and_then(|store| store.get(key))
                    .is_some_and(|cw| cw.window != filter.window)
            };
            let ensured = if needs_ensure {
                Some(self.ensure_window_loaded(filter.window, false))
            } else {
                None
            };
            let versions = self.snapshot_versions();
            let cache_key = SnapshotCacheKey {
                window_key: key,
                since_ms: filter.window.since_ms,
                until_ms: filter.window.until_ms,
                versions,
            };
            if let Ok(guard) = self.cached_unfiltered_json.read()
                && let Some(hit) = guard.get(cache_key, self.next_access_seq())
            {
                #[cfg(test)]
                self.json_cache_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(hit);
            }
            // Re-read after capturing versions so we never pair a stale window with a newer version.
            let fresh_win = self
                .windows
                .read()
                .ok()
                .and_then(|store| store.get(key))
                .filter(|cw| cw.window == filter.window);
            let used_evicted_fallback = fresh_win.is_none() && ensured.is_some();
            let pinned = fresh_win.or(ensured);
            let has_window = pinned.is_some();
            let snap = self.build_snapshot_with_window(filter, false, pinned);
            let json: Arc<str> = Arc::from(serialize_snapshot_compact(&snap)?);
            if !used_evicted_fallback
                && (versions.transcript_ready || has_window)
                && self.snapshot_versions() == versions
                && let Ok(mut guard) = self.cached_unfiltered_json.write()
            {
                guard.insert(cache_key, Arc::clone(&json), self.next_access_seq());
            }
            return Ok(json);
        }
        let snap = self.build_snapshot(filter, wait_for_transcripts);
        serialize_snapshot_compact(&snap).map(Arc::from)
    }
}

/// Running loopback dashboard HTTP/1.1 + SSE server.
pub struct DashboardServer {
    addr: SocketAddr,
    state: Arc<SharedDashboardState>,
    accept_handle: Option<JoinHandle<()>>,
    scan_handle: Option<JoinHandle<()>>,
    watch_handle: Option<JoinHandle<()>>,
}

impl DashboardServer {
    /// Start the dashboard server bound strictly to loopback (`127.0.0.1`).
    #[optimize(size)]
    pub fn start(config: DashboardServerConfig) -> Result<Self, String> {
        let listener = bind_loopback(config.port)?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("Failed to read bound dashboard address: {err}"))?;
        if !addr.ip().is_loopback() {
            return Err("Refusing to run dashboard on a non-loopback address".to_owned());
        }

        let env_map: std::collections::BTreeMap<String, String> = std::env::vars().collect();
        let transcript_roots = config
            .sources
            .transcript_roots
            .clone()
            .unwrap_or_else(|| discover_local_brain_dirs(&env_map));
        let telemetry_enabled = config
            .sources
            .telemetry_enabled
            .unwrap_or_else(|| is_telemetry_enabled(None));
        let telem_sources = config
            .sources
            .telemetry_sources
            .clone()
            .unwrap_or_else(discover_telemetry_sources);
        let telemetry_dir_display = telem_sources
            .first()
            .map_or_else(String::new, |s| s.paths.telemetry_dir.display().to_string());

        let init_key = WindowCacheKey::from_window(config.initial_window);
        let state = Arc::new(SharedDashboardState {
            port: addr.port(),
            sources_cfg: config.sources,
            telemetry_enabled,
            telemetry_dir_display,
            transcript_roots,
            telemetry_stores: RwLock::new(Vec::new()),
            connections: RwLock::new(ConnectionSummary::collect(
                telem_sources.iter().map(|s| &s.paths),
            )),
            telemetry_ms: Mutex::new(0.0),
            telemetry_version: AtomicU64::new(1),
            corpus: Mutex::new(TranscriptCorpusCache::new()),
            window_access_seq: AtomicU64::new(0),
            windows: RwLock::new(WindowViewStore::new(init_key, MAX_CACHED_WINDOWS)),
            cached_unfiltered_json: RwLock::new(SnapshotJsonCache::new(
                init_key,
                MAX_CACHED_WINDOWS,
            )),
            #[cfg(test)]
            json_cache_hits: AtomicU64::new(0),
            initial_window: config.initial_window,
            init_key,
            transcript_ready: AtomicBool::new(false),
            first_scan_failed: AtomicBool::new(false),
            transcript_version: AtomicU64::new(0),
            scan_progress: RwLock::new(ScanProgress {
                phase: "scanning".to_owned(),
                done: false,
                ..ScanProgress::default()
            }),
            notify_lock: Mutex::new(0),
            notify_cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            active_http: AtomicUsize::new(0),
            active_sse: AtomicUsize::new(0),
        });

        // Capture fingerprint before preload so events appended during preload trigger a reload.
        let initial_fp = compute_telemetry_fingerprint(&telem_sources);
        // Preload NDJSON telemetry synchronously so initial `/` and `/api/snapshot` respond in < 50 ms.
        let (initial_stores, initial_ms) = state.read_telemetry_now();
        if let Ok(mut g) = state.telemetry_stores.write() {
            *g = initial_stores;
        }
        if let Ok(mut g) = state.telemetry_ms.lock() {
            *g = initial_ms;
        }

        let scan_state = Arc::clone(&state);
        let scan_handle = thread::Builder::new()
            .name("agy-fast-dash-scan".to_owned())
            .spawn(move || {
                scan_state.run_first_scan(|| {
                    let win = scan_state.initial_window;
                    let cb_state = Arc::clone(&scan_state);
                    let cb = move |prog: ScanProgress| {
                        if let Ok(mut g) = cb_state.scan_progress.write() {
                            *g = prog;
                        }
                        cb_state.bump_notify();
                    };
                    let mut corpus = scan_state.lock_corpus();
                    let key = scan_state.init_key;
                    let already_loaded = scan_state
                        .windows
                        .read()
                        .ok()
                        .and_then(|store| store.get(key))
                        .is_some();
                    if !already_loaded {
                        let result =
                            corpus.refresh_corpus(&scan_state.transcript_roots, win, Some(&cb));
                        let corpus_gen = corpus.generation();
                        let progress = result.progress.clone();
                        let seq = scan_state.next_access_seq();
                        if let Ok(mut store) = scan_state.windows.write() {
                            store.upsert(key, snap_from_refresh(win, result, corpus_gen, seq));
                        }
                        if let Ok(mut g) = scan_state.scan_progress.write() {
                            *g = progress;
                        }
                    }
                    let was_ready = scan_state.transcript_ready.swap(true, Ordering::AcqRel);
                    drop(corpus);
                    if !already_loaded || !was_ready {
                        scan_state.publish_transcript_version();
                    }
                });
            })
            .map_err(|err| format!("Failed to start transcript scan thread: {err}"))?;

        let watch_state = Arc::clone(&state);
        let poll_ms = config.poll_interval_ms.clamp(15, 1_000);
        let watch_handle = thread::Builder::new()
            .name("agy-fast-dash-watch".to_owned())
            .spawn(move || {
                run_watcher_loop(&watch_state, Duration::from_millis(poll_ms), initial_fp);
            })
            .map_err(|err| format!("Failed to start live watcher thread: {err}"))?;

        let accept_state = Arc::clone(&state);
        let accept_handle = thread::Builder::new()
            .name("agy-fast-dash-http".to_owned())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if accept_state.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        if accept_state.shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    };
                    if accept_state.active_http.load(Ordering::Relaxed) >= MAX_HTTP_CONNS {
                        let mut s = stream;
                        respond_text(&mut s, "503 Service Unavailable", b"Busy", false);
                        finish_rejected_connection_nonblocking(s);
                        continue;
                    }
                    let slot = HttpSlot::acquire(&accept_state);
                    let _ = thread::Builder::new()
                        .name("agy-fast-dash-conn".to_owned())
                        .spawn(move || {
                            // A second handle outlives the handler's, for a graceful close.
                            let closer = stream.try_clone();
                            handle_connection(stream, &slot.0);
                            if let Ok(closer) = closer {
                                finish_connection(closer);
                            }
                        });
                }
            })
            .map_err(|err| format!("Failed to start dashboard HTTP thread: {err}"))?;

        Ok(Self {
            addr,
            state,
            accept_handle: Some(accept_handle),
            scan_handle: Some(scan_handle),
            watch_handle: Some(watch_handle),
        })
    }

    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    #[must_use]
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.addr.port())
    }

    /// Gracefully stop background watcher, scanner, and HTTP listener threads.
    pub fn shutdown(&mut self) {
        self.state.shutdown.store(true, Ordering::Release);
        self.state.bump_notify();
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(h) = self.accept_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.watch_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.scan_handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for DashboardServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn bind_loopback(port: Option<u16>) -> Result<TcpListener, String> {
    if let Some(p) = port {
        return TcpListener::bind(("127.0.0.1", p))
            .map_err(|err| format!("Failed to bind dashboard on 127.0.0.1:{p}: {err}"));
    }
    match TcpListener::bind(("127.0.0.1", DEFAULT_PORT)) {
        Ok(listener) => Ok(listener),
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            TcpListener::bind(("127.0.0.1", 0))
                .map_err(|e| format!("Failed to bind dashboard on loopback ephemeral port: {e}"))
        }
        Err(err) => Err(format!(
            "Failed to bind dashboard on 127.0.0.1:{DEFAULT_PORT}: {err}"
        )),
    }
}

// The client fetches its snapshot on a versions event. A rolling window can
// expire data without any file or version changes, even after system sleep.
fn advance_live_window(window: &mut DashboardTimeWindow, now_ms: i64) -> bool {
    let Some(days) = window.days else {
        return false;
    };
    if window.until_ms.is_some() {
        return false;
    }
    let next = DashboardTimeWindow::rolling_days_at(days, now_ms, None);
    if *window == next {
        return false;
    }
    *window = next;
    true
}

fn handle_sse(
    mut stream: TcpStream,
    state: &SharedDashboardState,
    mut window: DashboardTimeWindow,
) {
    if state.active_sse.load(Ordering::Relaxed) >= MAX_SSE_CONNS {
        respond_text(
            &mut stream,
            "503 Service Unavailable",
            b"Too many SSE subscribers",
            false,
        );
        return;
    }
    let _sse_slot = SseSlot::acquire(state);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    if stream.write_all(SSE_RESPONSE_HEADER).is_err() || stream.flush().is_err() {
        return;
    }

    let mut last_seq = state.current_notify_seq();
    let mut last_versions = state.snapshot_versions();

    if write_sse_event(&mut stream, "versions", &last_versions.to_sse_json()).is_err() {
        return;
    }

    while !state.shutdown.load(Ordering::Acquire) {
        let next_seq = state.wait_for_change(last_seq, SSE_KEEPALIVE);
        if state.shutdown.load(Ordering::Acquire) {
            break;
        }
        let rolled = advance_live_window(&mut window, super::now_epoch_ms_i64());
        if next_seq == last_seq && !rolled {
            if stream.write_all(b": keepalive\n\n").is_err() || stream.flush().is_err() {
                break;
            }
            continue;
        }
        last_seq = next_seq;
        let versions = state.snapshot_versions();
        if versions == last_versions && !rolled {
            let prog = state.scan_progress.read().map_or_default(|g| g.clone());
            if let Ok(json) = serde_json::to_string(&prog)
                && write_sse_event(&mut stream, "progress", &json).is_err()
            {
                break;
            }
        } else {
            last_versions = versions;
            if write_sse_event(&mut stream, "versions", &versions.to_sse_json()).is_err() {
                break;
            }
        }
    }
}

fn handle_connection(mut stream: TcpStream, state: &SharedDashboardState) {
    let req = match read_http_request(&mut stream) {
        Ok(Some(req)) => req,
        Ok(None) => return,
        Err(status) => {
            respond_text(&mut stream, status, status.as_bytes(), false);
            return;
        }
    };

    if let Err(status) = validate_local_request(&req, state.port) {
        respond_text(
            &mut stream,
            status,
            b"Forbidden: loopback Host/Origin required",
            req.method == "HEAD",
        );
        return;
    }

    let head_only = match req.method.as_str() {
        "GET" => false,
        "HEAD" => true,
        _ => {
            respond_text(
                &mut stream,
                "405 Method Not Allowed",
                b"Method Not Allowed",
                false,
            );
            return;
        }
    };

    if req.path.contains("..") || req.path.contains('\\') {
        respond_text(&mut stream, "404 Not Found", b"Not Found", head_only);
        return;
    }

    match req.path.as_str() {
        "/" | "/index.html" | "/app.css" | "/app.js" | "/favicon.svg" => {
            let (ct, body) = match req.path.as_str() {
                "/app.css" => ("text/css; charset=utf-8", EMBED_STYLE_CSS.as_bytes()),
                "/app.js" => (
                    "application/javascript; charset=utf-8",
                    EMBED_APP_JS.as_bytes(),
                ),
                "/favicon.svg" => (
                    "image/svg+xml; charset=utf-8",
                    crate::phase2::installer::bundle::EMBEDDED_LOGO_SVG,
                ),
                _ => ("text/html; charset=utf-8", EMBED_INDEX_HTML.as_bytes()),
            };
            let _ = write_simple_response(&mut stream, "200 OK", ct, body, head_only);
        }
        "/api/health" => {
            let body = serde_json::json!({
                "ok": true,
                "service": "agy-fast",
                "defaultWindow": state.initial_window.is_default_live_window(),
                "transcriptReady": state.transcript_ready.load(Ordering::Acquire),
                "telemetryVersion": state.telemetry_version.load(Ordering::Acquire),
                "transcriptVersion": state.transcript_version.load(Ordering::Acquire),
            })
            .to_string();
            let _ = write_simple_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                body.as_bytes(),
                head_only,
            );
        }
        "/api/snapshot" => {
            let (filter, sync) = match parse_query_filter(&req.query, state.initial_window) {
                Ok(parsed) => parsed,
                Err(msg) => {
                    write_json_error(&mut stream, &msg, head_only);
                    return;
                }
            };
            match state.build_snapshot_json(&filter, sync) {
                Ok(body) => {
                    let _ = write_simple_response(
                        &mut stream,
                        "200 OK",
                        "application/json; charset=utf-8",
                        body.as_bytes(),
                        head_only,
                    );
                }
                Err(_) => {
                    respond_text(
                        &mut stream,
                        "500 Internal Server Error",
                        b"Serialization failed",
                        head_only,
                    );
                }
            }
        }
        "/api/events" if !head_only => match parse_query_filter(&req.query, state.initial_window) {
            Ok((filter, _)) => handle_sse(stream, state, filter.window),
            Err(msg) => write_json_error(&mut stream, &msg, false),
        },
        _ => {
            respond_text(&mut stream, "404 Not Found", b"Not Found", head_only);
        }
    }
}

#[cfg(test)]
mod tests;

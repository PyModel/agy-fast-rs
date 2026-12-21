//! Zero-dependency loopback-only HTTP/1.1 + live SSE dashboard server (`std::net::TcpListener`).

#![forbid(unsafe_code)]

use std::fs;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::phase2::benchmark::{AnalyzedSession, SkippedTranscriptFile, discover_local_brain_dirs};
use crate::phase2::telemetry::{
    SourceEvents, TelemetrySource, discover_telemetry_sources, read_all_sources,
};
use crate::utils::telemetry::{is_telemetry_enabled, read_events};

use super::http::{
    SSE_RESPONSE_HEADER, parse_query_filter, read_http_request, validate_local_request,
    write_simple_response, write_sse_event,
};
use super::ledger::{
    DashboardSnapshot, ScanProgress, StageTimings, TranscriptCorpusCache, TranscriptStatus,
    build_dashboard_snapshot, serialize_snapshot_compact,
};
use super::{
    DashboardDataSources, DashboardQueryFilter, DashboardTimeWindow, EMBED_APP_JS,
    EMBED_INDEX_HTML, EMBED_STYLE_CSS,
};

const DEFAULT_PORT: u16 = 4878;
const MAX_HTTP_CONNS: usize = 32;
const MAX_SSE_CONNS: usize = 16;
const MAX_CACHED_WINDOWS: usize = 4;
const SSE_KEEPALIVE: Duration = Duration::from_secs(15);
const DEFAULT_POLL_MS: u64 = 50;
const TRANSCRIPT_POLL_EVERY_TICKS: u32 = 40;
const REDISCOVER_EVERY_TICKS: u32 = 20;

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
                days: Some(7),
            },
            sources: DashboardDataSources::default(),
            poll_interval_ms: DEFAULT_POLL_MS,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedWindowSnapshot {
    sessions: Vec<AnalyzedSession>,
    skipped_files: Vec<SkippedTranscriptFile>,
    progress: ScanProgress,
    walk_ms: f64,
    parse_ms: f64,
    last_used: Arc<AtomicU64>,
}

struct WindowCacheEntry {
    window: DashboardTimeWindow,
    cache: TranscriptCorpusCache,
    last_used: Arc<AtomicU64>,
}

type WindowKey = (Option<i64>, Option<i64>);
type SnapshotCacheKey = (WindowKey, u64, u64, bool);

struct CachedSerializedJson {
    key: SnapshotCacheKey,
    json: String,
}

struct SharedDashboardState {
    port: u16,
    sources_cfg: DashboardDataSources,
    telemetry_enabled: bool,
    telemetry_dir_display: String,
    transcript_roots: Vec<PathBuf>,
    telemetry_stores: RwLock<Vec<SourceEvents>>,
    telemetry_ms: Mutex<f64>,
    telemetry_version: AtomicU64,
    corpus_caches: Mutex<Vec<(WindowKey, WindowCacheEntry)>>,
    window_access_seq: AtomicU64,
    windows: RwLock<Vec<(WindowKey, Arc<CachedWindowSnapshot>)>>,
    cached_unfiltered_json: RwLock<Option<CachedSerializedJson>>,
    initial_window: DashboardTimeWindow,
    transcript_ready: AtomicBool,
    transcript_version: AtomicU64,
    scan_progress: RwLock<ScanProgress>,
    notify_lock: Mutex<u64>,
    notify_cv: Condvar,
    shutdown: AtomicBool,
    active_http: AtomicUsize,
    active_sse: AtomicUsize,
}

impl SharedDashboardState {
    fn bump_notify(&self) {
        if let Ok(mut seq) = self.notify_lock.lock() {
            *seq = seq.saturating_add(1);
            self.notify_cv.notify_all();
        }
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

    fn evict_oldest_window_locked(
        &self,
        caches: &mut Vec<(WindowKey, WindowCacheEntry)>,
        keep: WindowKey,
    ) -> bool {
        let init_key = (self.initial_window.since_ms, self.initial_window.until_ms);
        let mut evicted = false;
        while caches.len() >= MAX_CACHED_WINDOWS {
            let oldest = |skip_init: bool| {
                caches
                    .iter()
                    .enumerate()
                    .filter(|(_, (k, _))| *k != keep && (!skip_init || *k != init_key))
                    .min_by_key(|(_, (_, e))| e.last_used.load(Ordering::Relaxed))
                    .map(|(i, (k, _))| (i, *k))
            };
            let Some((idx, victim_key)) = oldest(true).or_else(|| oldest(false)) else {
                break;
            };
            caches.swap_remove(idx);
            if let Ok(mut list) = self.windows.write() {
                list.retain(|(k, _)| *k != victim_key);
            }
            evicted = true;
        }
        evicted
    }

    #[inline(never)]
    fn ensure_window_loaded(
        &self,
        window: DashboardTimeWindow,
        force_sync: bool,
    ) -> Option<Arc<CachedWindowSnapshot>> {
        let key = (window.since_ms, window.until_ms);
        let already = self
            .windows
            .read()
            .ok()
            .and_then(|list| find_window(&list, key));
        if let Some(pinned) = already
            && !force_sync
        {
            pinned
                .last_used
                .store(self.next_access_seq(), Ordering::Relaxed);
            return Some(pinned);
        }
        let Ok(mut caches) = self.corpus_caches.lock() else {
            return None;
        };
        // Re-check under lock to avoid duplicate cold scans from concurrent tabs.
        if !force_sync
            && let Some(pinned) = self
                .windows
                .read()
                .ok()
                .and_then(|list| find_window(&list, key))
        {
            pinned
                .last_used
                .store(self.next_access_seq(), Ordering::Relaxed);
            return Some(pinned);
        }
        let existing_pos = caches.iter().position(|(k, _)| *k == key);
        let evicted = if existing_pos.is_some() {
            false
        } else {
            self.evict_oldest_window_locked(&mut caches, key)
        };
        let seq = self.next_access_seq();
        let entry = cache_entry_for(&mut caches, key, window, seq);
        let result = entry
            .cache
            .refresh_corpus(&self.transcript_roots, window, None);
        let changed = result.changed;
        let pinned = snap_from_refresh(result, Arc::clone(&entry.last_used));
        if let Ok(mut list) = self.windows.write() {
            upsert_window(&mut list, key, Arc::clone(&pinned));
        }
        if key == (self.initial_window.since_ms, self.initial_window.until_ms) {
            self.transcript_ready.store(true, Ordering::Release);
        }
        if changed || evicted {
            self.transcript_version.fetch_add(1, Ordering::AcqRel);
        }
        Some(pinned)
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
        let key = (filter.window.since_ms, filter.window.until_ms);
        let mut cached_win = pinned.or_else(|| {
            self.windows
                .read()
                .ok()
                .and_then(|list| find_window(&list, key))
        });
        if cached_win.is_none()
            && (wait_for_transcripts
                || key != (self.initial_window.since_ms, self.initial_window.until_ms))
        {
            cached_win = self.ensure_window_loaded(filter.window, false);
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
                let prog = self
                    .scan_progress
                    .read()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                let st = if self.transcript_ready.load(Ordering::Acquire) {
                    TranscriptStatus::Ready
                } else {
                    TranscriptStatus::Scanning
                };
                (&[][..], &[][..], prog, 0.0, 0.0, st)
            };

        build_dashboard_snapshot(
            stores_slice,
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

    fn snapshot_versions(&self) -> (u64, u64, bool) {
        (
            self.telemetry_version.load(Ordering::Acquire),
            self.transcript_version.load(Ordering::Acquire),
            self.transcript_ready.load(Ordering::Acquire),
        )
    }

    fn build_snapshot_json(
        &self,
        filter: &DashboardQueryFilter,
        wait_for_transcripts: bool,
    ) -> Result<String, String> {
        let is_unfiltered = filter.tool.is_none()
            && filter.telemetry_surface.is_none()
            && filter.host_surface.is_none()
            && filter.model.is_none()
            && filter.session_kind.is_none();
        let key = (filter.window.since_ms, filter.window.until_ms);
        if is_unfiltered {
            let ensured = if wait_for_transcripts
                || key != (self.initial_window.since_ms, self.initial_window.until_ms)
            {
                self.ensure_window_loaded(filter.window, false)
            } else {
                None
            };
            let versions = self.snapshot_versions();
            let cache_key = (key, versions.0, versions.1, versions.2);
            if let Ok(guard) = self.cached_unfiltered_json.read()
                && let Some(hit) = guard.as_ref()
                && hit.key == cache_key
            {
                return Ok(hit.json.clone());
            }
            // Re-read after capturing versions so we never pair a stale window with a newer version.
            let fresh_win = self
                .windows
                .read()
                .ok()
                .and_then(|list| find_window(&list, key));
            let used_evicted_fallback = fresh_win.is_none() && ensured.is_some();
            let pinned = fresh_win.or(ensured);
            let has_window = pinned.is_some();
            let snap = self.build_snapshot_with_window(filter, false, pinned);
            let json = serialize_snapshot_compact(&snap)?;
            if !used_evicted_fallback
                && (versions.2 || has_window)
                && self.snapshot_versions() == versions
                && let Ok(mut guard) = self.cached_unfiltered_json.write()
            {
                *guard = Some(CachedSerializedJson {
                    key: cache_key,
                    json: json.clone(),
                });
            }
            return Ok(json);
        }
        let snap = self.build_snapshot(filter, wait_for_transcripts);
        serialize_snapshot_compact(&snap)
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

        let state = Arc::new(SharedDashboardState {
            port: addr.port(),
            sources_cfg: config.sources,
            telemetry_enabled,
            telemetry_dir_display,
            transcript_roots,
            telemetry_stores: RwLock::new(Vec::new()),
            telemetry_ms: Mutex::new(0.0),
            telemetry_version: AtomicU64::new(1),
            corpus_caches: Mutex::new(Vec::with_capacity(MAX_CACHED_WINDOWS)),
            window_access_seq: AtomicU64::new(0),
            windows: RwLock::new(Vec::with_capacity(MAX_CACHED_WINDOWS)),
            cached_unfiltered_json: RwLock::new(None),
            initial_window: config.initial_window,
            transcript_ready: AtomicBool::new(false),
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
                let win = scan_state.initial_window;
                let cb_state = Arc::clone(&scan_state);
                let cb = move |prog: ScanProgress| {
                    if let Ok(mut g) = cb_state.scan_progress.write() {
                        *g = prog;
                    }
                    cb_state.bump_notify();
                };
                if let Ok(mut caches) = scan_state.corpus_caches.lock() {
                    let key = (win.since_ms, win.until_ms);
                    let seq = scan_state.next_access_seq();
                    let entry = cache_entry_for(&mut caches, key, win, seq);
                    let result =
                        entry
                            .cache
                            .refresh_corpus(&scan_state.transcript_roots, win, Some(&cb));
                    let progress = result.progress.clone();
                    if let Ok(mut list) = scan_state.windows.write() {
                        upsert_window(
                            &mut list,
                            key,
                            snap_from_refresh(result, Arc::clone(&entry.last_used)),
                        );
                    }
                    if let Ok(mut g) = scan_state.scan_progress.write() {
                        *g = progress;
                    }
                }
                scan_state.transcript_ready.store(true, Ordering::Release);
                scan_state.transcript_version.fetch_add(1, Ordering::AcqRel);
                scan_state.bump_notify();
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
                        eprintln!(
                            "DASHDIAG port {} accept: 503 at active_http {}",
                            accept_state.port,
                            accept_state.active_http.load(Ordering::Relaxed)
                        );
                        let mut s = stream;
                        respond_text(
                            &mut s,
                            "503 Service Unavailable",
                            b"Too many connections",
                            false,
                        );
                        continue;
                    }
                    let conn_state = Arc::clone(&accept_state);
                    accept_state.active_http.fetch_add(1, Ordering::Relaxed);
                    let spawned = thread::Builder::new()
                        .name("agy-fast-dash-conn".to_owned())
                        .spawn(move || {
                            handle_connection(stream, &conn_state);
                            conn_state.active_http.fetch_sub(1, Ordering::Relaxed);
                        });
                    if let Err(err) = spawned {
                        eprintln!(
                            "DASHDIAG port {} accept: conn thread spawn failed: {err}",
                            accept_state.port
                        );
                    }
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

#[derive(Debug, PartialEq, Eq)]
struct TelemetryFingerprint {
    file_count: usize,
    total_bytes: u64,
    max_mtime_ns: u128,
}

fn compute_telemetry_fingerprint(sources: &[TelemetrySource]) -> TelemetryFingerprint {
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    let mut max_mtime_ns = 0u128;
    for src in sources {
        let dir = &src.paths.telemetry_dir;
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !(name == "events.jsonl"
                || (name.starts_with("events.")
                    && std::path::Path::new(&name)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))))
            {
                continue;
            }
            let Ok(meta) = fs::metadata(entry.path()) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            file_count += 1;
            total_bytes = total_bytes.saturating_add(meta.len());
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            max_mtime_ns = max_mtime_ns.max(mtime);
        }
    }
    TelemetryFingerprint {
        file_count,
        total_bytes,
        max_mtime_ns,
    }
}

fn cache_entry_for(
    caches: &mut Vec<(WindowKey, WindowCacheEntry)>,
    key: WindowKey,
    window: DashboardTimeWindow,
    seq: u64,
) -> &mut WindowCacheEntry {
    let pos = if let Some(p) = caches.iter().position(|(k, _)| *k == key) {
        p
    } else {
        caches.push((
            key,
            WindowCacheEntry {
                window,
                cache: TranscriptCorpusCache::new(),
                last_used: Arc::new(AtomicU64::new(seq)),
            },
        ));
        caches.len() - 1
    };
    let entry = &mut caches[pos].1;
    entry.window = window;
    entry.last_used.store(seq, Ordering::Relaxed);
    entry
}

fn snap_from_refresh(
    result: super::ledger::CorpusRefreshResult,
    last_used: Arc<AtomicU64>,
) -> Arc<CachedWindowSnapshot> {
    Arc::new(CachedWindowSnapshot {
        sessions: result.sessions,
        skipped_files: result.skipped_files,
        progress: result.progress,
        walk_ms: result.walk_ms,
        parse_ms: result.parse_ms,
        last_used,
    })
}

fn upsert_window(
    list: &mut Vec<(WindowKey, Arc<CachedWindowSnapshot>)>,
    key: WindowKey,
    snap: Arc<CachedWindowSnapshot>,
) {
    if let Some((_, existing)) = list.iter_mut().find(|(k, _)| *k == key) {
        *existing = snap;
    } else {
        list.push((key, snap));
    }
}

fn find_window(
    list: &[(WindowKey, Arc<CachedWindowSnapshot>)],
    key: WindowKey,
) -> Option<Arc<CachedWindowSnapshot>> {
    list.iter()
        .find(|(k, _)| *k == key)
        .map(|(_, snap)| Arc::clone(snap))
}

fn run_watcher_loop(
    state: &SharedDashboardState,
    interval: Duration,
    mut last_fp: TelemetryFingerprint,
) {
    let mut sources = state.active_telemetry_sources();
    let rediscover_every = interval.saturating_mul(REDISCOVER_EVERY_TICKS);
    let transcript_every = interval.saturating_mul(TRANSCRIPT_POLL_EVERY_TICKS);
    let mut last_rediscover = Instant::now();
    let mut last_transcript = Instant::now();

    while !state.shutdown.load(Ordering::Acquire) {
        thread::sleep(interval);
        if state.shutdown.load(Ordering::Acquire) {
            break;
        }
        if last_rediscover.elapsed() >= rediscover_every {
            last_rediscover = Instant::now();
            if state.sources_cfg.telemetry_sources.is_none() {
                sources = state.active_telemetry_sources();
            }
        }
        let fp = compute_telemetry_fingerprint(&sources);
        if fp != last_fp {
            last_fp = fp;
            let (stores, ms) = state.read_telemetry_now();
            if let Ok(mut g) = state.telemetry_stores.write() {
                *g = stores;
            }
            if let Ok(mut g) = state.telemetry_ms.lock() {
                *g = ms;
            }
            state.telemetry_version.fetch_add(1, Ordering::AcqRel);
            state.bump_notify();
        }

        if last_transcript.elapsed() >= transcript_every
            && state.transcript_ready.load(Ordering::Acquire)
        {
            last_transcript = Instant::now();
            if let Ok(mut caches) = state.corpus_caches.lock() {
                let init_key = (state.initial_window.since_ms, state.initial_window.until_ms);
                let mut updates: Vec<(WindowKey, Arc<CachedWindowSnapshot>)> = Vec::new();
                let mut init_progress: Option<ScanProgress> = None;
                for (key, entry) in caches.iter_mut() {
                    let result =
                        entry
                            .cache
                            .refresh_corpus(&state.transcript_roots, entry.window, None);
                    if result.changed {
                        if *key == init_key {
                            init_progress = Some(result.progress.clone());
                        }
                        updates.push((
                            *key,
                            snap_from_refresh(result, Arc::clone(&entry.last_used)),
                        ));
                    }
                }
                if !updates.is_empty() {
                    if let Ok(mut list) = state.windows.write() {
                        for (key, snap) in updates {
                            upsert_window(&mut list, key, snap);
                        }
                    }
                    if let Some(prog) = init_progress
                        && let Ok(mut g) = state.scan_progress.write()
                    {
                        *g = prog;
                    }
                    state.transcript_version.fetch_add(1, Ordering::AcqRel);
                    state.bump_notify();
                }
            }
        }
    }
}

#[inline(never)]
fn respond_text(stream: &mut TcpStream, status: &str, body: &[u8], head_only: bool) {
    let _ = write_simple_response(stream, status, "text/plain; charset=utf-8", body, head_only);
}

fn handle_sse(mut stream: TcpStream, state: &SharedDashboardState, filter: &DashboardQueryFilter) {
    if state.active_sse.load(Ordering::Relaxed) >= MAX_SSE_CONNS {
        respond_text(
            &mut stream,
            "503 Service Unavailable",
            b"Too many SSE subscribers",
            false,
        );
        return;
    }
    state.active_sse.fetch_add(1, Ordering::Relaxed);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    if stream.write_all(SSE_RESPONSE_HEADER).is_err() || stream.flush().is_err() {
        state.active_sse.fetch_sub(1, Ordering::Relaxed);
        return;
    }

    let mut last_seq = state.current_notify_seq();
    let mut last_telem_ver = state.telemetry_version.load(Ordering::Acquire);
    let mut last_trans_ver = state.transcript_version.load(Ordering::Acquire);

    if let Ok(json) = state.build_snapshot_json(filter, false)
        && write_sse_event(&mut stream, "snapshot", &json).is_err()
    {
        state.active_sse.fetch_sub(1, Ordering::Relaxed);
        return;
    }

    while !state.shutdown.load(Ordering::Acquire) {
        let next_seq = state.wait_for_change(last_seq, SSE_KEEPALIVE);
        if state.shutdown.load(Ordering::Acquire) {
            break;
        }
        if next_seq == last_seq {
            if stream.write_all(b": keepalive\n\n").is_err() || stream.flush().is_err() {
                break;
            }
            continue;
        }
        last_seq = next_seq;
        let tv = state.telemetry_version.load(Ordering::Acquire);
        let trv = state.transcript_version.load(Ordering::Acquire);
        if tv != last_telem_ver || trv != last_trans_ver {
            last_telem_ver = tv;
            last_trans_ver = trv;
            if let Ok(json) = state.build_snapshot_json(filter, false)
                && write_sse_event(&mut stream, "snapshot", &json).is_err()
            {
                break;
            }
        } else {
            let prog = state
                .scan_progress
                .read()
                .map(|g| g.clone())
                .unwrap_or_default();
            if let Ok(json) = serde_json::to_string(&prog)
                && write_sse_event(&mut stream, "progress", &json).is_err()
            {
                break;
            }
        }
    }
    state.active_sse.fetch_sub(1, Ordering::Relaxed);
}

fn write_json_error(stream: &mut TcpStream, msg: &str, head_only: bool) {
    let escaped = serde_json::to_string(msg).unwrap_or_else(|_| "\"bad request\"".to_owned());
    let body = format!("{{\"error\":{escaped}}}");
    let _ = write_simple_response(
        stream,
        "400 Bad Request",
        "application/json; charset=utf-8",
        body.as_bytes(),
        head_only,
    );
}

fn handle_connection(mut stream: TcpStream, state: &SharedDashboardState) {
    let req = match read_http_request(&mut stream) {
        Ok(Some(req)) => req,
        Ok(None) => {
            eprintln!(
                "DASHDIAG port {} conn {:?}: empty request (EOF before any line)",
                state.port,
                stream.peer_addr()
            );
            return;
        }
        Err(status) => {
            eprintln!(
                "DASHDIAG port {} conn {:?}: read_http_request -> {status}",
                state.port,
                stream.peer_addr()
            );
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
            let body = format!(
                "{{\"ok\":true,\"transcriptReady\":{},\"telemetryVersion\":{},\"transcriptVersion\":{}}}",
                state.transcript_ready.load(Ordering::Acquire),
                state.telemetry_version.load(Ordering::Acquire),
                state.transcript_version.load(Ordering::Acquire),
            );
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
        "/api/events" if !head_only => {
            let (filter, _) = match parse_query_filter(&req.query, state.initial_window) {
                Ok(parsed) => parsed,
                Err(msg) => {
                    write_json_error(&mut stream, &msg, false);
                    return;
                }
            };
            handle_sse(stream, state, &filter);
        }
        _ => {
            respond_text(&mut stream, "404 Not Found", b"Not Found", head_only);
        }
    }
}

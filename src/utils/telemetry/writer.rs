//! Non-blocking bounded background writer for long-lived MCP sessions and direct
//! single-syscall writer for short-lived CLI/hook invocations.

use super::connections::{Lease, Leases, PULSE, PendingLeases};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::utils::fs_utils::create_strict_dir_0700;

use super::TelemetryEvent;
use super::storage::{
    RotationPolicy, TelemetryPaths, append_hook_attribution_strict,
    append_hook_attribution_to_verified_dir, append_line_strict, append_line_to_verified_dir,
    serialize_event_bounded,
};

const CHANNEL_CAPACITY: usize = 512;
const CLOSE_RETRY_INTERVAL: Duration = Duration::from_millis(1);

enum WriterMsg {
    Connection(Weak<Lease>),
    Event {
        event: Box<TelemetryEvent>,
        paths: TelemetryPaths,
        policy: RotationPolicy,
    },
    Flush(mpsc::SyncSender<()>),
    /// Final drain: also writes a gap marker for losses no later event will carry.
    Close(mpsc::SyncSender<()>),
}

struct BackgroundWriter {
    tx: mpsc::SyncSender<WriterMsg>,
    pending: Arc<PendingLeases>,
}

impl BackgroundWriter {
    fn channels() -> (Self, mpsc::Receiver<WriterMsg>, Leases) {
        let (tx, rx) = mpsc::sync_channel(CHANNEL_CAPACITY);
        let leases = Leases::default();
        let pending = Arc::clone(&leases.pending);
        (Self { tx, pending }, rx, leases)
    }

    fn register(&self, lease: Weak<Lease>) -> bool {
        match self.tx.try_send(WriterMsg::Connection(lease)) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(WriterMsg::Connection(lease))) => self.pending.push(lease),
            Err(_) => false,
        }
    }
}

static BG_WRITER: OnceLock<Option<BackgroundWriter>> = OnceLock::new();
static DROPPED_EVENTS: AtomicU64 = AtomicU64::new(0);

fn active_policy() -> RotationPolicy {
    RotationPolicy::default()
}

fn spawn_background_writer() -> Option<BackgroundWriter> {
    let (writer, rx, mut leases) = BackgroundWriter::channels();
    let spawned = thread::Builder::new()
        .name("agy-fast-telem".to_owned())
        .spawn(move || {
            let mut cached_dir: Option<(PathBuf, PathBuf)> = None;
            let mut last_target: Option<(TelemetryPaths, RotationPolicy, String)> = None;
            let mut pulse = Instant::now() + PULSE;
            loop {
                // Check the deadline even on a saturated queue. A busy server must not expire.
                if Instant::now() >= pulse {
                    leases.pulse();
                    pulse = Instant::now() + PULSE;
                }
                let msg = if let Ok(msg) = rx.try_recv() {
                    msg
                } else {
                    leases.drain_pending();
                    match rx.recv_timeout(pulse.saturating_duration_since(Instant::now())) {
                        Ok(msg) => msg,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                };
                match msg {
                    WriterMsg::Connection(weak) => leases.track(weak),
                    WriterMsg::Event {
                        mut event,
                        paths,
                        policy,
                    } => {
                        if event.is_hook_attribution() {
                            let _ = record_event(&event, &paths, policy, &mut cached_dir);
                        } else {
                            let carried = DROPPED_EVENTS.swap(0, Ordering::Relaxed);
                            event.dropped = event.dropped.saturating_add(carried);
                            if !record_event(&event, &paths, policy, &mut cached_dir) {
                                DROPPED_EVENTS
                                    .fetch_add(carried.saturating_add(1), Ordering::Relaxed);
                            }
                            last_target = Some((paths, policy, event.ws));
                        }
                    }
                    WriterMsg::Flush(ack) => {
                        leases.flush();
                        let _ = ack.try_send(());
                    }
                    WriterMsg::Close(ack) => {
                        leases.flush();
                        let pending = DROPPED_EVENTS.swap(0, Ordering::Relaxed);
                        if pending > 0
                            && let Some((paths, policy, ws)) = &last_target
                        {
                            let marker = TelemetryEvent::gap_marker(ws.clone(), pending);
                            if !record_event(&marker, paths, *policy, &mut cached_dir) {
                                DROPPED_EVENTS.fetch_add(pending, Ordering::Relaxed);
                            }
                        }
                        let _ = ack.try_send(());
                    }
                }
            }
        });
    spawned.ok().map(|_| writer)
}

/// Append one event through the cached verified directory. Returns `false` when nothing was
/// written, so the caller can count the loss.
fn record_event(
    event: &TelemetryEvent,
    paths: &TelemetryPaths,
    policy: RotationPolicy,
    cached_dir: &mut Option<(PathBuf, PathBuf)>,
) -> bool {
    let Some(line) = serialize_event_bounded(event) else {
        return false;
    };
    let verified = match cached_dir.as_ref() {
        Some((key, real)) if key == &paths.telemetry_dir => Some(real.clone()),
        _ => create_strict_dir_0700(&paths.telemetry_dir, &paths.strict_dirs).inspect(|real| {
            *cached_dir = Some((paths.telemetry_dir.clone(), real.clone()));
        }),
    };
    let Some(real_dir) = verified else {
        return false;
    };
    let written = if event.is_hook_attribution() {
        append_hook_attribution_to_verified_dir(&real_dir, &line, policy)
    } else {
        append_line_to_verified_dir(&real_dir, &line, policy)
    };
    if !written {
        // The directory may have been removed or replaced; verify it again next time.
        *cached_dir = None;
    }
    written
}

fn get_background_writer() -> Option<&'static BackgroundWriter> {
    BG_WRITER.get_or_init(spawn_background_writer).as_ref()
}

pub(super) fn register_connection(lease: Weak<Lease>) -> bool {
    get_background_writer().is_some_and(|writer| writer.register(lease))
}

pub(super) fn refresh_connection(lease: Weak<Lease>) {
    if let Some(writer) = get_background_writer() {
        let _ = writer.tx.try_send(WriterMsg::Connection(lease));
    }
}

/// Non-blocking enqueue onto the bounded background MCP telemetry thread (`< 1 us` hot path).
/// Never blocks the caller. A saturated channel counts the event as dropped; the next event this
/// process records carries the count in [`TelemetryEvent::dropped`].
pub fn enqueue_mcp_event(event: TelemetryEvent, paths: TelemetryPaths) {
    let Some(writer) = get_background_writer() else {
        DROPPED_EVENTS.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let msg = WriterMsg::Event {
        event: Box::new(event),
        paths,
        policy: active_policy(),
    };
    if writer.tx.try_send(msg).is_err() {
        DROPPED_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
}

/// A one-shot process cannot carry a dropped count into a later write.
/// Keep the diagnostic fixed, separate from stdout, and independent of the failed store.
fn report_oneshot_loss() {
    use std::io::Write;
    let _ = std::io::stderr().write_all(b"agy-fast: local telemetry write failed\n");
}

pub(crate) fn oneshot_paths() -> Option<TelemetryPaths> {
    if !super::is_telemetry_enabled(None) {
        return None;
    }
    let paths = super::resolve_telemetry_paths(None);
    if paths.is_none() {
        report_oneshot_loss();
    }
    paths
}

/// Best-effort, synchronous append for short-lived CLI and hook invocations.
pub fn write_oneshot_event(event: &TelemetryEvent, paths: &TelemetryPaths) {
    let written = serialize_event_bounded(event).is_some_and(|line| {
        if event.is_hook_attribution() {
            append_hook_attribution_strict(paths, &line, active_policy())
        } else {
            append_line_strict(paths, &line, active_policy())
        }
    });
    if !written {
        report_oneshot_loss();
    }
}

/// Drain all queued background MCP telemetry events, waiting at most `timeout`.
pub fn flush_background(timeout: Duration) {
    let Some(Some(writer)) = BG_WRITER.get() else {
        return;
    };
    let (ack_tx, ack_rx) = mpsc::sync_channel::<()>(1);
    if writer.tx.try_send(WriterMsg::Flush(ack_tx)).is_ok() {
        let _ = ack_rx.recv_timeout(timeout);
    }
}

/// Drain the queue before the process exits, waiting about `timeout` in all (a retry sleep and
/// thread scheduling can add a little). Losses that no later
/// event carried are written as one gap marker. A full queue is retried until the deadline, so the
/// writer can drain it and still receive the close.
pub fn close_background(timeout: Duration) {
    let Some(Some(writer)) = BG_WRITER.get() else {
        return;
    };
    let deadline = Instant::now() + timeout;
    let (ack_tx, ack_rx) = mpsc::sync_channel::<()>(1);
    let mut msg = WriterMsg::Close(ack_tx);
    loop {
        match writer.tx.try_send(msg) {
            Ok(()) => break,
            Err(mpsc::TrySendError::Full(back)) if Instant::now() < deadline => {
                msg = back;
                thread::sleep(CLOSE_RETRY_INTERVAL);
            }
            Err(_) => return,
        }
    }
    let _ = ack_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
}

/// Sum of [`TelemetryEvent::dropped`] over events and gap markers: what MCP servers failed to
/// record. A loss is uncounted only when neither a later event nor the shutdown marker landed.
#[must_use]
pub fn dropped_event_count<'a>(events: impl IntoIterator<Item = &'a TelemetryEvent>) -> u64 {
    events
        .into_iter()
        .fold(0u64, |acc, ev| acc.saturating_add(ev.dropped))
}

#[test]
fn quiet_registration_survives_a_full_event_queue_and_departed_servers()
-> Result<(), Box<dyn std::error::Error>> {
    use super::connections::ConnectionSummary;
    const SERVERS: usize = 8;
    let home = tempfile::tempdir()?;
    let paths = TelemetryPaths {
        cache_dir: home.path().to_owned(),
        telemetry_dir: home.path().join("store"),
        strict_dirs: vec![home.path().to_owned()],
    };
    let (writer, rx, mut leases) = BackgroundWriter::channels();
    for _ in 0..CHANNEL_CAPACITY {
        writer.tx.try_send(WriterMsg::Event {
            event: Box::new(TelemetryEvent::gap_marker("test".to_owned(), 1)),
            paths: paths.clone(),
            policy: active_policy(),
        })?;
    }

    for _ in 0..CHANNEL_CAPACITY {
        let departed = Arc::new(Lease::new(&paths));
        assert!(writer.register(Arc::downgrade(&departed)));
    }
    let quiet: Vec<_> = (0..SERVERS).map(|_| Arc::new(Lease::new(&paths))).collect();
    let start = std::sync::Barrier::new(SERVERS);
    thread::scope(|scope| {
        for server in &quiet {
            scope.spawn(|| {
                start.wait();
                assert!(writer.register(Arc::downgrade(server)));
            });
        }
    });
    for _ in 0..CHANNEL_CAPACITY {
        assert!(matches!(rx.try_recv(), Ok(WriterMsg::Event { .. })));
    }
    assert!(!paths.telemetry_dir.exists());
    leases.pulse();
    assert_eq!(ConnectionSummary::collect([&paths]).loaded, SERVERS);
    drop(quiet);
    leases.flush();
    assert_eq!(
        ConnectionSummary::collect([&paths]),
        ConnectionSummary::default()
    );
    Ok(())
}

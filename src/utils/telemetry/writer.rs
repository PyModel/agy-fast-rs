//! Non-blocking bounded background writer for long-lived MCP sessions and direct
//! single-syscall writer for short-lived CLI/hook invocations.

use super::config::Consent;
use super::connections::{Lease, Leases, PULSE, PendingLeases, UNAVAILABLE_WARNING};
use super::ledger::Ledger;
use super::recorder::{Record, Recorder};
use super::warning::Warning;
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, OnceLock, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use super::TelemetryEvent;
use super::storage::{
    RotationPolicy, TelemetryPaths, append_hook_attribution_strict, append_line_strict,
    serialize_event_bounded,
};

const CHANNEL_CAPACITY: usize = 512;
const SEND_RETRY_INTERVAL: Duration = Duration::from_millis(1);
const WARNING_TIMEOUT: Duration = Duration::from_millis(500);

enum WriterMsg {
    Connection(Weak<Lease>),
    Event(Record),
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

    /// A full queue is retried until the deadline, so the writer can drain it and still receive
    /// this. Returns whether the writer finished in time.
    fn send_and_wait(
        &self,
        msg: impl FnOnce(mpsc::SyncSender<()>) -> WriterMsg,
        timeout: Duration,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        let (ack_tx, ack_rx) = mpsc::sync_channel::<()>(1);
        let mut msg = msg(ack_tx);
        loop {
            match self.tx.try_send(msg) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(back)) if Instant::now() < deadline => {
                    msg = back;
                    thread::sleep(SEND_RETRY_INTERVAL);
                }
                Err(_) => return false,
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        ack_rx.recv_timeout(left).is_ok()
    }
}

static BG_WRITER: OnceLock<BackgroundWriter> = OnceLock::new();
static LEDGER: Ledger = Ledger::new();
/// The first loss of a server is enough to tell the user.
pub(super) static LOSS_WARNING: Warning = Warning::new(report_loss);

fn active_policy() -> RotationPolicy {
    RotationPolicy::default()
}

/// What the writer thread owns. It outlives a panic in one step.
struct Worker {
    rx: mpsc::Receiver<WriterMsg>,
    recorder: Recorder,
    leases: Leases,
    pulse: Instant,
}

impl Worker {
    /// A panic must not end the thread: every later event of this process would be lost, and the
    /// connection would look dead.
    fn run(mut self) {
        loop {
            match catch_unwind(AssertUnwindSafe(|| self.step())) {
                Ok(ControlFlow::Continue(())) => {}
                Ok(ControlFlow::Break(())) => return,
                Err(_) => self.recorder.recover_from_panic(),
            }
        }
    }

    fn step(&mut self) -> ControlFlow<()> {
        // Check the deadlines even on a saturated queue. A busy server must not expire.
        if Instant::now() >= self.pulse {
            // Set it first, so a panic in the pulse does not repeat at once.
            self.pulse = Instant::now() + PULSE;
            self.leases.pulse();
        }
        self.recorder.retry_if_due();
        let msg = if let Ok(msg) = self.rx.try_recv() {
            msg
        } else {
            self.leases.drain_pending();
            let retry_at = self.recorder.retry_at();
            let wake = retry_at.map_or(self.pulse, |at| at.min(self.pulse));
            let wait = wake.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(wait) {
                Ok(msg) => msg,
                Err(mpsc::RecvTimeoutError::Timeout) => return ControlFlow::Continue(()),
                Err(mpsc::RecvTimeoutError::Disconnected) => return ControlFlow::Break(()),
            }
        };
        LEDGER.settle_lost(|lost| self.recorder.lose(lost));
        match msg {
            WriterMsg::Connection(weak) => self.leases.track(weak),
            WriterMsg::Event(record) => self.recorder.record(record),
            WriterMsg::Flush(ack) => {
                self.leases.flush();
                self.recorder.drain();
                let _ = ack.try_send(());
            }
            WriterMsg::Close(ack) => {
                self.leases.flush();
                self.recorder.close();
                let _ = ack.try_send(());
            }
        }
        ControlFlow::Continue(())
    }
}

fn spawn_background_writer() -> Option<BackgroundWriter> {
    let (writer, rx, leases) = BackgroundWriter::channels();
    let worker = Worker {
        rx,
        recorder: Recorder::new(),
        leases,
        pulse: Instant::now() + PULSE,
    };
    let spawned = thread::Builder::new()
        .name("agy-fast-telem".to_owned())
        .spawn(move || worker.run());
    spawned.ok().map(|_| writer)
}

/// Starts the writer at the first use. When the system refuses the thread, the next use tries again.
fn get_background_writer() -> Option<&'static BackgroundWriter> {
    if let Some(writer) = BG_WRITER.get() {
        return Some(writer);
    }
    let writer = spawn_background_writer()?;
    // When another caller was faster, this drops the sender, and the second thread ends.
    Some(BG_WRITER.get_or_init(|| writer))
}

pub(super) fn register_connection(lease: Weak<Lease>) -> bool {
    get_background_writer().is_some_and(|writer| writer.register(lease))
}

pub(super) fn refresh_connection(lease: Weak<Lease>) {
    if let Some(writer) = get_background_writer() {
        let _ = writer.tx.try_send(WriterMsg::Connection(lease));
    }
}

/// Queues an event whose caller has already checked that telemetry is on.
pub fn enqueue_mcp_event(event: TelemetryEvent, paths: TelemetryPaths) {
    enqueue_event(event, paths, Consent::Granted);
}

/// Non-blocking enqueue onto the bounded background MCP telemetry thread (`< 1 us` hot path).
/// Never blocks the caller, and reads no file. A saturated channel counts the event as dropped; the
/// next event this process records carries the count in [`TelemetryEvent::dropped`]. The writer asks
/// `consent` just before it stores the event or takes over the count.
pub(super) fn enqueue_event(event: TelemetryEvent, paths: TelemetryPaths, consent: Consent) {
    let record = Record {
        event: Box::new(event),
        paths,
        policy: active_policy(),
        _ticket: Some(LEDGER.open(&consent)),
        consent,
    };
    let unsent = match get_background_writer() {
        Some(writer) => match writer.tx.try_send(WriterMsg::Event(record)) {
            Ok(()) => return,
            Err(mpsc::TrySendError::Full(msg) | mpsc::TrySendError::Disconnected(msg)) => msg,
        },
        None => WriterMsg::Event(record),
    };
    if let WriterMsg::Event(record) = unsent {
        LEDGER.refuse(&record.consent);
    }
}

/// A one-shot process cannot carry a dropped count into a later write, and a server with a broken
/// store may never get to.
/// Keep the diagnostic fixed, separate from stdout, and independent of the failed store.
pub(super) fn report_loss() {
    use std::io::Write;
    let _ = std::io::stderr().write_all(b"agy-fast: local telemetry write failed\n");
}

pub(crate) fn oneshot_paths() -> Option<TelemetryPaths> {
    if !super::is_telemetry_enabled(None) {
        return None;
    }
    let paths = super::resolve_telemetry_paths(None);
    if paths.is_none() {
        report_loss();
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
        report_loss();
    }
}

/// Drain all queued background MCP telemetry events, waiting at most `timeout`.
pub fn flush_background(timeout: Duration) {
    if let Some(writer) = BG_WRITER.get() {
        writer.send_and_wait(WriterMsg::Flush, timeout);
    }
}

/// Drain the queue before the process exits, waiting about `timeout` in all (a retry sleep and
/// thread scheduling can add a little). Losses that no later event carried are written as one gap
/// marker. When the time ends first, the process exits before the writer can tell the user, so this
/// does. A warning that nobody reads adds at most half a second.
pub fn close_background(timeout: Duration) {
    if !settles_all(BG_WRITER.get(), &LEDGER, timeout) {
        LOSS_WARNING.give();
    }
    let deadline = Instant::now() + WARNING_TIMEOUT;
    for warning in [&LOSS_WARNING, &UNAVAILABLE_WARNING] {
        warning.finish(deadline.saturating_duration_since(Instant::now()));
    }
}

/// Closes the writer. Without one, because the system refused the thread, only the ledger knows
/// what was lost.
fn settles_all(writer: Option<&BackgroundWriter>, ledger: &Ledger, timeout: Duration) -> bool {
    writer.is_some_and(|writer| writer.send_and_wait(WriterMsg::Close, timeout))
        || !ledger.has_unsettled()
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
fn the_writer_goes_on_after_a_panic() -> Result<(), Box<dyn std::error::Error>> {
    use super::recorder::Outcome;

    let (writer, rx, leases) = BackgroundWriter::channels();
    let (stored_tx, stored) = mpsc::channel();
    let worker = Worker {
        rx,
        recorder: Recorder::with_sink(Box::new(move |record| {
            let event = &record.event;
            if event.ws == "panics" {
                std::panic::resume_unwind(Box::new("test"));
            }
            let _ = stored_tx.send((event.ws.clone(), event.dropped));
            Outcome::Written
        })),
        leases,
        pulse: Instant::now() + PULSE,
    };
    let thread = thread::spawn(move || worker.run());
    for ws in ["first", "panics", "next"] {
        let mut event = TelemetryEvent::gap_marker(ws.to_owned(), 0);
        event.tool = "batch_search".to_owned();
        writer.tx.send(WriterMsg::Event(Record {
            event: Box::new(event),
            paths: TelemetryPaths {
                cache_dir: "store".into(),
                telemetry_dir: "store".into(),
                strict_dirs: Vec::new(),
            },
            policy: active_policy(),
            consent: Consent::Granted,
            _ticket: None,
        }))?;
    }
    drop(writer);
    assert!(thread.join().is_ok());
    let stored: Vec<_> = stored.iter().collect();
    assert_eq!(stored, [("first".to_owned(), 0), ("next".to_owned(), 1)]);
    Ok(())
}

#[test]
fn a_loss_without_a_writer_is_not_settled() {
    let env = [("AGY_FAST_TELEMETRY".to_owned(), "0".to_owned())];
    let opted_out = Consent::Saved(Some(Arc::new(env.into())));
    let ledger = Ledger::new();
    assert!(settles_all(None, &ledger, Duration::ZERO));
    ledger.refuse(&opted_out);
    assert!(settles_all(None, &ledger, Duration::ZERO));
    ledger.refuse(&Consent::Granted);
    assert!(!settles_all(None, &ledger, Duration::ZERO));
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
        writer.tx.try_send(WriterMsg::Event(Record {
            event: Box::new(TelemetryEvent::gap_marker("test".to_owned(), 1)),
            paths: paths.clone(),
            policy: active_policy(),
            consent: Consent::Granted,
            _ticket: None,
        }))?;
    }

    for _ in 0..CHANNEL_CAPACITY {
        let departed = Arc::new(Lease::new(&paths, Consent::Granted));
        assert!(writer.register(Arc::downgrade(&departed)));
    }
    let quiet: Vec<_> = (0..SERVERS)
        .map(|_| Arc::new(Lease::new(&paths, Consent::Granted)))
        .collect();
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
        assert!(matches!(rx.try_recv(), Ok(WriterMsg::Event(_))));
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

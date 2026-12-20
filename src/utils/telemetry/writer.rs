//! Non-blocking bounded background writer for long-lived MCP sessions and direct
//! single-syscall writer for short-lived CLI/hook invocations.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, mpsc};
use std::thread;
use std::time::Duration;

use crate::utils::fs_utils::create_strict_dir_0700;

use super::TelemetryEvent;
use super::storage::{
    RotationPolicy, TelemetryPaths, append_line_strict, append_line_to_verified_dir,
    serialize_event_bounded,
};

const CHANNEL_CAPACITY: usize = 512;

enum WriterMsg {
    Event {
        event: Box<TelemetryEvent>,
        paths: TelemetryPaths,
        policy: RotationPolicy,
    },
    Flush(mpsc::SyncSender<()>),
}

struct BackgroundWriter {
    tx: mpsc::SyncSender<WriterMsg>,
}

static BG_WRITER: OnceLock<Option<BackgroundWriter>> = OnceLock::new();
static DROPPED_EVENTS: AtomicU64 = AtomicU64::new(0);

fn active_policy() -> RotationPolicy {
    RotationPolicy::default()
}

fn spawn_background_writer() -> Option<BackgroundWriter> {
    let (tx, rx) = mpsc::sync_channel::<WriterMsg>(CHANNEL_CAPACITY);
    let spawned = thread::Builder::new()
        .name("agy-fast-telem".to_owned())
        .spawn(move || {
            let mut cached_dir: Option<(PathBuf, PathBuf)> = None;
            while let Ok(msg) = rx.recv() {
                match msg {
                    WriterMsg::Event {
                        event,
                        paths,
                        policy,
                    } => {
                        let Some(line) = serialize_event_bounded(&event) else {
                            continue;
                        };
                        let verified = match &cached_dir {
                            Some((key, real)) if key == &paths.telemetry_dir => Some(real.clone()),
                            _ => create_strict_dir_0700(&paths.telemetry_dir, &paths.strict_dirs)
                                .inspect(|real| {
                                    cached_dir = Some((paths.telemetry_dir.clone(), real.clone()));
                                }),
                        };
                        let Some(real_dir) = verified else {
                            continue;
                        };
                        if !append_line_to_verified_dir(&real_dir, &line, policy) {
                            // Directory may have been removed or replaced; clear cache and fail open.
                            cached_dir = None;
                        }
                    }
                    WriterMsg::Flush(ack) => {
                        let _ = ack.try_send(());
                    }
                }
            }
        });
    spawned.ok().map(|_| BackgroundWriter { tx })
}

fn get_background_writer() -> Option<&'static BackgroundWriter> {
    BG_WRITER.get_or_init(spawn_background_writer).as_ref()
}

/// Non-blocking enqueue onto the bounded background MCP telemetry thread (`< 1 us` hot path).
/// Never blocks the caller; increments the drop counter if the channel is saturated.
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

/// Direct single-syscall append for short-lived `--cli` and `session-start` invocations.
pub fn write_oneshot_event(event: &TelemetryEvent, paths: &TelemetryPaths) {
    if let Some(line) = serialize_event_bounded(event) {
        let _ = append_line_strict(paths, &line, active_policy());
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

/// Number of telemetry events dropped due to bounded channel saturation.
#[must_use]
pub fn dropped_event_count() -> u64 {
    DROPPED_EVENTS.load(Ordering::Relaxed)
}

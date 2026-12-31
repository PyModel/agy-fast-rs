//! Keeps the events of a long-lived server until its store takes them.
//!
//! A store can refuse a write for a short time: another process holds the lock, the disk is full,
//! or the directory is being replaced. The events then wait in memory, up to a limit, and go out in
//! their order. Each event that is lost is counted, and the next one that lands carries the count.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::config::Consent;
use super::ledger::Ticket;
use super::storage::{
    Append, EVENTS_STREAM, HOOK_ATTR_STREAM, RotationPolicy, TelemetryPaths, append_line_to_stream,
    serialize_event_bounded,
};
use super::{TelemetryEvent, writer};
use crate::utils::fs_utils::create_strict_dir_0700;

const MAX_WAITING: usize = 256;
const FIRST_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(30);

pub(super) struct Record {
    pub(super) event: Box<TelemetryEvent>,
    pub(super) paths: TelemetryPaths,
    pub(super) policy: RotationPolicy,
    pub(super) consent: Consent,
    /// Held only for its drop. Without one, nobody waits for this event.
    pub(super) _ticket: Option<Ticket>,
}

impl Record {
    /// Hook observations are not calls, so a lost one is not a lost call.
    fn is_call(&self) -> bool {
        !self.event.is_hook_attribution()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Written,
    /// The store did not take the event. It can later.
    Refused,
    /// No store can take this event.
    Invalid,
    /// The user turned telemetry off during the attempt.
    Denied,
}

pub(super) type Sink = Box<dyn FnMut(&Record) -> Outcome + Send>;

/// Where a gap marker goes when no later event carries the losses.
struct Target {
    paths: TelemetryPaths,
    policy: RotationPolicy,
    ws: String,
    consent: Consent,
}

pub(super) struct Recorder {
    sink: Sink,
    waiting: VecDeque<Record>,
    retry_at: Option<Instant>,
    retry_wait: Duration,
    lost: u64,
    /// What a panic in the current write loses.
    at_risk: u64,
    last_target: Option<Target>,
}

impl Recorder {
    pub(super) fn new() -> Self {
        Self::with_sink(store_sink())
    }

    /// `sink` decides what happens to each event.
    pub(super) const fn with_sink(sink: Sink) -> Self {
        Self {
            sink,
            waiting: VecDeque::new(),
            retry_at: None,
            retry_wait: FIRST_RETRY,
            lost: 0,
            at_risk: 0,
            last_target: None,
        }
    }

    /// When the writer must wake to try the waiting events again.
    pub(super) const fn retry_at(&self) -> Option<Instant> {
        self.retry_at
    }

    pub(super) fn retry_if_due(&mut self) {
        if self.retry_at.is_some_and(|at| Instant::now() >= at) {
            self.drain();
        }
    }

    pub(super) fn record(&mut self, mut record: Record) {
        if !record.consent.is_granted() {
            self.drop_denied();
            return;
        }
        if record.is_call() {
            self.last_target = Some(Target {
                paths: record.paths.clone(),
                policy: record.policy,
                ws: record.event.ws.clone(),
                consent: record.consent.clone(),
            });
        }
        // An event does not try a store before the time of its retry, because each attempt can wait
        // for a lock while the queue fills.
        let store = &record.paths.telemetry_dir;
        let is_held = self
            .waiting
            .iter()
            .any(|waiting| waiting.paths.telemetry_dir == *store);
        if !is_held {
            match self.write(&mut record) {
                Outcome::Refused => {}
                Outcome::Written | Outcome::Invalid => return,
                Outcome::Denied => {
                    self.drop_denied();
                    return;
                }
            }
        }
        if self.waiting.len() >= MAX_WAITING
            && let Some(oldest) = self.waiting.pop_front()
        {
            // A server that shares this list can have opted out since.
            self.lose(u64::from(oldest.is_call() && oldest.consent.is_granted()));
        }
        self.waiting.push_back(record);
        if self.retry_at.is_none() {
            self.wait_for_retry();
        }
    }

    /// Nobody asks again until the next retry, and the user can have allowed it by then.
    fn drop_denied(&mut self) {
        self.waiting.retain(|waiting| waiting.consent.is_granted());
    }

    fn wait_for_retry(&mut self) {
        self.retry_at = Some(Instant::now() + self.retry_wait);
        self.retry_wait = (self.retry_wait * 2).min(MAX_RETRY);
    }

    /// Tries each waiting event once. After a refusal, the later events of that store wait too, so
    /// they stay in order and one broken store does not hold up another.
    pub(super) fn drain(&mut self) {
        let mut refused: Vec<PathBuf> = Vec::new();
        let mut at = 0;
        while let Some(next) = self.waiting.get(at) {
            if refused.contains(&next.paths.telemetry_dir) {
                at += 1;
                continue;
            }
            // Only this one leaves the list, so a panic loses no other and changes no order.
            let Some(mut record) = self.waiting.remove(at) else {
                break;
            };
            // An event that waited must not land after the user turned telemetry off.
            if !record.consent.is_granted() {
                continue;
            }
            if self.write(&mut record) == Outcome::Refused {
                refused.push(record.paths.telemetry_dir.clone());
                self.waiting.insert(at, record);
                at += 1;
            }
        }
        if self.waiting.is_empty() {
            self.retry_at = None;
            self.retry_wait = FIRST_RETRY;
        } else {
            self.wait_for_retry();
        }
    }

    fn write(&mut self, record: &mut Record) -> Outcome {
        let is_call = record.is_call();
        let carried = if is_call {
            std::mem::take(&mut self.lost)
        } else {
            0
        };
        let own = record.event.dropped;
        record.event.dropped = own.saturating_add(carried);
        self.at_risk = carried.saturating_add(u64::from(is_call));
        let outcome = (self.sink)(record);
        let at_risk = std::mem::take(&mut self.at_risk);
        match outcome {
            Outcome::Written => {}
            Outcome::Refused | Outcome::Denied => {
                record.event.dropped = own;
                self.lost = self.lost.saturating_add(carried);
            }
            Outcome::Invalid => self.lose(at_risk),
        }
        outcome
    }

    /// The last chance before the process ends: what still cannot be written is lost, and one
    /// marker records all losses that no event carried.
    pub(super) fn close(&mut self) {
        self.drain();
        // The user can have opted out during the last attempt.
        let is_lost = |waiting: &&Record| waiting.is_call() && waiting.consent.is_granted();
        let unwritten = self.waiting.iter().filter(is_lost).count();
        self.lose(u64::try_from(unwritten).unwrap_or(u64::MAX));
        // Only now, because the tickets of these events make a late exit warn.
        self.waiting.clear();
        self.retry_at = None;
        self.retry_wait = FIRST_RETRY;

        let Some(target) = &self.last_target else {
            return;
        };
        if self.lost == 0 || !target.consent.is_granted() {
            return;
        }
        let marker = Record {
            event: Box::new(TelemetryEvent::gap_marker(target.ws.clone(), self.lost)),
            paths: target.paths.clone(),
            policy: target.policy,
            consent: target.consent.clone(),
            _ticket: None,
        };
        // The count stays until the marker is there, so neither a refusal nor a panic loses it.
        if (self.sink)(&marker) == Outcome::Written {
            self.lost = 0;
        }
    }

    /// Counts what the write that panicked would have stored.
    pub(super) fn recover_from_panic(&mut self) {
        let at_risk = std::mem::take(&mut self.at_risk);
        self.lose(at_risk);
    }

    /// Counts losses. The first one warns the user.
    pub(super) fn lose(&mut self, count: u64) {
        if count == 0 {
            return;
        }
        self.lost = self.lost.saturating_add(count);
        writer::LOSS_WARNING.give();
    }
}

/// Appends to the store of each event. It verifies a directory again when a write fails, because
/// the directory may have been removed or replaced.
fn store_sink() -> Sink {
    let mut verified: Option<(PathBuf, PathBuf)> = None;
    Box::new(move |record| {
        let paths = &record.paths;
        let Some(line) = serialize_event_bounded(&record.event) else {
            return Outcome::Invalid;
        };
        let real_dir = match verified.take() {
            Some((key, real)) if key == paths.telemetry_dir => Some(real),
            _ => create_strict_dir_0700(&paths.telemetry_dir, &paths.strict_dirs),
        };
        let Some(real_dir) = real_dir else {
            return Outcome::Refused;
        };
        let stream = if record.event.is_hook_attribution() {
            HOOK_ATTR_STREAM
        } else {
            EVENTS_STREAM
        };
        let is_allowed = || record.consent.is_granted();
        match append_line_to_stream(&real_dir, &line, record.policy, stream, is_allowed) {
            Append::Refused => return Outcome::Refused,
            Append::Denied => return Outcome::Denied,
            Append::Written => {}
        }
        verified = Some((paths.telemetry_dir.clone(), real_dir));
        Outcome::Written
    })
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use super::super::storage::StreamLock;
    use super::*;

    type Log = Arc<Mutex<Vec<(String, u64)>>>;

    /// A recorder whose store takes an event when `takes` returns the outcome `Written`.
    fn recorder(
        mut takes: impl FnMut(&TelemetryEvent, &TelemetryPaths) -> Outcome + Send + 'static,
    ) -> (Recorder, Log) {
        let log = Log::default();
        let stored = Arc::clone(&log);
        let sink: Sink = Box::new(move |record| {
            let outcome = takes(&record.event, &record.paths);
            if outcome == Outcome::Written
                && let Ok(mut stored) = stored.lock()
            {
                stored.push((record.event.ws.clone(), record.event.dropped));
            }
            outcome
        });
        (Recorder::with_sink(sink), log)
    }

    fn call(name: &str, store: &str) -> Record {
        let mut event = TelemetryEvent::gap_marker(name.to_owned(), 0);
        event.tool = "batch_search".to_owned();
        Record {
            event: Box::new(event),
            paths: TelemetryPaths {
                cache_dir: PathBuf::from(store),
                telemetry_dir: PathBuf::from(store),
                strict_dirs: Vec::new(),
            },
            policy: RotationPolicy::default(),
            consent: Consent::Granted,
            _ticket: None,
        }
    }

    fn stored(log: &Log) -> Vec<(String, u64)> {
        log.lock().map_or_default(|log| log.clone())
    }

    fn named(events: &[(&str, u64)]) -> Vec<(String, u64)> {
        let owned = |&(name, dropped): &(&str, u64)| (name.to_owned(), dropped);
        events.iter().map(owned).collect()
    }

    #[test]
    fn a_refused_event_waits_and_keeps_its_place() {
        let mut refusals = 1;
        let (mut recorder, log) = recorder(move |_, _| {
            if refusals == 0 {
                return Outcome::Written;
            }
            refusals -= 1;
            Outcome::Refused
        });
        recorder.record(call("a", "s"));
        assert!(recorder.retry_at().is_some());
        recorder.record(call("b", "s"));
        assert_eq!(stored(&log), [], "`b` must not overtake `a`");
        recorder.drain();
        assert_eq!(stored(&log), named(&[("a", 0), ("b", 0)]));
        assert_eq!(recorder.retry_at(), None);
    }

    #[test]
    fn a_broken_store_does_not_hold_up_another_one() {
        let (mut recorder, log) = recorder(|_, paths| {
            if paths.telemetry_dir.ends_with("bad") {
                Outcome::Refused
            } else {
                Outcome::Written
            }
        });
        for (name, store) in [("a", "bad"), ("b", "good"), ("c", "bad"), ("d", "good")] {
            recorder.record(call(name, store));
        }
        assert_eq!(stored(&log), named(&[("b", 0), ("d", 0)]), "at once");
        recorder.drain();
        assert_eq!(stored(&log).len(), 2);
        assert_eq!(recorder.waiting.len(), 2);
    }

    #[test]
    fn retries_slow_down_to_a_limit() {
        let (mut recorder, _) = recorder(|_, _| Outcome::Refused);
        recorder.record(call("a", "s"));
        for _ in 0..20 {
            recorder.drain();
        }
        assert_eq!(recorder.retry_wait, MAX_RETRY);
        assert_eq!(recorder.waiting.len(), 1, "time alone loses no event");
    }

    #[test]
    fn a_full_list_drops_and_counts_the_oldest() {
        let is_open = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&is_open);
        let (mut recorder, log) = recorder(move |_, _| {
            if gate.load(Ordering::Relaxed) {
                Outcome::Written
            } else {
                Outcome::Refused
            }
        });
        for n in 0..MAX_WAITING + 3 {
            recorder.record(call(&n.to_string(), "s"));
        }
        assert_eq!(recorder.waiting.len(), MAX_WAITING);
        is_open.store(true, Ordering::Relaxed);
        recorder.drain();
        let stored = stored(&log);
        assert_eq!(stored.len(), MAX_WAITING);
        assert_eq!(stored[0], ("3".to_owned(), 3), "the first one carries it");
        assert!(stored[1..].iter().all(|(_, dropped)| *dropped == 0));
    }

    /// Nothing tries the store between these steps, so only the setting at each call can decide.
    #[test]
    fn calls_during_an_opt_out_are_neither_stored_nor_lost()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let env = ["AGY_FAST_CACHE_DIR", "HOME", "USERPROFILE"];
        let env = env.map(|key| (key.to_owned(), home.clone()));
        let consent = Consent::Saved(Some(Arc::new(env.into())));
        let save = |is_on: bool| {
            let config = format!("{{\"telemetry\":{is_on}}}");
            std::fs::write(tmp.path().join("config.json"), config)
        };
        let is_open = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&is_open);
        let (mut recorder, log) = recorder(move |_, _| {
            if gate.load(Ordering::Relaxed) {
                Outcome::Written
            } else {
                Outcome::Refused
            }
        });
        let ask = |name: &str| Record {
            consent: consent.clone(),
            ..call(name, "s")
        };

        save(true)?;
        recorder.record(ask("before"));
        save(false)?;
        for _ in 0..MAX_WAITING + 10 {
            recorder.record(ask("during"));
        }
        assert!(recorder.waiting.is_empty(), "the waiting event goes too");
        save(true)?;
        is_open.store(true, Ordering::Relaxed);
        recorder.record(ask("after"));
        assert_eq!(stored(&log), named(&[("after", 0)]));

        // No call follows this opt-out, so only the retry can notice it.
        is_open.store(false, Ordering::Relaxed);
        recorder.record(ask("waits"));
        save(false)?;
        is_open.store(true, Ordering::Relaxed);
        recorder.drain();
        assert_eq!(stored(&log), named(&[("after", 0)]));
        assert!(recorder.waiting.is_empty());
        Ok(())
    }

    /// Two servers of one process share the list.
    #[test]
    fn an_event_that_leaves_a_full_list_after_an_opt_out_is_no_loss() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let env = ["AGY_FAST_CACHE_DIR", "HOME", "USERPROFILE"];
        let env = env.map(|key| (key.to_owned(), tmp.path().to_string_lossy().into_owned()));
        let consent = Consent::Saved(Some(Arc::new(env.into())));
        let (mut recorder, _) = recorder(|_, _| Outcome::Refused);
        for _ in 0..MAX_WAITING {
            recorder.record(Record {
                consent: consent.clone(),
                ..call("a", "first")
            });
        }
        std::fs::write(tmp.path().join("config.json"), r#"{"telemetry":false}"#)?;
        recorder.record(call("b", "second"));
        assert_eq!(recorder.waiting.len(), MAX_WAITING);
        assert_eq!(recorder.lost, 0);
        Ok(())
    }

    #[test]
    fn an_opt_out_during_the_last_attempt_is_no_loss() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let env = ["AGY_FAST_CACHE_DIR", "HOME", "USERPROFILE"];
        let env = env.map(|key| (key.to_owned(), tmp.path().to_string_lossy().into_owned()));
        let consent = Consent::Saved(Some(Arc::new(env.into())));
        let config = tmp.path().join("config.json");
        let is_closing = Arc::new(AtomicBool::new(false));
        let closing = Arc::clone(&is_closing);
        let (mut recorder, _) = recorder(move |_, _| {
            if closing.load(Ordering::Relaxed) {
                assert!(std::fs::write(&config, r#"{"telemetry":false}"#).is_ok());
            }
            Outcome::Refused
        });
        for name in ["a", "b"] {
            recorder.record(Record {
                consent: consent.clone(),
                ..call(name, "s")
            });
        }
        assert_eq!(recorder.waiting.len(), 2);
        is_closing.store(true, Ordering::Relaxed);
        recorder.close();
        assert_eq!(recorder.lost, 0);
        assert!(recorder.waiting.is_empty());
        Ok(())
    }

    #[test]
    fn a_panic_during_a_retry_changes_no_order() {
        let is_open = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&is_open);
        let (mut recorder, log) = recorder(move |event, _| match event.ws.as_str() {
            _ if gate.load(Ordering::Relaxed) => Outcome::Written,
            "b" => std::panic::resume_unwind(Box::new("test")),
            _ => Outcome::Refused,
        });
        for (name, store) in [("a", "s"), ("b", "other"), ("c", "s")] {
            recorder.waiting.push_back(call(name, store));
        }
        assert!(catch_unwind(AssertUnwindSafe(|| recorder.drain())).is_err());
        recorder.recover_from_panic();
        is_open.store(true, Ordering::Relaxed);
        recorder.drain();
        assert_eq!(stored(&log), named(&[("a", 1), ("c", 0)]));
    }

    #[test]
    fn a_panic_at_the_marker_keeps_the_count() {
        let (mut recorder, log) = recorder(|event, _| match event.ws.as_str() {
            "next" => Outcome::Written,
            _ if event.is_gap_marker() => std::panic::resume_unwind(Box::new("test")),
            _ => Outcome::Invalid,
        });
        for _ in 0..2 {
            recorder.record(call("lost", "s"));
        }
        assert!(catch_unwind(AssertUnwindSafe(|| recorder.close())).is_err());
        recorder.recover_from_panic();
        recorder.record(call("next", "s"));
        assert_eq!(stored(&log), named(&[("next", 2)]));
    }

    /// The attempt waits for the lock, and the user turns telemetry off during that wait.
    #[test]
    fn an_opt_out_during_an_attempt_is_no_loss() -> std::io::Result<()> {
        let (mut recorder, log) = recorder(|event, _| match event.ws.as_str() {
            "lost" => Outcome::Invalid,
            "denied" => Outcome::Denied,
            _ => Outcome::Written,
        });
        for name in ["lost", "denied", "next"] {
            recorder.record(call(name, "s"));
        }
        assert_eq!(stored(&log), named(&[("next", 1)]), "only `lost` counts");
        assert_eq!(recorder.retry_at(), None);

        let tmp = tempfile::tempdir()?;
        let dir = std::fs::canonicalize(tmp.path())?;
        let policy = RotationPolicy::default();
        let line = serialize_event_bounded(&call("a", "s").event)
            .ok_or_else(|| std::io::Error::other("no line"))?;
        for (is_allowed, expected) in [(false, Append::Denied), (true, Append::Written)] {
            let mut has_lock = false;
            let outcome = append_line_to_stream(&dir, &line, policy, EVENTS_STREAM, || {
                let name = EVENTS_STREAM.lock_name;
                has_lock = StreamLock::acquire_exclusive(&dir, name, Duration::ZERO).is_none();
                is_allowed
            });
            assert_eq!(outcome, expected);
            assert!(has_lock, "the question comes after the wait");
            assert_eq!(dir.join(EVENTS_STREAM.active_name).exists(), is_allowed);
        }
        Ok(())
    }

    #[test]
    fn an_event_that_no_store_can_take_is_lost_at_once() {
        let (mut recorder, log) = recorder(|event, _| {
            if event.ws == "bad" {
                Outcome::Invalid
            } else {
                Outcome::Written
            }
        });
        recorder.record(call("bad", "s"));
        assert_eq!(recorder.retry_at(), None);
        recorder.record(call("next", "s"));
        assert_eq!(stored(&log), named(&[("next", 1)]));
    }

    #[test]
    fn a_panic_loses_only_its_own_event_and_no_count() {
        let (mut recorder, log) = recorder(|event, _| match event.ws.as_str() {
            "lost" => Outcome::Invalid,
            "panics" => std::panic::resume_unwind(Box::new("test")),
            _ => Outcome::Written,
        });
        recorder.record(call("lost", "s"));
        let result = catch_unwind(AssertUnwindSafe(|| recorder.record(call("panics", "s"))));
        assert!(result.is_err());
        recorder.recover_from_panic();
        recorder.record(call("next", "s"));
        assert_eq!(stored(&log), named(&[("next", 2)]));
    }

    #[test]
    fn closing_marks_what_never_landed() {
        let (mut recorder, log) = recorder(|event, _| {
            if event.is_gap_marker() {
                Outcome::Written
            } else {
                Outcome::Refused
            }
        });
        for name in ["a", "b"] {
            recorder.record(call(name, "s"));
        }
        recorder.close();
        assert_eq!(stored(&log), named(&[("b", 2)]));
        recorder.close();
        assert_eq!(stored(&log).len(), 1, "one marker for one loss");
    }
}

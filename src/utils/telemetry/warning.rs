//! A warning that a long-lived server gives once.
//!
//! The host can keep stderr open and full without reading it, and a write then never returns. So a
//! thread of its own prints, and neither the writer thread nor the end of the process depends on it.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Unused,
    /// The system refused the thread, so the text is still due.
    Refused,
    Printing,
    Printed,
}

pub(super) struct Warning {
    state: Mutex<State>,
    printed: Condvar,
    print: fn(),
}

impl Warning {
    pub(super) const fn new(print: fn()) -> Self {
        Self {
            state: Mutex::new(State::Unused),
            printed: Condvar::new(),
            print,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, state: State) {
        *self.state() = state;
        self.printed.notify_all();
    }

    fn spawn_printer(&'static self) -> bool {
        let printer = thread::Builder::new().name("agy-fast-warn".to_owned());
        let print = || {
            (self.print)();
            self.set(State::Printed);
        };
        printer.spawn(print).is_ok()
    }

    /// Prints once, without waiting for it. When the system refuses the thread, a later call tries
    /// again. A print in place could block for good, and a missing warning is better than that.
    pub(super) fn give(&'static self) {
        self.give_with(Self::spawn_printer);
    }

    fn give_with(&'static self, spawn_printer: impl FnOnce(&'static Self) -> bool) {
        {
            let mut state = self.state();
            if matches!(*state, State::Printing | State::Printed) {
                return;
            }
            *state = State::Printing;
        }
        if !spawn_printer(self) {
            self.set(State::Refused);
        }
    }

    /// Lets a print that has begun finish before the process ends, for at most `timeout`. The system
    /// can have refused the thread before, or refuse it during the wait, so this tries again after
    /// both.
    pub(super) fn finish(&'static self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        for _ in 0..2 {
            let is_due = *self.state() == State::Refused;
            if is_due {
                self.give();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let is_printing = |state: &mut State| *state == State::Printing;
            let _ = self
                .printed
                .wait_timeout_while(self.state(), left, is_printing);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    #[test]
    fn it_prints_once_and_the_end_waits_for_it() {
        static PRINTS: AtomicU32 = AtomicU32::new(0);
        static SLOW: Warning = Warning::new(|| {
            thread::sleep(Duration::from_millis(50));
            PRINTS.fetch_add(1, Ordering::Relaxed);
        });
        for _ in 0..3 {
            SLOW.give();
        }
        SLOW.finish(Duration::from_secs(20));
        assert_eq!(PRINTS.load(Ordering::Relaxed), 1);
        SLOW.give();
        SLOW.finish(Duration::from_secs(20));
        assert_eq!(PRINTS.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn after_a_refused_thread_a_later_call_or_the_end_prints() {
        static PRINTS: AtomicU32 = AtomicU32::new(0);
        const fn warning() -> Warning {
            Warning::new(|| {
                PRINTS.fetch_add(1, Ordering::Relaxed);
            })
        }
        static AT_THE_END: Warning = warning();
        static LATER: Warning = warning();
        let start = Instant::now();
        for warning in [&AT_THE_END, &LATER] {
            warning.give_with(|_| false);
            warning.give_with(|_| false);
        }
        assert_eq!(PRINTS.load(Ordering::Relaxed), 0, "never in place");
        AT_THE_END.finish(Duration::from_secs(20));
        assert_eq!(PRINTS.load(Ordering::Relaxed), 1);
        LATER.give();
        LATER.finish(Duration::from_secs(20));
        assert_eq!(PRINTS.load(Ordering::Relaxed), 2);
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_refusal_while_the_end_waits_is_tried_again() {
        static PRINTS: AtomicU32 = AtomicU32::new(0);
        static WARNING: Warning = Warning::new(|| {
            PRINTS.fetch_add(1, Ordering::Relaxed);
        });
        let (begun, has_begun) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                WARNING.give_with(|_| {
                    assert!(begun.send(()).is_ok());
                    thread::sleep(Duration::from_millis(100));
                    false
                });
            });
            assert!(has_begun.recv().is_ok());
            WARNING.finish(Duration::from_secs(20));
        });
        assert_eq!(PRINTS.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_print_that_never_returns_holds_up_nobody() {
        static STUCK: Warning = Warning::new(|| {
            loop {
                thread::park();
            }
        });
        let start = Instant::now();
        STUCK.finish(Duration::from_secs(20));
        STUCK.give();
        STUCK.finish(Duration::from_millis(20));
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}

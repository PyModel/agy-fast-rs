//! A warning that a long-lived server gives once.
//!
//! The host can keep stderr open and full without reading it, and a write then never returns. So a
//! thread of its own prints, and neither the writer thread nor the end of the process depends on it.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Unused,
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
            if *state != State::Unused {
                return;
            }
            *state = State::Printing;
        }
        if !spawn_printer(self) {
            self.set(State::Unused);
        }
    }

    /// Lets a print that has begun finish before the process ends, for at most `timeout`.
    pub(super) fn finish(&self, timeout: Duration) {
        let is_printing = |state: &mut State| *state == State::Printing;
        let _ = self
            .printed
            .wait_timeout_while(self.state(), timeout, is_printing);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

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
    fn a_refused_thread_prints_nothing_until_a_later_call() {
        static PRINTS: AtomicU32 = AtomicU32::new(0);
        static WARNING: Warning = Warning::new(|| {
            PRINTS.fetch_add(1, Ordering::Relaxed);
        });
        let start = Instant::now();
        WARNING.give_with(|_| false);
        WARNING.finish(Duration::from_secs(20));
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "nothing to wait for"
        );
        assert_eq!(PRINTS.load(Ordering::Relaxed), 0);
        WARNING.give();
        WARNING.finish(Duration::from_secs(20));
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

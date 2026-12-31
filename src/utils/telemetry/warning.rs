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

    fn print_now(&self) {
        (self.print)();
        *self.state() = State::Printed;
        self.printed.notify_all();
    }

    /// Only the first call prints. It does not wait for the print, unless the system refuses the
    /// thread.
    pub(super) fn give(&'static self) {
        {
            let mut state = self.state();
            if *state != State::Unused {
                return;
            }
            *state = State::Printing;
        }
        let printer = thread::Builder::new().name("agy-fast-warn".to_owned());
        if printer.spawn(|| self.print_now()).is_err() {
            self.print_now();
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

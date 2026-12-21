//! Bounded retry for a process start that fails with `ETXTBSY` ("Text file busy").
//!
//! On Linux, `execve` fails with `ETXTBSY` while any process holds the program
//! file open for writing. A process that writes an executable and then runs it
//! races every `fork` made at the same time by another of its threads: the
//! forked child inherits the write descriptor and keeps it until its own `exec`
//! closes it (`O_CLOEXEC`). That window is short, so the fix is to retry the
//! start for a bounded time (see rust-lang/rust#114554). No other error is
//! retried, and only the start is repeated: nothing has run when it fails.

use std::io;
use std::process::{Child, Command, ExitStatus, Output};
use std::time::Duration;

/// Waits before each retry. 8 retries, about 0.8 s in total, cover the
/// fork-to-exec gap of a sibling child even on a loaded CI runner.
const BUSY_RETRY_DELAYS_MS: [u64; 8] = [2, 5, 10, 20, 50, 100, 200, 400];

/// Whether `err` is the `ETXTBSY` failure that [`retry_busy`] retries.
#[must_use]
pub fn is_text_file_busy(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::ExecutableFileBusy
}

/// Runs `start` and retries it while it fails with `ETXTBSY`.
///
/// # Errors
///
/// Returns the first error that is not `ETXTBSY`, or the last `ETXTBSY`
/// error once the retries are spent.
pub fn retry_busy<T>(mut start: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut delays = BUSY_RETRY_DELAYS_MS.iter();
    loop {
        match start() {
            Err(err) if is_text_file_busy(&err) => match delays.next() {
                Some(&ms) => std::thread::sleep(Duration::from_millis(ms)),
                None => return Err(err),
            },
            done => return done,
        }
    }
}

/// Async form of [`retry_busy`]: waits with `tokio::time::sleep`, so it does
/// not block a runtime worker.
///
/// # Errors
///
/// Same as [`retry_busy`].
pub async fn retry_busy_async<T>(mut start: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut delays = BUSY_RETRY_DELAYS_MS.iter();
    loop {
        match start() {
            Err(err) if is_text_file_busy(&err) => match delays.next() {
                Some(&ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                None => return Err(err),
            },
            done => return done,
        }
    }
}

/// [`std::process::Command`] starters that retry `ETXTBSY` with [`retry_busy`].
/// Each one keeps the semantics of the method it wraps.
pub trait CommandBusyRetry {
    /// [`Command::spawn`], retried while the program file is busy.
    ///
    /// # Errors
    ///
    /// Same as [`retry_busy`].
    fn spawn_busy_retry(&mut self) -> io::Result<Child>;
    /// [`Command::output`], retried while the program file is busy.
    ///
    /// # Errors
    ///
    /// Same as [`retry_busy`].
    fn output_busy_retry(&mut self) -> io::Result<Output>;
    /// [`Command::status`], retried while the program file is busy.
    ///
    /// # Errors
    ///
    /// Same as [`retry_busy`].
    fn status_busy_retry(&mut self) -> io::Result<ExitStatus>;
}

impl CommandBusyRetry for Command {
    fn spawn_busy_retry(&mut self) -> io::Result<Child> {
        retry_busy(|| self.spawn())
    }

    fn output_busy_retry(&mut self) -> io::Result<Output> {
        retry_busy(|| self.output())
    }

    fn status_busy_retry(&mut self) -> io::Result<ExitStatus> {
        retry_busy(|| self.status())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn busy() -> io::Error {
        io::Error::from(io::ErrorKind::ExecutableFileBusy)
    }

    #[test]
    fn retries_busy_until_the_start_succeeds() {
        let calls = Cell::new(0u32);
        let got = retry_busy(|| {
            calls.set(calls.get() + 1);
            if calls.get() < 3 { Err(busy()) } else { Ok(7) }
        });
        assert_eq!(got.ok(), Some(7));
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn gives_up_after_the_bounded_retries() {
        let calls = Cell::new(0u32);
        let got: io::Result<()> = retry_busy(|| {
            calls.set(calls.get() + 1);
            Err(busy())
        });
        assert!(got.is_err_and(|e| is_text_file_busy(&e)));
        assert_eq!(
            calls.get(),
            1 + u32::try_from(BUSY_RETRY_DELAYS_MS.len()).unwrap_or(0)
        );
    }

    #[test]
    fn other_errors_are_not_retried() {
        let calls = Cell::new(0u32);
        let got: io::Result<()> = retry_busy(|| {
            calls.set(calls.get() + 1);
            Err(io::Error::from(io::ErrorKind::NotFound))
        });
        assert!(got.is_err_and(|e| e.kind() == io::ErrorKind::NotFound));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn async_form_retries_busy() -> io::Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let calls = Cell::new(0u32);
        rt.block_on(retry_busy_async(|| {
            calls.set(calls.get() + 1);
            if calls.get() < 2 { Err(busy()) } else { Ok(()) }
        }))?;
        assert_eq!(calls.get(), 2);
        Ok(())
    }

    /// Real `ETXTBSY`: this process holds the script open for writing, so
    /// `exec` fails until another thread closes it.
    #[cfg(all(unix, target_os = "linux"))]
    #[test]
    fn real_text_file_busy_clears_when_the_writer_closes() -> io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let script = dir.path().join("busy.sh");
        let mut writer = std::fs::File::create(&script)?;
        writer.write_all(b"#!/bin/sh\nexit 0\n")?;
        writer.flush()?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;

        let first = Command::new(&script).status();
        assert!(
            first.as_ref().is_err_and(is_text_file_busy),
            "expected ETXTBSY while the writer is open, got {first:?}"
        );

        let closer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            drop(writer);
        });
        let status = Command::new(&script).status_busy_retry()?;
        assert!(status.success());
        closer
            .join()
            .map_err(|_| io::Error::other("closer thread panicked"))?;
        Ok(())
    }
}

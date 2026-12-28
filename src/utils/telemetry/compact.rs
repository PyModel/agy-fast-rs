//! Explicit compaction of legacy-schema telemetry segments (`prune --legacy`).

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use crate::utils::fs_utils::{
    is_owned_by_current_user, open_regular_file_sync, random_hex_bytes, verify_real_dir_owned,
};

use super::MAX_EVENT_LINE_BYTES;
use super::storage::{
    EVENTS_STREAM, HOOK_ATTR_STREAM, PruneReport, RotateLockGuard, SegmentMeta, SegmentStream,
    TelemetryPaths, is_legacy_schema_line, list_verified_segments_checked, now_epoch_ms,
    try_acquire_rotate_lock,
};

const COMPACT_LOCK_ATTEMPTS: usize = 20;
const COMPACT_LOCK_RETRY_MS: u64 = 25;
const CATCH_UP_ITERATIONS: usize = 2;
const LINE_LIMIT: usize = MAX_EVENT_LINE_BYTES + 2;

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn disarm(&mut self) {
        self.path = None;
    }

    fn cleanup(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn acquire_lock_with_retry(real_dir: &Path, lock_name: &str) -> Option<RotateLockGuard> {
    for attempt in 0..COMPACT_LOCK_ATTEMPTS {
        if let Some(guard) = try_acquire_rotate_lock(real_dir, lock_name) {
            return Some(guard);
        }
        if attempt + 1 < COMPACT_LOCK_ATTEMPTS {
            thread::sleep(Duration::from_millis(COMPACT_LOCK_RETRY_MS));
        }
    }
    None
}

fn create_private_temp_file(real_dir: &Path) -> io::Result<(fs::File, PathBuf)> {
    for _ in 0..4 {
        let tmp_path = real_dir.join(format!(".compact.{}.tmp", random_hex_bytes(8)));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
        }
        match opts.open(&tmp_path) {
            Ok(file) => return Ok((file, tmp_path)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "unable to allocate unique compaction temp file",
    ))
}

fn fresh_rotated_path(real_dir: &Path, stream: SegmentStream) -> io::Result<PathBuf> {
    for _ in 0..4 {
        let candidate = real_dir.join(format!(
            "{}{}.{}.jsonl",
            stream.rotated_prefix,
            now_epoch_ms(),
            random_hex_bytes(6)
        ));
        if fs::symlink_metadata(&candidate).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            return Ok(candidate);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "unable to allocate unique rotated segment name",
    ))
}

fn is_droppable_legacy_line(line: &[u8]) -> bool {
    let record = line
        .strip_suffix(b"\r\n")
        .or_else(|| line.strip_suffix(b"\n"))
        .unwrap_or(line);
    record.len() <= MAX_EVENT_LINE_BYTES
        && !record.trim_ascii().is_empty()
        && is_legacy_schema_line(record)
}

fn count_legacy_lines(path: &Path) -> io::Result<(usize, u64)> {
    let (file, meta) = open_regular_file_sync(path, true)?;
    if !is_owned_by_current_user(&meta) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut legacy_count = 0usize;
    loop {
        line.clear();
        if reader
            .by_ref()
            .take(LINE_LIMIT as u64)
            .read_until(b'\n', &mut line)?
            == 0
        {
            break;
        }
        if line.len() == LINE_LIMIT && !line.ends_with(b"\n") {
            reader.skip_until(b'\n')?;
            continue;
        }
        if is_droppable_legacy_line(&line) {
            legacy_count += 1;
        }
    }
    Ok((legacy_count, meta.len()))
}

struct FilterState {
    read_offset: u64,
    kept_bytes: u64,
    removed_legacy: usize,
    in_oversized_line: bool,
}

fn copy_until_newline(
    reader: &mut BufReader<fs::File>,
    writer: &mut BufWriter<fs::File>,
    state: &mut FilterState,
) -> io::Result<()> {
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            state.in_oversized_line = true;
            return Ok(());
        }
        let consume = memchr::memchr(b'\n', chunk).map_or(chunk.len(), |pos| pos + 1);
        let slice = chunk.get(..consume).unwrap_or(chunk);
        let finished = slice.ends_with(b"\n");
        writer.write_all(slice)?;
        let n = u64::try_from(consume).unwrap_or(0);
        state.read_offset = state.read_offset.saturating_add(n);
        state.kept_bytes = state.kept_bytes.saturating_add(n);
        reader.consume(consume);
        if finished {
            state.in_oversized_line = false;
            return Ok(());
        }
    }
}

fn filter_stream(
    reader: &mut BufReader<fs::File>,
    writer: &mut BufWriter<fs::File>,
    line: &mut Vec<u8>,
    state: &mut FilterState,
) -> io::Result<()> {
    if state.in_oversized_line {
        copy_until_newline(reader, writer, state)?;
        if state.in_oversized_line {
            return Ok(());
        }
    }
    loop {
        line.clear();
        let read_n = reader
            .by_ref()
            .take(LINE_LIMIT as u64)
            .read_until(b'\n', line)?;
        if read_n == 0 {
            return Ok(());
        }
        state.read_offset = state
            .read_offset
            .saturating_add(u64::try_from(read_n).unwrap_or(0));
        if line.len() == LINE_LIMIT && !line.ends_with(b"\n") {
            // Preserve oversized corrupt lines verbatim so corruption is never hidden.
            writer.write_all(line)?;
            state.kept_bytes = state
                .kept_bytes
                .saturating_add(u64::try_from(line.len()).unwrap_or(0));
            copy_until_newline(reader, writer, state)?;
            continue;
        }
        if is_droppable_legacy_line(line) {
            state.removed_legacy += 1;
            continue;
        }
        writer.write_all(line)?;
        state.kept_bytes = state
            .kept_bytes
            .saturating_add(u64::try_from(line.len()).unwrap_or(0));
    }
}

fn record_remaining(report: &mut PruneReport, bytes: u64) {
    report.remaining_files += 1;
    report.remaining_bytes = report.remaining_bytes.saturating_add(bytes);
}

fn compact_segment(
    real_dir: &Path,
    stream: SegmentStream,
    seg: &SegmentMeta,
    lock_guard: &RotateLockGuard,
    report: &mut PruneReport,
) {
    let Ok((legacy_count, scan_len)) = count_legacy_lines(&seg.path) else {
        report.read_errors += 1;
        record_remaining(report, seg.fingerprint.size);
        return;
    };
    if legacy_count == 0 {
        record_remaining(report, scan_len);
        return;
    }

    let src_path = if seg.is_active {
        if !lock_guard.still_owned() {
            report.read_errors += 1;
            record_remaining(report, scan_len);
            return;
        }
        let Ok(rotated) = fresh_rotated_path(real_dir, stream) else {
            report.read_errors += 1;
            record_remaining(report, scan_len);
            return;
        };
        if fs::rename(&seg.path, &rotated).is_err() {
            report.read_errors += 1;
            record_remaining(report, scan_len);
            return;
        }
        rotated
    } else {
        seg.path.clone()
    };

    let Ok((src_file, src_meta)) = open_regular_file_sync(&src_path, true) else {
        report.read_errors += 1;
        record_remaining(report, scan_len);
        return;
    };
    if !is_owned_by_current_user(&src_meta) {
        report.read_errors += 1;
        record_remaining(report, src_meta.len());
        return;
    }
    let mut orig_size = src_meta.len();

    let Ok((tmp_file, tmp_path)) = create_private_temp_file(real_dir) else {
        report.read_errors += 1;
        record_remaining(report, orig_size);
        return;
    };
    let mut tmp_guard = TempFileGuard::new(tmp_path);
    let mut reader = BufReader::new(src_file);
    let mut writer = BufWriter::new(tmp_file);
    let mut line = Vec::new();
    let mut state = FilterState {
        read_offset: 0,
        kept_bytes: 0,
        removed_legacy: 0,
        in_oversized_line: false,
    };

    if filter_stream(&mut reader, &mut writer, &mut line, &mut state).is_err() {
        report.read_errors += 1;
        record_remaining(report, orig_size);
        return;
    }
    for _ in 0..CATCH_UP_ITERATIONS {
        let Ok(latest_meta) = reader.get_ref().metadata() else {
            report.read_errors += 1;
            record_remaining(report, orig_size);
            return;
        };
        let latest_len = latest_meta.len();
        if latest_len <= state.read_offset {
            break;
        }
        orig_size = latest_len;
        if reader.seek(SeekFrom::Start(state.read_offset)).is_err()
            || filter_stream(&mut reader, &mut writer, &mut line, &mut state).is_err()
        {
            report.read_errors += 1;
            record_remaining(report, orig_size);
            return;
        }
    }
    let Ok(latest_meta) = reader.get_ref().metadata() else {
        drop(reader);
        drop(writer);
        tmp_guard.cleanup();
        report.read_errors += 1;
        record_remaining(report, orig_size);
        return;
    };
    let latest_len = latest_meta.len();
    orig_size = orig_size.max(latest_len);
    if latest_len > state.read_offset {
        // Never unlink while un-read bytes remain on the renamed inode.
        drop(reader);
        drop(writer);
        tmp_guard.cleanup();
        report.read_errors += 1;
        record_remaining(report, orig_size);
        return;
    }
    drop(reader);

    if state.removed_legacy == 0 {
        tmp_guard.cleanup();
        record_remaining(report, orig_size);
        return;
    }

    let Ok(tmp_file) = writer.into_inner() else {
        report.read_errors += 1;
        record_remaining(report, orig_size);
        return;
    };
    if tmp_file.sync_data().is_err() {
        drop(tmp_file);
        report.read_errors += 1;
        record_remaining(report, orig_size);
        return;
    }
    drop(tmp_file);

    if state.kept_bytes == 0 {
        tmp_guard.cleanup();
        match fs::remove_file(&src_path) {
            Ok(()) => {
                report.removed_files += 1;
                report.removed_legacy_lines += state.removed_legacy;
                report.freed_bytes = report.freed_bytes.saturating_add(orig_size);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                report.removed_files += 1;
                report.removed_legacy_lines += state.removed_legacy;
                report.freed_bytes = report.freed_bytes.saturating_add(orig_size);
            }
            Err(_) => {
                report.failed_removals += 1;
                record_remaining(report, orig_size);
            }
        }
        return;
    }

    let Ok(new_path) = fresh_rotated_path(real_dir, stream) else {
        report.read_errors += 1;
        record_remaining(report, orig_size);
        return;
    };
    let Some(tmp_path) = tmp_guard.path() else {
        report.read_errors += 1;
        record_remaining(report, orig_size);
        return;
    };
    if fs::rename(tmp_path, &new_path).is_err() {
        report.read_errors += 1;
        record_remaining(report, orig_size);
        return;
    }
    tmp_guard.disarm();

    match fs::remove_file(&src_path) {
        Ok(()) => {
            report.compacted_files += 1;
            report.removed_legacy_lines += state.removed_legacy;
            report.freed_bytes = report
                .freed_bytes
                .saturating_add(orig_size.saturating_sub(state.kept_bytes));
            record_remaining(report, state.kept_bytes);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // Concurrent prune deleted the source; remove the compacted copy so it is not resurrected.
            let _ = fs::remove_file(&new_path);
            report.removed_files += 1;
            report.removed_legacy_lines += state.removed_legacy;
            report.freed_bytes = report.freed_bytes.saturating_add(orig_size);
        }
        Err(_) => {
            // Avoid duplicating kept events when the original segment cannot be unlinked.
            let _ = fs::remove_file(&new_path);
            report.failed_removals += 1;
            record_remaining(report, orig_size);
        }
    }
}

/// Remove only legacy-schema records (`v < TELEMETRY_SCHEMA_VERSION`) from verified segments,
/// preserving current-schema, future-schema, and corrupt lines.
#[must_use]
pub fn prune_legacy_telemetry(paths: &TelemetryPaths) -> PruneReport {
    let dir = &paths.telemetry_dir;
    if fs::symlink_metadata(dir).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return PruneReport::default();
    }
    if !verify_real_dir_owned(dir) {
        return PruneReport {
            read_errors: 1,
            ..PruneReport::default()
        };
    }
    let Ok(real_dir) = fs::canonicalize(dir) else {
        return PruneReport {
            read_errors: 1,
            ..PruneReport::default()
        };
    };
    if !verify_real_dir_owned(&real_dir) {
        return PruneReport {
            read_errors: 1,
            ..PruneReport::default()
        };
    }

    let mut report = PruneReport::default();
    for stream in [EVENTS_STREAM, HOOK_ATTR_STREAM] {
        let Some(lock_guard) = acquire_lock_with_retry(&real_dir, stream.lock_name) else {
            report.read_errors += 1;
            continue;
        };
        let (segments, list_errors) = list_verified_segments_checked(&real_dir, Some(stream));
        report.read_errors += list_errors;
        for (seg, _) in segments {
            compact_segment(&real_dir, stream, &seg, &lock_guard, &mut report);
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, SystemTime};

    use super::*;

    #[test]
    fn rotate_lock_guard_does_not_unlink_replaced_lock() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let guard = try_acquire_rotate_lock(dir.path(), ".rotate.lock")
            .ok_or_else(|| io::Error::other("failed to acquire initial lock"))?;
        assert!(guard.still_owned());
        let lock_path = dir.path().join(".rotate.lock");
        let replacement = dir.path().join(".rotate.lock.new");
        fs::write(&replacement, b"other-owner")?;
        fs::rename(&replacement, &lock_path)?;
        assert!(!guard.still_owned());
        drop(guard);
        assert!(lock_path.exists());
        assert_eq!(fs::read(&lock_path)?, b"other-owner");
        Ok(())
    }

    #[test]
    fn stale_rotate_lock_is_reaped_and_reap_lock_is_removed() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let lock_path = dir.path().join(".rotate.lock");
        let stale_time = SystemTime::now() - Duration::from_secs(60);
        fs::File::create(&lock_path)?.set_modified(stale_time)?;
        let guard = try_acquire_rotate_lock(dir.path(), ".rotate.lock")
            .ok_or_else(|| io::Error::other("expected stale lock to be reaped"))?;
        assert!(guard.still_owned());
        assert!(!dir.path().join(".rotate.lock.reap").exists());
        drop(guard);
        assert!(!lock_path.exists());
        Ok(())
    }

    #[test]
    fn fresh_reap_lock_blocks_stale_rotate_lock_reaping() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let lock_path = dir.path().join(".rotate.lock");
        let reap_path = dir.path().join(".rotate.lock.reap");
        let stale_time = SystemTime::now() - Duration::from_secs(60);
        fs::File::create(&lock_path)?.set_modified(stale_time)?;
        fs::File::create(&reap_path)?;
        assert!(try_acquire_rotate_lock(dir.path(), ".rotate.lock").is_none());
        assert!(lock_path.exists());
        assert!(reap_path.exists());
        Ok(())
    }
}

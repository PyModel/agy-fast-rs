//! Pruning and explicit compaction of legacy-schema telemetry segments.

use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::time::Duration;

mod directory;
use directory::PruneDir;

use super::MAX_EVENT_LINE_BYTES;
use super::storage::{
    DEFAULT_MAX_AGE_MS, EVENTS_STREAM, ForeignSchema, HOOK_ATTR_STREAM, SegmentMeta,
    StreamLockAcquireError, TelemetryPaths, foreign_schema, now_epoch_ms,
};
use crate::utils::fs_utils::is_owned_by_current_user;

const COMPACT_LOCK_WAIT: Duration = Duration::from_millis(1_000);
const LINE_LIMIT: usize = MAX_EVENT_LINE_BYTES + 2;

/// Result of pruning local telemetry segments.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneReport {
    pub removed_files: usize,
    pub freed_bytes: u64,
    pub remaining_files: usize,
    pub remaining_bytes: u64,
    pub read_errors: usize,
    pub failed_removals: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub compacted_files: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub removed_legacy_lines: usize,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires fn(&T) -> bool"
)]
fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

fn is_droppable_legacy_line(line: &[u8]) -> bool {
    let record = line
        .strip_suffix(b"\r\n")
        .or_else(|| line.strip_suffix(b"\n"))
        .unwrap_or(line);
    record.len() <= MAX_EVENT_LINE_BYTES
        && matches!(foreign_schema(record), Some(ForeignSchema::Legacy))
}

fn count_legacy_lines(dir: &PruneDir, path: &Path) -> io::Result<(usize, u64)> {
    let (file, meta) = dir.read(path)?;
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

struct FilterStats {
    kept_bytes: u64,
    removed_legacy: usize,
}

fn copy_until_newline(
    reader: &mut BufReader<fs::File>,
    writer: &mut BufWriter<&mut fs::File>,
    stats: &mut FilterStats,
) -> io::Result<()> {
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok(());
        }
        let consume = memchr::memchr(b'\n', chunk).map_or(chunk.len(), |pos| pos + 1);
        let slice = chunk.get(..consume).unwrap_or(chunk);
        let finished = slice.ends_with(b"\n");
        writer.write_all(slice)?;
        stats.kept_bytes = stats
            .kept_bytes
            .saturating_add(u64::try_from(consume).unwrap_or(0));
        reader.consume(consume);
        if finished {
            return Ok(());
        }
    }
}

fn filter_stream(
    reader: &mut BufReader<fs::File>,
    writer: &mut BufWriter<&mut fs::File>,
) -> io::Result<FilterStats> {
    let mut line = Vec::new();
    let mut stats = FilterStats {
        kept_bytes: 0,
        removed_legacy: 0,
    };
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
            // Preserve oversized corrupt lines verbatim so corruption is never hidden.
            writer.write_all(&line)?;
            stats.kept_bytes = stats
                .kept_bytes
                .saturating_add(u64::try_from(line.len()).unwrap_or(0));
            copy_until_newline(reader, writer, &mut stats)?;
            continue;
        }
        if is_droppable_legacy_line(&line) {
            stats.removed_legacy += 1;
            continue;
        }
        writer.write_all(&line)?;
        stats.kept_bytes = stats
            .kept_bytes
            .saturating_add(u64::try_from(line.len()).unwrap_or(0));
    }
    Ok(stats)
}

fn record_remaining(report: &mut PruneReport, bytes: u64) {
    report.remaining_files += 1;
    report.remaining_bytes = report.remaining_bytes.saturating_add(bytes);
}

/// Caller must hold the exclusive stream lock for the segment's stream so appends and
/// rotations cannot interleave with filtering or in-place replacement.
fn compact_segment(
    real_dir: &PruneDir,
    seg: &SegmentMeta,
    report: &mut PruneReport,
    set_modified: impl FnOnce(&fs::File, std::time::SystemTime) -> io::Result<()>,
) {
    let Ok((legacy_count, scan_len)) = count_legacy_lines(real_dir, &seg.path) else {
        report.read_errors += 1;
        record_remaining(report, seg.fingerprint.size);
        return;
    };
    if legacy_count == 0 {
        record_remaining(report, scan_len);
        return;
    }

    let Ok((src_file, src_meta)) = real_dir.read(&seg.path) else {
        report.read_errors += 1;
        record_remaining(report, scan_len);
        return;
    };
    if !is_owned_by_current_user(&src_meta) {
        report.read_errors += 1;
        record_remaining(report, src_meta.len());
        return;
    }
    let orig_size = src_meta.len();
    let Ok(orig_mtime) = src_meta.modified() else {
        report.read_errors += 1;
        record_remaining(report, orig_size);
        return;
    };

    let Ok(mut tmp) = real_dir.temporary() else {
        report.read_errors += 1;
        record_remaining(report, orig_size);
        return;
    };

    let mut reader = BufReader::new(src_file);
    let stats = {
        let mut writer = BufWriter::new(tmp.as_file_mut());
        if let Ok(stats) = filter_stream(&mut reader, &mut writer) {
            if writer.flush().is_err() {
                drop(writer);
                drop(reader);
                report.read_errors += 1;
                record_remaining(report, orig_size);
                return;
            }
            stats
        } else {
            drop(writer);
            drop(reader);
            report.read_errors += 1;
            record_remaining(report, orig_size);
            return;
        }
    };
    // Close the source handle before replacing or unlinking it (required on Windows).
    drop(reader);

    if stats.removed_legacy == 0 {
        record_remaining(report, orig_size);
        return;
    }

    if stats.kept_bytes == 0 {
        drop(tmp);
        match real_dir.remove(&seg.path) {
            Ok(()) => {
                report.removed_files += 1;
                report.removed_legacy_lines += stats.removed_legacy;
                report.freed_bytes = report.freed_bytes.saturating_add(orig_size);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                report.removed_files += 1;
                report.removed_legacy_lines += stats.removed_legacy;
                report.freed_bytes = report.freed_bytes.saturating_add(orig_size);
            }
            Err(_) => {
                report.failed_removals += 1;
                record_remaining(report, orig_size);
            }
        }
        return;
    }

    // Retention uses the segment's original modification time.
    if set_modified(tmp.as_file(), orig_mtime).is_err() || tmp.as_file().sync_all().is_err() {
        report.read_errors += 1;
        record_remaining(report, orig_size);
        return;
    }

    // Replace the verified segment in place so readers never observe two copies of retained rows.
    if tmp.persist(&seg.path).is_err() {
        report.read_errors += 1;
        record_remaining(report, orig_size);
        return;
    }
    report.compacted_files += 1;
    report.removed_legacy_lines += stats.removed_legacy;
    report.freed_bytes = report
        .freed_bytes
        .saturating_add(orig_size.saturating_sub(stats.kept_bytes));
    record_remaining(report, stats.kept_bytes);
}

/// Remove rotated or all telemetry segments while holding each stream's exclusive lock so
/// concurrent `prune --legacy` compaction cannot recreate deleted files.
pub(super) fn prune_telemetry_locked(
    paths: &TelemetryPaths,
    max_age_ms: Option<u64>,
    clear_all: bool,
) -> PruneReport {
    let real_dir = match PruneDir::open(paths) {
        Ok(Some(dir)) => dir,
        Ok(None) => return PruneReport::default(),
        Err(_) => {
            return PruneReport {
                read_errors: 1,
                ..PruneReport::default()
            };
        }
    };
    let mut report = PruneReport::default();
    let now = now_epoch_ms();
    let cutoff = max_age_ms.unwrap_or(DEFAULT_MAX_AGE_MS);
    for stream in [EVENTS_STREAM, HOOK_ATTR_STREAM] {
        let _lock_guard = match real_dir.lock(stream.lock_name, COMPACT_LOCK_WAIT) {
            Ok(guard) => Some(guard),
            // A non-writable directory cannot be compacted either; fall through so removal
            // attempts still report accurate `failed_removals` and remaining counts.
            Err(StreamLockAcquireError::ReadOnlyDir) => None,
            Err(StreamLockAcquireError::Contended | StreamLockAcquireError::UnsafeOrIo) => {
                report.read_errors += 1;
                continue;
            }
        };
        let (segments, list_errors) = real_dir.list(stream);
        report.read_errors += list_errors;
        for (seg, _) in segments {
            let should_remove = clear_all
                || (!seg.is_active && cutoff > 0 && now.saturating_sub(seg.mtime_ms) > cutoff);
            if should_remove {
                match real_dir.remove(&seg.path) {
                    Ok(()) => {
                        report.removed_files += 1;
                        report.freed_bytes =
                            report.freed_bytes.saturating_add(seg.fingerprint.size);
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(_) => report.failed_removals += 1,
                }
            }
            report.remaining_files += 1;
            report.remaining_bytes = report.remaining_bytes.saturating_add(seg.fingerprint.size);
        }
    }
    report
}

/// Remove only legacy-schema records (`v < TELEMETRY_SCHEMA_VERSION`) from verified segments,
/// preserving current-schema, future-schema, and corrupt lines.
#[must_use]
pub fn prune_legacy_telemetry(paths: &TelemetryPaths) -> PruneReport {
    let real_dir = match PruneDir::open(paths) {
        Ok(Some(dir)) => dir,
        Ok(None) => return PruneReport::default(),
        Err(_) => {
            return PruneReport {
                read_errors: 1,
                ..PruneReport::default()
            };
        }
    };

    let mut report = PruneReport::default();
    for stream in [EVENTS_STREAM, HOOK_ATTR_STREAM] {
        let Ok(_lock_guard) = real_dir.lock(stream.lock_name, COMPACT_LOCK_WAIT) else {
            report.read_errors += 1;
            continue;
        };
        let (segments, list_errors) = real_dir.list(stream);
        report.read_errors += list_errors;
        for (seg, _) in segments {
            compact_segment(&real_dir, &seg, &mut report, fs::File::set_modified);
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fmt::Write as _;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::utils::telemetry::storage::{StreamLock, append_line_to_verified_dir};
    use crate::utils::telemetry::{
        ACTIVE_SEGMENT_NAME, RotationPolicy, TELEMETRY_SCHEMA_VERSION, read_events,
    };

    #[cfg(windows)]
    #[test]
    fn pruning_holds_cache_and_leaf_until_completion() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let cache = root.path().join("cache");
        let leaf = cache.join("telemetry");
        fs::create_dir_all(&leaf)?;
        let paths = TelemetryPaths {
            cache_dir: cache.clone(),
            strict_dirs: vec![cache.clone(), leaf.clone()],
            telemetry_dir: leaf.clone(),
        };
        let open = PruneDir::open(&paths)?.ok_or_else(|| io::Error::other("missing directory"))?;
        let moved = root.path().join("moved");
        assert!(fs::rename(&leaf, &moved).is_err());
        assert!(fs::rename(&cache, &moved).is_err());
        drop(open);
        fs::rename(&cache, &moved)?;
        assert!(moved.join("telemetry").is_dir());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn prune_keeps_the_directory_open_across_a_cache_move() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let cache = root.path().join("cache");
        let leaf = cache.join("telemetry");
        fs::create_dir_all(&leaf)?;
        let paths = TelemetryPaths {
            cache_dir: cache.clone(),
            strict_dirs: vec![cache.clone(), leaf.clone()],
            telemetry_dir: leaf.clone(),
        };
        let live = format!("{{\"v\":{TELEMETRY_SCHEMA_VERSION}}}\n");
        let legacy = "{\"v\":1}\n";
        let rotated = "events.123.abcdef.jsonl";
        fs::write(leaf.join(ACTIVE_SEGMENT_NAME), format!("{legacy}{live}"))?;
        fs::write(leaf.join(rotated), legacy)?;
        let open = PruneDir::open(&paths)?.ok_or_else(|| io::Error::other("missing directory"))?;
        let moved = root.path().join("moved");
        fs::rename(&cache, &moved)?;
        fs::create_dir_all(&leaf)?;
        let _lock = open
            .lock(EVENTS_STREAM.lock_name, Duration::ZERO)
            .map_err(|_| io::Error::other("lock failed"))?;
        let (entries, errors) = open.list(EVENTS_STREAM);
        assert_eq!(errors, 0);
        assert_eq!(entries.len(), 2);
        let mut report = PruneReport::default();
        for (seg, _) in entries {
            compact_segment(&open, &seg, &mut report, fs::File::set_modified);
        }
        let original = moved.join("telemetry");
        assert_eq!(report.compacted_files, 1);
        assert_eq!(report.removed_files, 1);
        assert_eq!(
            fs::read_to_string(original.join(ACTIVE_SEGMENT_NAME))?,
            live
        );
        assert!(!original.join(rotated).exists());
        assert!(original.join(EVENTS_STREAM.lock_name).is_file());
        assert_eq!(fs::read_dir(&leaf)?.count(), 0);
        Ok(())
    }

    #[test]
    fn failed_mtime_restore_keeps_the_original_segment() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let rotated = dir.path().join("events.1000.abcdef.jsonl");
        let original = format!("{{\"v\":1}}\n{{\"v\":{TELEMETRY_SCHEMA_VERSION}}}\n");
        fs::write(&rotated, &original)?;
        let _guard =
            StreamLock::acquire_exclusive(dir.path(), EVENTS_STREAM.lock_name, Duration::ZERO)
                .ok_or_else(|| io::Error::other("exclusive lock failed"))?;
        let open = PruneDir::open(&TelemetryPaths {
            cache_dir: dir.path().to_path_buf(),
            telemetry_dir: dir.path().to_path_buf(),
            strict_dirs: Vec::new(),
        })?
        .ok_or_else(|| io::Error::other("missing directory"))?;
        let (entries, errors) = open.list(EVENTS_STREAM);
        assert_eq!(errors, 0);
        let (seg, _) = entries
            .first()
            .ok_or_else(|| io::Error::other("missing segment"))?;
        let mut report = PruneReport::default();
        compact_segment(&open, seg, &mut report, |_, _| {
            Err(io::ErrorKind::PermissionDenied.into())
        });

        assert_eq!(report.read_errors, 1);
        assert_eq!(report.compacted_files, 0);
        assert_eq!(report.removed_legacy_lines, 0);
        assert_eq!(report.freed_bytes, 0);
        assert_eq!(report.remaining_files, 1);
        assert_eq!(report.remaining_bytes, seg.fingerprint.size);
        assert_eq!(fs::read_to_string(&rotated)?, original);
        Ok(())
    }

    #[test]
    fn stream_lock_shared_allows_readers_and_blocks_exclusive() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let s1 = StreamLock::acquire_shared(dir.path(), ".rotate.lock", Duration::ZERO)
            .ok_or_else(|| io::Error::other("first shared lock failed"))?;
        let s2 = StreamLock::acquire_shared(dir.path(), ".rotate.lock", Duration::ZERO)
            .ok_or_else(|| io::Error::other("second shared lock failed"))?;
        assert!(
            StreamLock::acquire_exclusive(dir.path(), ".rotate.lock", Duration::ZERO).is_none()
        );
        drop(s1);
        assert!(
            StreamLock::acquire_exclusive(dir.path(), ".rotate.lock", Duration::ZERO).is_none()
        );
        drop(s2);
        assert!(
            StreamLock::acquire_exclusive(dir.path(), ".rotate.lock", Duration::ZERO).is_some()
        );
        Ok(())
    }

    #[test]
    fn stream_lock_exclusive_blocks_shared_and_appends() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let real = fs::canonicalize(dir.path())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&real, fs::Permissions::from_mode(0o700))?;
        }
        let ex = StreamLock::acquire_exclusive(&real, ".rotate.lock", Duration::ZERO)
            .ok_or_else(|| io::Error::other("exclusive lock failed"))?;
        assert!(StreamLock::acquire_shared(&real, ".rotate.lock", Duration::ZERO).is_none());
        let line = json!({
            "v": TELEMETRY_SCHEMA_VERSION,
            "ts_ms": 1,
            "surface": "mcp",
            "tool": "batch_search",
            "ws": "ws:0123456789ab",
            "total_us": 5,
            "ok": true
        })
        .to_string();
        assert!(!append_line_to_verified_dir(
            &real,
            &line,
            RotationPolicy::default()
        ));
        drop(ex);
        assert!(append_line_to_verified_dir(
            &real,
            &line,
            RotationPolicy::default()
        ));
        Ok(())
    }

    #[test]
    fn concurrent_appends_during_compaction_lose_and_duplicate_no_records() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let real = fs::canonicalize(dir.path())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&real, fs::Permissions::from_mode(0o700))?;
        }
        let mut initial = String::new();
        for i in 0..50u64 {
            let _ = writeln!(initial, "{{\"v\":1,\"ts_ms\":{i}}}");
        }
        for i in 100..120u64 {
            let line = json!({
                "v": TELEMETRY_SCHEMA_VERSION,
                "ts_ms": i,
                "surface": "mcp",
                "tool": "batch_search",
                "ws": "ws:0123456789ab",
                "total_us": 5,
                "ok": true
            });
            initial.push_str(&line.to_string());
            initial.push('\n');
        }
        fs::write(real.join(ACTIVE_SEGMENT_NAME), initial)?;

        let paths = TelemetryPaths {
            cache_dir: real.clone(),
            telemetry_dir: real.clone(),
            strict_dirs: vec![real.clone()],
        };
        let barrier = Arc::new(Barrier::new(2));
        let writer_dir = real.clone();
        let writer_barrier = Arc::clone(&barrier);
        let handle = thread::spawn(move || {
            writer_barrier.wait();
            let mut appended = Vec::new();
            for i in 200..280u64 {
                let line = json!({
                    "v": TELEMETRY_SCHEMA_VERSION,
                    "ts_ms": i,
                    "surface": "mcp",
                    "tool": "batch_search",
                    "ws": "ws:0123456789ab",
                    "total_us": 5,
                    "ok": true
                })
                .to_string();
                if append_line_to_verified_dir(&writer_dir, &line, RotationPolicy::default()) {
                    appended.push(i);
                }
            }
            appended
        });

        barrier.wait();
        let report = prune_legacy_telemetry(&paths);
        let appended = handle
            .join()
            .map_err(|_| io::Error::other("writer thread panicked"))?;
        assert_eq!(report.read_errors, 0);
        assert_eq!(report.failed_removals, 0);
        assert_eq!(report.compacted_files, 1);
        assert_eq!(report.removed_legacy_lines, 50);

        let segments: Vec<PathBuf> = fs::read_dir(&real)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
            })
            .collect();
        assert_eq!(segments, vec![real.join(ACTIVE_SEGMENT_NAME)]);

        let loaded = read_events(&paths);
        assert_eq!(loaded.unsupported_lines, 0);
        assert_eq!(loaded.corrupt_lines, 0);
        let seen: Vec<u64> = loaded.events.iter().map(|ev| ev.ts_ms).collect();
        let unique: BTreeSet<u64> = seen.iter().copied().collect();
        assert_eq!(seen.len(), unique.len(), "duplicate records detected");
        for expected in (100..120u64).chain(appended) {
            assert!(unique.contains(&expected), "missing ts_ms={expected}");
        }
        Ok(())
    }
}

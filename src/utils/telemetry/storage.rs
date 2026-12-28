//! Strict `0o700` no-follow NDJSON storage, bounded ring rotation, and resilient reader.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::utils::fs_utils::{
    FileFingerprint, create_strict_dir_0700, fingerprint_from_meta, is_owned_by_current_user,
    open_append_nofollow, open_regular_file_sync, random_hex_bytes, resolve_agy_fast_cache_dir,
    resolve_path, verify_real_dir_owned,
};
use crate::utils::utf16::slice_utf8_bytes;

use super::{TELEMETRY_SCHEMA_VERSION, TelemetryEvent};

#[derive(serde::Deserialize)]
struct RecordVersion {
    v: u64,
}

#[derive(serde::Deserialize)]
struct StoredTelemetryEvent {
    #[serde(flatten)]
    event: TelemetryEvent,
    #[serde(default)]
    failed_session_key: Option<String>,
    #[serde(default)]
    failed_model: Option<String>,
}

pub(super) fn is_unsupported_schema_line(record: &[u8]) -> bool {
    record.trim_ascii_start().starts_with(b"{")
        && serde_json::from_slice::<RecordVersion>(record)
            .is_ok_and(|header| header.v != u64::from(TELEMETRY_SCHEMA_VERSION))
}

pub(super) fn is_legacy_schema_line(record: &[u8]) -> bool {
    record.trim_ascii_start().starts_with(b"{")
        && serde_json::from_slice::<RecordVersion>(record)
            .is_ok_and(|header| header.v < u64::from(TELEMETRY_SCHEMA_VERSION))
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires fn(&T) -> bool"
)]
fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

/// Maximum bytes per active NDJSON segment before rotation (2 MiB).
pub const DEFAULT_MAX_SEGMENT_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum number of rotated + active segments retained per stream (`5 × 2 MiB = 10 MiB` per
/// stream across `events` and `hook-attributions`).
pub const DEFAULT_MAX_SEGMENTS: usize = 5;
/// Maximum age of rotated telemetry segments before automatic pruning (30 days).
pub const DEFAULT_MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// Hard single-line byte cap for any emitted NDJSON record.
pub const MAX_EVENT_LINE_BYTES: usize = 2048;

/// Active NDJSON segment for tool call events and gap markers.
pub const ACTIVE_SEGMENT_NAME: &str = "events.jsonl";
/// Separate active NDJSON segment for `PostToolUse` `hook_attribution` observations.
pub const HOOK_ATTRIBUTION_SEGMENT_NAME: &str = "hook-attributions.jsonl";

#[derive(Clone, Copy)]
pub(super) struct SegmentStream {
    pub(super) active_name: &'static str,
    pub(super) rotated_prefix: &'static str,
    pub(super) lock_name: &'static str,
}

pub(super) const EVENTS_STREAM: SegmentStream = SegmentStream {
    active_name: ACTIVE_SEGMENT_NAME,
    rotated_prefix: "events.",
    lock_name: ".rotate.lock",
};

pub(super) const HOOK_ATTR_STREAM: SegmentStream = SegmentStream {
    active_name: HOOK_ATTRIBUTION_SEGMENT_NAME,
    rotated_prefix: "hook-attributions.",
    lock_name: ".rotate-hook-attr.lock",
};

/// Resolved telemetry directory and its strict ownership chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetryPaths {
    pub cache_dir: PathBuf,
    pub telemetry_dir: PathBuf,
    pub strict_dirs: Vec<PathBuf>,
}

/// Configurable disk-cap and retention policy for telemetry storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RotationPolicy {
    pub max_segment_bytes: u64,
    pub max_segments: usize,
    pub max_age_ms: u64,
}

impl Default for RotationPolicy {
    fn default() -> Self {
        Self {
            max_segment_bytes: DEFAULT_MAX_SEGMENT_BYTES,
            max_segments: DEFAULT_MAX_SEGMENTS,
            max_age_ms: DEFAULT_MAX_AGE_MS,
        }
    }
}

/// Result of reading local NDJSON telemetry segments.
#[derive(Debug, Clone, Default)]
pub struct ReadEventsResult {
    pub events: Vec<TelemetryEvent>,
    /// `telemetry_gap` records: not calls, only carriers of [`TelemetryEvent::dropped`].
    pub gap_markers: Vec<TelemetryEvent>,
    /// `hook_attribution` records emitted by `PostToolUse` for live `agy-fast` model/effort
    /// visibility without double-counting calls in `events`.
    pub hook_attributions: Vec<TelemetryEvent>,
    pub corrupt_lines: usize,
    pub unsupported_lines: usize,
    pub files_read: usize,
    pub total_bytes: u64,
    pub read_errors: usize,
}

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

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// Resolve telemetry paths honoring `AGY_FAST_TELEMETRY_DIR`, `AGY_FAST_CACHE_DIR`,
/// `GEMINI_HOME`, or `~/.gemini/cache/agy-fast/telemetry`.
#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "matches spill/host_compat Option<&HashMap<String, String>> env API"
)]
pub fn resolve_telemetry_paths(env: Option<&HashMap<String, String>>) -> Option<TelemetryPaths> {
    // An invalid override must not redirect a destructive operation to the default store.
    let override_dir = match env {
        Some(map) => map.get("AGY_FAST_TELEMETRY_DIR").cloned(),
        None => std::env::var_os("AGY_FAST_TELEMETRY_DIR")
            .map(std::ffi::OsString::into_string)
            .transpose()
            .ok()?,
    };
    if let Some(raw) = override_dir {
        let trimmed = raw.trim();
        if raw.chars().any(char::is_control) {
            return None;
        }
        if !trimmed.is_empty() {
            let telemetry_dir = resolve_path(trimmed, None);
            let cache_dir = telemetry_dir
                .parent()
                .map_or_else(|| telemetry_dir.clone(), Path::to_path_buf);
            return Some(TelemetryPaths {
                cache_dir,
                strict_dirs: vec![telemetry_dir.clone()],
                telemetry_dir,
            });
        }
    }

    let resolved = resolve_agy_fast_cache_dir(env, Some("telemetry"), true)?;
    Some(TelemetryPaths {
        cache_dir: resolved.cache_dir,
        telemetry_dir: resolved.target_dir,
        strict_dirs: resolved.strict_dirs,
    })
}

fn is_stream_segment_name(name: &str, stream: SegmentStream) -> bool {
    name == stream.active_name
        || (name.starts_with(stream.rotated_prefix)
            && Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl")))
}

/// Match only the current schema's active and rotated event and attribution files.
#[must_use]
pub fn is_telemetry_segment_name(name: &str) -> bool {
    is_stream_segment_name(name, EVENTS_STREAM) || is_stream_segment_name(name, HOOK_ATTR_STREAM)
}

// Earlier v3 readers count any hook model or session as attribution, even on failure.
// Preserve both for matching in new readers without feeding the old counters.
#[derive(serde::Serialize)]
struct FailedHook {
    #[serde(flatten)]
    event: TelemetryEvent,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed_session_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed_model: Option<String>,
}

fn encode_record(event: &TelemetryEvent) -> Option<String> {
    if event.observed_outcome != Some(super::HookOutcome::Failed) {
        return serde_json::to_string(event).ok();
    }
    let mut event = event.clone();
    let record = FailedHook {
        failed_session_key: event.session_key.take(),
        failed_model: event.model.take(),
        event,
    };
    serde_json::to_string(&record).ok()
}

/// Serialize one event into a bounded single-line NDJSON string (`<= MAX_EVENT_LINE_BYTES`).
#[must_use]
pub fn serialize_event_bounded(event: &TelemetryEvent) -> Option<String> {
    if !event.has_current_schema() {
        return None;
    }
    let serialized = encode_record(event)?;
    if serialized.len() <= MAX_EVENT_LINE_BYTES {
        return Some(serialized);
    }
    let mut trimmed = event.clone();
    if let Some(summary) = trimmed.error_summary.as_mut() {
        let cap = summary.len().min(64);
        *summary = slice_utf8_bytes(summary, cap).to_owned();
    }
    let fallback = encode_record(&trimmed)?;
    (fallback.len() <= MAX_EVENT_LINE_BYTES).then_some(fallback)
}

/// Append one serialized NDJSON event line into a verified `0o700` telemetry directory,
/// rotating and enforcing hard disk caps fail-open.
pub fn append_line_to_verified_dir(real_dir: &Path, line: &str, policy: RotationPolicy) -> bool {
    append_line_to_stream(real_dir, line, policy, EVENTS_STREAM)
}

/// Keep hook observations separate from tool calls.
pub fn append_hook_attribution_to_verified_dir(
    real_dir: &Path,
    line: &str,
    policy: RotationPolicy,
) -> bool {
    append_line_to_stream(real_dir, line, policy, HOOK_ATTR_STREAM)
}

fn append_line_to_stream(
    real_dir: &Path,
    line: &str,
    policy: RotationPolicy,
    stream: SegmentStream,
) -> bool {
    if line.is_empty() || line.len() > MAX_EVENT_LINE_BYTES || line.contains(['\n', '\r']) {
        return false;
    }
    if !verify_real_dir_owned(real_dir) {
        return false;
    }
    let active_path = real_dir.join(stream.active_name);
    // Reject symlinks before attempting to append.
    if let Ok(meta) = fs::symlink_metadata(&active_path)
        && (meta.file_type().is_symlink() || !meta.is_file() || !is_owned_by_current_user(&meta))
    {
        return false;
    }
    let Ok(mut file) = open_append_nofollow(&active_path) else {
        return false;
    };
    // A short write (full disk) can leave a fragment at the tail. End it first, so it stays one
    // corrupt line instead of swallowing this record; a clean file gets no blank lines. The check
    // reads through the append handle, so it inspects the file that this record goes to.
    let tail_len = file.metadata().map_or(0, |m| m.len());
    let mut payload = Vec::with_capacity(line.len().saturating_add(2));
    if ends_mid_record(&file, tail_len) {
        payload.push(b'\n');
    }
    payload.extend_from_slice(line.as_bytes());
    payload.push(b'\n');
    // One bounded write (<= MAX_EVENT_LINE_BYTES + 2 = 2050 B) on an O_APPEND fd keeps concurrent
    // multi-process NDJSON lines atomic and free of interleaving.
    if !write_record(&mut file, &payload) {
        return false;
    }
    let current_len = file.metadata().map_or(0, |m| m.len());
    drop(file);
    if current_len >= policy.max_segment_bytes {
        rotate_and_enforce_budget(real_dir, policy, stream);
    }
    true
}

/// Writes `payload`, which ends with the record's newline, in one write. Returns `true` when the
/// record is stored, also when only that newline is missing: readers accept a complete record at
/// the end of the file, and the next append supplies its delimiter. Counting it as lost would count
/// it twice. A short write is final: a second write could land after another process's append and
/// split the record.
fn write_record(out: &mut impl Write, payload: &[u8]) -> bool {
    let record_end = payload.len().saturating_sub(1);
    loop {
        match out.write(payload) {
            Ok(n) => return n > 0 && n >= record_end,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// True when the first `len` bytes of `file` do not end with a newline.
fn ends_mid_record(file: &fs::File, len: u64) -> bool {
    let Some(last) = len.checked_sub(1) else {
        return false;
    };
    let mut byte = [0u8; 1];
    #[cfg(unix)]
    let read = std::os::unix::fs::FileExt::read_exact_at(file, &mut byte, last);
    #[cfg(windows)]
    let read = std::os::windows::fs::FileExt::seek_read(file, &mut byte, last).and_then(|n| {
        if n == 1 {
            Ok(())
        } else {
            Err(std::io::ErrorKind::UnexpectedEof.into())
        }
    });
    read.is_ok_and(|()| byte != *b"\n")
}

/// Ensure the telemetry directory exists with strict `0o700` permissions and append one line.
pub fn append_line_strict(paths: &TelemetryPaths, line: &str, policy: RotationPolicy) -> bool {
    let Some(real_dir) = create_strict_dir_0700(&paths.telemetry_dir, &paths.strict_dirs) else {
        return false;
    };
    append_line_to_verified_dir(&real_dir, line, policy)
}

/// Ensure the telemetry directory exists with strict `0o700` permissions and append one
/// `hook_attribution` marker line into the isolated sibling segment.
pub fn append_hook_attribution_strict(
    paths: &TelemetryPaths,
    line: &str,
    policy: RotationPolicy,
) -> bool {
    let Some(real_dir) = create_strict_dir_0700(&paths.telemetry_dir, &paths.strict_dirs) else {
        return false;
    };
    append_hook_attribution_to_verified_dir(&real_dir, line, policy)
}

type SegmentListing = (Vec<(SegmentMeta, bool)>, usize);

pub(super) struct SegmentMeta {
    pub(super) path: PathBuf,
    pub(super) is_active: bool,
    pub(super) fingerprint: FileFingerprint,
    mtime_ms: u64,
}

fn list_verified_segments(real_dir: &Path, stream: SegmentStream) -> Vec<SegmentMeta> {
    list_verified_segments_checked(real_dir, Some(stream))
        .0
        .into_iter()
        .map(|(seg, _)| seg)
        .collect()
}

/// Scan `real_dir` once and return verified regular segments owned by the current user.
/// When `only_stream` is `None`, returns both `EVENTS_STREAM` (`hook_only = false`) and
/// `HOOK_ATTR_STREAM` (`hook_only = true`) in a single `fs::read_dir` pass so directory errors
/// are never double-counted.
pub(super) fn list_verified_segments_checked(
    real_dir: &Path,
    only_stream: Option<SegmentStream>,
) -> SegmentListing {
    let Ok(entries) = fs::read_dir(real_dir) else {
        return (Vec::new(), 1);
    };
    let mut out = Vec::new();
    let mut read_errors = 0usize;
    for entry_res in entries {
        let Ok(entry) = entry_res else {
            read_errors += 1;
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let (matched_stream, hook_only) = match only_stream {
            Some(stream) if is_stream_segment_name(&name, stream) => {
                (stream, stream.active_name == HOOK_ATTRIBUTION_SEGMENT_NAME)
            }
            None if is_stream_segment_name(&name, EVENTS_STREAM) => (EVENTS_STREAM, false),
            None if is_stream_segment_name(&name, HOOK_ATTR_STREAM) => (HOOK_ATTR_STREAM, true),
            Some(_) | None => continue,
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                read_errors += 1;
                continue;
            }
        };
        if meta.file_type().is_symlink() || !meta.is_file() || !is_owned_by_current_user(&meta) {
            read_errors += 1;
            continue;
        }
        let Ok(modified) = meta.modified() else {
            // An unknown modification time does not establish that the segment expired.
            read_errors += 1;
            continue;
        };
        let age_from_epoch = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
        let mtime_ms = u64::try_from(age_from_epoch.as_millis()).unwrap_or(u64::MAX);
        out.push((
            SegmentMeta {
                path,
                is_active: name == matched_stream.active_name,
                fingerprint: fingerprint_from_meta(&meta),
                mtime_ms,
            },
            hook_only,
        ));
    }
    // Chronological order within each stream: primary events first, hook attributions second,
    // oldest rotated segments before each stream's active segment.
    out.sort_by(|(a, a_hook), (b, b_hook)| {
        a_hook
            .cmp(b_hook)
            .then_with(|| a.is_active.cmp(&b.is_active))
            .then_with(|| a.mtime_ms.cmp(&b.mtime_ms))
            .then_with(|| a.path.cmp(&b.path))
    });
    (out, read_errors)
}

const STALE_ROTATE_LOCK_MS: u64 = 30_000;

pub(super) struct RotateLockGuard {
    path: PathBuf,
    fingerprint: Option<FileFingerprint>,
}

impl RotateLockGuard {
    pub(super) fn still_owned(&self) -> bool {
        let Some(expected) = self.fingerprint else {
            return false;
        };
        let Ok(meta) = fs::symlink_metadata(&self.path) else {
            return false;
        };
        !meta.file_type().is_symlink()
            && meta.is_file()
            && is_owned_by_current_user(&meta)
            && fingerprint_from_meta(&meta) == expected
    }
}

impl Drop for RotateLockGuard {
    fn drop(&mut self) {
        if self.still_owned() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn create_exclusive_lock_file(lock_path: &Path) -> std::io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
    }
    opts.open(lock_path)
}

fn is_stale_owned_lock_file(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    !meta.file_type().is_symlink()
        && meta.is_file()
        && is_owned_by_current_user(&meta)
        && meta
            .modified()
            .ok()
            .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
            .is_some_and(|age| age > std::time::Duration::from_millis(STALE_ROTATE_LOCK_MS))
}

fn acquire_lock_guard(lock_path: PathBuf) -> std::io::Result<RotateLockGuard> {
    let file = create_exclusive_lock_file(&lock_path)?;
    let fingerprint = file
        .metadata()
        .ok()
        .map(|meta| fingerprint_from_meta(&meta));
    Ok(RotateLockGuard {
        path: lock_path,
        fingerprint,
    })
}

fn try_acquire_reap_lock(reap_path: &Path) -> Option<RotateLockGuard> {
    for attempt in 0..2 {
        match acquire_lock_guard(reap_path.to_path_buf()) {
            Ok(guard) => return Some(guard),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && attempt == 0 => {
                if is_stale_owned_lock_file(reap_path) {
                    let _ = fs::remove_file(reap_path);
                    continue;
                }
                return None;
            }
            Err(_) => return None,
        }
    }
    None
}

pub(super) fn try_acquire_rotate_lock(real_dir: &Path, lock_name: &str) -> Option<RotateLockGuard> {
    let lock_path = real_dir.join(lock_name);
    let reap_path = real_dir.join(format!("{lock_name}.reap"));
    // Atomic `O_CREAT | O_EXCL` lock file (never `flock`) avoids POSIX `fork()` -> `exec()`
    // fd inheritance races when sibling threads spawn child processes (e.g. `run_checks`).
    for attempt in 0..2 {
        match acquire_lock_guard(lock_path.clone()) {
            Ok(guard) => return Some(guard),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && attempt == 0 => {
                if is_stale_owned_lock_file(&lock_path) {
                    // Serialize stale-lock reaping so two contenders cannot unlink a fresh lock
                    // created by the winner between the age check and remove_file().
                    let reap_guard = try_acquire_reap_lock(&reap_path)?;
                    if is_stale_owned_lock_file(&lock_path) {
                        let _ = fs::remove_file(&lock_path);
                    }
                    drop(reap_guard);
                    continue;
                }
                return None;
            }
            Err(_) => return None,
        }
    }
    None
}

fn rotate_and_enforce_budget(real_dir: &Path, policy: RotationPolicy, stream: SegmentStream) {
    // Non-blocking rotation lock prevents N racing processes from rotating a freshly created
    // tiny active segment and churning older segments out of the ring.
    let Some(lock_guard) = try_acquire_rotate_lock(real_dir, stream.lock_name) else {
        return;
    };

    let active_path = real_dir.join(stream.active_name);
    let should_rotate = fs::symlink_metadata(&active_path).is_ok_and(|meta| {
        !meta.file_type().is_symlink()
            && meta.is_file()
            && is_owned_by_current_user(&meta)
            && meta.len() >= policy.max_segment_bytes
    });
    if should_rotate && lock_guard.still_owned() {
        let rotated_name = format!(
            "{}{}.{}.jsonl",
            stream.rotated_prefix,
            now_epoch_ms(),
            random_hex_bytes(6)
        );
        let rotated_path = real_dir.join(rotated_name);
        let _ = fs::rename(&active_path, &rotated_path);
    }

    let max_segments = policy.max_segments.max(1);
    let max_total_bytes = policy
        .max_segment_bytes
        .saturating_mul(u64::try_from(max_segments).unwrap_or(1));
    let now = now_epoch_ms();
    let mut segments = list_verified_segments(real_dir, stream);

    // First remove expired rotated segments.
    if policy.max_age_ms > 0 {
        segments.retain(|seg| {
            seg.is_active
                || now.saturating_sub(seg.mtime_ms) <= policy.max_age_ms
                || fs::remove_file(&seg.path)
                    .is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound)
        });
    }

    // Enforce segment-count and total-byte hard caps by deleting oldest rotated segments first.
    let mut total_bytes: u64 = segments
        .iter()
        .fold(0u64, |acc, s| acc.saturating_add(s.fingerprint.size));
    let mut remaining = segments.len();
    for seg in &segments {
        if remaining <= max_segments && total_bytes <= max_total_bytes {
            break;
        }
        if seg.is_active && remaining > 1 {
            continue;
        }
        match fs::remove_file(&seg.path) {
            Ok(()) => {
                remaining = remaining.saturating_sub(1);
                total_bytes = total_bytes.saturating_sub(seg.fingerprint.size);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                remaining = remaining.saturating_sub(1);
                total_bytes = total_bytes.saturating_sub(seg.fingerprint.size);
            }
            Err(_) => {}
        }
    }
}

/// An absent store is normal before the first write. Other inspection failures mean
/// the set of segments is incomplete, for both queries and retention.
fn inspect_store(paths: &TelemetryPaths) -> SegmentListing {
    let dir = &paths.telemetry_dir;
    if fs::symlink_metadata(dir).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return (Vec::new(), 0);
    }
    if !verify_real_dir_owned(dir) {
        return (Vec::new(), 1);
    }
    let Ok(real_dir) = fs::canonicalize(dir) else {
        return (Vec::new(), 1);
    };
    if !verify_real_dir_owned(&real_dir) {
        return (Vec::new(), 1);
    }
    list_verified_segments_checked(&real_dir, None)
}

/// A change in store identity, segment metadata or inspection failures invalidates
/// the dashboard snapshot. Use exactly the reader's no-follow segment selection.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StoreFingerprint {
    directory: PathBuf,
    pub(crate) segments: Vec<(PathBuf, FileFingerprint)>,
    read_errors: usize,
}

pub(crate) fn store_fingerprint(paths: &TelemetryPaths) -> StoreFingerprint {
    let (segments, read_errors) = inspect_store(paths);
    StoreFingerprint {
        directory: paths.telemetry_dir.clone(),
        segments: segments
            .into_iter()
            .map(|(s, _)| (s.path, s.fingerprint))
            .collect(),
        read_errors,
    }
}

/// Read all valid telemetry events from `paths`, skipping malformed or truncated NDJSON lines.
#[must_use]
pub fn read_events(paths: &TelemetryPaths) -> ReadEventsResult {
    read_stable_segments(|| inspect_store(paths))
}

fn read_stable_segments(mut inspect: impl FnMut() -> SegmentListing) -> ReadEventsResult {
    let (mut segments, mut read_errors) = inspect();
    // A rotation can replace the active path before open succeeds. Compare names
    // across the read, ignoring normal appends. Discard the first pass on change
    // so a renamed segment never contributes twice. Bound retries under churn.
    for _ in 0..2 {
        let mut result = ReadEventsResult {
            read_errors,
            ..ReadEventsResult::default()
        };
        for (seg, hook_only) in &segments {
            if read_segment(&seg.path, *hook_only, &mut result).is_err() {
                result.read_errors += 1;
            }
        }
        let (next, errors) = inspect();
        if segments
            .iter()
            .map(|(s, _)| &s.path)
            .eq(next.iter().map(|(s, _)| &s.path))
        {
            result.read_errors = result.read_errors.max(errors);
            return result;
        }
        (segments, read_errors) = (next, errors);
    }
    ReadEventsResult {
        read_errors: read_errors.max(1),
        ..ReadEventsResult::default()
    }
}

fn read_segment(
    path: &Path,
    hook_only: bool,
    result: &mut ReadEventsResult,
) -> std::io::Result<()> {
    let (file, meta) = open_regular_file_sync(path, true)?;
    if !is_owned_by_current_user(&meta) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    result.files_read += 1;
    result.total_bytes = result.total_bytes.saturating_add(meta.len());
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    // Bound memory even for a corrupt line and allow CRLF framing.
    let limit = MAX_EVENT_LINE_BYTES + 2;
    loop {
        line.clear();
        if reader
            .by_ref()
            .take(limit as u64)
            .read_until(b'\n', &mut line)?
            == 0
        {
            break;
        }
        if line.len() == limit && !line.ends_with(b"\n") {
            reader.skip_until(b'\n')?;
            result.corrupt_lines += 1;
            continue;
        }
        let record = line
            .strip_suffix(b"\r\n")
            .or_else(|| line.strip_suffix(b"\n"))
            .unwrap_or(&line);
        if record.len() > MAX_EVENT_LINE_BYTES {
            result.corrupt_lines += 1;
            continue;
        }
        if record.trim_ascii().is_empty() {
            continue;
        }
        let StoredTelemetryEvent {
            mut event,
            failed_session_key,
            failed_model,
        } = match serde_json::from_slice::<StoredTelemetryEvent>(record) {
            Ok(decoded) if decoded.event.v == TELEMETRY_SCHEMA_VERSION => decoded,
            // A foreign schema may lack required fields or use a different type.
            // Probe only rejected rows so current records need just one decode.
            _ => {
                if is_unsupported_schema_line(record) {
                    result.unsupported_lines += 1;
                } else {
                    result.corrupt_lines += 1;
                }
                continue;
            }
        };
        if failed_session_key.is_some() || failed_model.is_some() {
            if !event.is_hook_attribution()
                || event.observed_outcome != Some(super::HookOutcome::Failed)
                || event.session_key.is_some()
                || event.model.is_some()
            {
                result.corrupt_lines += 1;
                continue;
            }
            event.session_key = failed_session_key;
            event.model = failed_model;
        }
        if !event.sanitize_stored_record(hook_only) {
            result.corrupt_lines += 1;
            continue;
        }
        if hook_only {
            result.hook_attributions.push(event);
        } else if event.is_gap_marker() {
            result.gap_markers.push(event);
        } else {
            result.events.push(event);
        }
    }
    Ok(())
}

/// Prune rotated or all telemetry files inside `paths`.
#[must_use]
pub fn prune_telemetry(
    paths: &TelemetryPaths,
    max_age_ms: Option<u64>,
    clear_all: bool,
) -> PruneReport {
    let (segments, read_errors) = inspect_store(paths);
    let mut report = PruneReport {
        read_errors,
        ..PruneReport::default()
    };
    let now = now_epoch_ms();
    let cutoff = max_age_ms.unwrap_or(DEFAULT_MAX_AGE_MS);
    for (seg, _) in segments {
        let should_remove = clear_all
            || (!seg.is_active && cutoff > 0 && now.saturating_sub(seg.mtime_ms) > cutoff);
        if should_remove {
            match fs::remove_file(&seg.path) {
                Ok(()) => {
                    report.removed_files += 1;
                    report.freed_bytes = report.freed_bytes.saturating_add(seg.fingerprint.size);
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => report.failed_removals += 1,
            }
        }
        report.remaining_files += 1;
        report.remaining_bytes = report.remaining_bytes.saturating_add(seg.fingerprint.size);
    }
    report
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};

    use super::write_record;

    #[test]
    fn rotation_during_read_preserves_retained_segments() -> Result<(), Box<dyn std::error::Error>>
    {
        use super::{
            ACTIVE_SEGMENT_NAME, TelemetryEvent, TelemetryPaths, inspect_store,
            read_stable_segments,
        };
        for recreate in [true, false] {
            let dir = tempfile::tempdir()?;
            let paths = TelemetryPaths {
                cache_dir: dir.path().to_owned(),
                telemetry_dir: dir.path().to_owned(),
                strict_dirs: vec![dir.path().to_owned()],
            };
            let active = dir.path().join(ACTIVE_SEGMENT_NAME);
            let markers =
                [1, 2, 3].map(|n| TelemetryEvent::gap_marker("ws:aabbccddeeff".to_owned(), n));
            std::fs::write(
                dir.path().join("events.old.jsonl"),
                serde_json::to_vec(&markers[0])?,
            )?;
            std::fs::write(&active, serde_json::to_vec(&markers[1])?)?;
            let mut before_rotation = Some(inspect_store(&paths));
            std::fs::rename(&active, dir.path().join("events.rotated.jsonl"))?;
            if recreate {
                std::fs::write(&active, serde_json::to_vec(&markers[2])?)?;
            }
            let read = read_stable_segments(|| {
                before_rotation
                    .take()
                    .unwrap_or_else(|| inspect_store(&paths))
            });
            assert_eq!(read.read_errors, 0);
            assert_eq!(read.files_read, 2 + usize::from(recreate));
            assert_eq!(read.gap_markers, markers[..read.files_read]);
        }
        Ok(())
    }

    #[test]
    fn continued_rotation_stops_with_an_incomplete_read() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut attempts = 0;
        let result = super::read_stable_segments(|| {
            attempts += 1;
            let file = dir.path().join(format!("events.{attempts}.jsonl"));
            assert!(std::fs::write(file, "").is_ok());
            super::list_verified_segments_checked(dir.path(), None)
        });
        assert_eq!(attempts, 3);
        assert_eq!(result.read_errors, 1);
        assert_eq!(result.files_read, 0);
        Ok(())
    }

    #[test]
    fn rejected_cli_names_cannot_mask_calls_as_gap_markers()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::utils::telemetry::{
            ACTIVE_SEGMENT_NAME, HOOK_ATTRIBUTION_TOOL, TelemetryEvent, TelemetryPaths,
            TelemetrySurface, read_events,
        };

        let root = tempfile::tempdir()?;
        let paths = TelemetryPaths {
            cache_dir: root.path().to_owned(),
            telemetry_dir: root.path().to_owned(),
            strict_dirs: vec![root.path().to_owned()],
        };
        let marker = TelemetryEvent::gap_marker("ws:aabbccddeeff".to_owned(), 3);
        let mut rejected_gap = TelemetryEvent::gap_marker("ws:aabbccddeeff".to_owned(), 0);
        rejected_gap.surface = TelemetrySurface::Cli;
        rejected_gap.ok = false;
        let mut rejected_hook = TelemetryEvent::gap_marker("ws:aabbccddeeff".to_owned(), 0);
        rejected_hook.surface = TelemetrySurface::Cli;
        rejected_hook.tool = HOOK_ATTRIBUTION_TOOL.to_owned();
        rejected_hook.ok = false;
        let original = format!(
            "{}\n{}\n{}\n",
            serde_json::to_string(&rejected_gap)?,
            serde_json::to_string(&rejected_hook)?,
            serde_json::to_string(&marker)?
        );
        let file = root.path().join(ACTIVE_SEGMENT_NAME);
        std::fs::write(&file, &original)?;
        let read = read_events(&paths);
        assert_eq!(read.events.len(), 2);
        assert!(read.events.iter().all(|ev| ev.tool == "unknown"));
        assert_eq!(read.hook_attributions, Vec::<TelemetryEvent>::new());
        assert_eq!(read.gap_markers, [marker]);
        assert_eq!(std::fs::read_to_string(&file)?, original);
        Ok(())
    }

    /// Accepts `room` bytes, then fails like a full disk.
    struct FullDisk {
        stored: Vec<u8>,
        room: usize,
    }

    impl Write for FullDisk {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = buf.len().min(self.room.saturating_sub(self.stored.len()));
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::StorageFull, "full"));
            }
            self.stored.extend(buf.iter().take(n));
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn stored_with_room(room: usize) -> bool {
        let mut out = FullDisk {
            stored: Vec::new(),
            room,
        };
        write_record(&mut out, b"{\"x\":1}\n")
    }

    #[test]
    fn a_record_counts_as_stored_only_when_its_json_is_complete() {
        assert!(stored_with_room(8), "whole record");
        assert!(stored_with_room(7), "complete JSON without its newline");
        assert!(!stored_with_room(6), "truncated JSON");
        assert!(!stored_with_room(0), "nothing written");
    }

    /// Accepts at most `chunk` bytes per write and never fails.
    struct ShortWrites {
        stored: Vec<u8>,
        chunk: usize,
    }

    impl Write for ShortWrites {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = buf.len().min(self.chunk);
            self.stored.extend(buf.iter().take(n));
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_short_write_is_not_continued_by_a_second_write() {
        let mut out = ShortWrites {
            stored: Vec::new(),
            chunk: 3,
        };
        assert!(!write_record(&mut out, b"{\"x\":1}\n"), "partial record");
        assert_eq!(out.stored, b"{\"x");
    }
}

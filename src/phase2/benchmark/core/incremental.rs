//! Verified append-only incremental transcript parsing and per-tick cross-window sharing.
//!
//! Live dashboard watchers poll every few seconds while 1–6 active Antigravity transcripts grow
//! by a few kilobytes per turn. Re-parsing multi-megabyte JSONL files from byte 0 on every tick
//! (and once per cached time window) wastes significant CPU and I/O.
//!
//! This module maintains a strictly bounded, LRU + idle-evicted incremental state for recently
//! active transcripts only:
//! - Before seeking to `committed_offset`, every reuse verifies regular-file metadata, length,
//!   platform file identity `(dev, ino)` on Unix, and SHA-256 digests of both the header window
//!   (`0..min(offset, 8 KiB)`) and the tail window (`offset - 8 KiB..offset`). Any truncation,
//!   replacement, rotation, or in-place rewrite fails closed to a full byte-0 parse.
//! - Complete newline-terminated lines advance `committed_offset`. An incomplete trailing line
//!   without `\n` is applied transiently without mutating committed state so mid-write flushes
//!   never corrupt or drop a step.
//! - Settled historical transcripts older than [`ACTIVE_FILE_WINDOW_NS`] are never retained in
//!   the incremental cache, keeping steady-state memory overhead at zero when sessions are idle.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use memchr::memmem;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::analyze::analyze_single_session;
use super::cli_parse::extract_agy_fast_tool_name;
use super::ledger::{classify_transcript_surface, redact_session_id};
use super::session_identity::{IdentityScan, TimeWindow};
use super::transcript::{
    AnalyzedFileOutcome, ParsedJsonlLine, SlimGenericStep, TRANSCRIPT_READ_BUFFER_BYTES,
    make_skipped_entry, may_reach_window, parse_transcript_jsonl_line,
};
use super::types::{
    LoadedSession, MAX_TRANSCRIPT_LINE_BYTES, SessionIdentity, SkippedTranscriptFile,
    TranscriptStep, TranscriptToolCall, parse_time_ms,
};

const FINGERPRINT_WINDOW_BYTES: u64 = 8 * 1024;
/// Only transcripts modified within 15 minutes of the refresh clock are kept in incremental state.
const ACTIVE_FILE_WINDOW_NS: u128 = 15 * 60 * 1_000_000_000;
/// Evict active entries untouched for 2 minutes so idle sessions release parsed step memory.
const IDLE_EVICT_AFTER: Duration = Duration::from_secs(120);
const MAX_INCREMENTAL_FILES: usize = 16;
const MAX_ENTRY_ESTIMATED_BYTES: usize = 4 * 1024 * 1024;
const MAX_INCREMENTAL_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_TICK_STATE_BYTES: usize = 32 * 1024 * 1024;

#[cfg(unix)]
pub(crate) fn file_identity(meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
pub(crate) const fn file_identity(_meta: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

#[derive(Debug, Clone)]
struct TrailingLineState {
    step: Option<TranscriptStep>,
    valid_step: bool,
    malformed: u64,
    identity: SessionIdentity,
    ts_ms: Option<i64>,
    has_step_without_ts: bool,
}

/// Verified committed parse state of one active JSONL transcript plus any transient trailing line.
#[derive(Debug, Clone)]
pub(crate) struct IncrementalFileState {
    file_id: (u64, u64),
    committed_offset: u64,
    header_hash: [u8; 32],
    tail_hash: [u8; 32],
    scan: IdentityScan,
    steps: Vec<TranscriptStep>,
    has_valid_step: bool,
    malformed: u64,
    last_planner_had_agy_fast: bool,
    last_planner_had_spawn: bool,
    last_planner_had_calls: bool,
    min_step_ts_ms: Option<i64>,
    max_step_ts_ms: Option<i64>,
    all_steps_have_ts: bool,
    trailing: Option<TrailingLineState>,
    estimated_bytes: usize,
    last_touched: Instant,
}

impl IncrementalFileState {
    fn empty(file_id: (u64, u64), now: Instant) -> Self {
        Self {
            file_id,
            committed_offset: 0,
            header_hash: [0u8; 32],
            tail_hash: [0u8; 32],
            scan: IdentityScan::default(),
            steps: Vec::new(),
            has_valid_step: false,
            malformed: 0,
            last_planner_had_agy_fast: false,
            last_planner_had_spawn: false,
            last_planner_had_calls: false,
            min_step_ts_ms: None,
            max_step_ts_ms: None,
            all_steps_have_ts: true,
            trailing: None,
            estimated_bytes: 0,
            last_touched: now,
        }
    }

    fn effective_has_valid_step(&self) -> bool {
        self.has_valid_step || self.trailing.as_ref().is_some_and(|t| t.valid_step)
    }

    fn effective_malformed(&self) -> u64 {
        self.malformed
            .saturating_add(self.trailing.as_ref().map_or(0, |t| t.malformed))
    }

    fn effective_identity(&self) -> SessionIdentity {
        match &self.trailing {
            Some(t) => t.identity.clone(),
            None => self.scan.finish(),
        }
    }

    fn effective_all_steps_have_ts(&self) -> bool {
        self.all_steps_have_ts
            && !self
                .trailing
                .as_ref()
                .is_some_and(|t| t.has_step_without_ts)
    }

    fn effective_ts_bounds(&self) -> (Option<i64>, Option<i64>) {
        let mut min_ts = self.min_step_ts_ms;
        let mut max_ts = self.max_step_ts_ms;
        if let Some(t_ms) = self.trailing.as_ref().and_then(|t| t.ts_ms) {
            min_ts = Some(min_ts.map_or(t_ms, |m| m.min(t_ms)));
            max_ts = Some(max_ts.map_or(t_ms, |m| m.max(t_ms)));
        }
        (min_ts, max_ts)
    }

    pub(crate) fn window_covers_all_steps(
        &self,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
    ) -> bool {
        if since_ms.is_none() && until_ms.is_none() {
            return true;
        }
        if !self.effective_all_steps_have_ts() {
            return false;
        }
        let (min_ts, max_ts) = self.effective_ts_bounds();
        let after_since = since_ms.is_none_or(|s| min_ts.is_none_or(|m| m >= s));
        let before_until = until_ms.is_none_or(|u| max_ts.is_none_or(|m| m <= u));
        after_since && before_until
    }

    fn observe_step_timestamp(&mut self, step: &TranscriptStep) {
        if let Some(ms) = parse_time_ms(step.created_at.as_deref()) {
            self.min_step_ts_ms = Some(self.min_step_ts_ms.map_or(ms, |m| m.min(ms)));
            self.max_step_ts_ms = Some(self.max_step_ts_ms.map_or(ms, |m| m.max(ms)));
        } else {
            self.all_steps_have_ts = false;
        }
    }

    fn update_planner_tracking(&mut self, step: &TranscriptStep) {
        let has_ts = parse_time_ms(step.created_at.as_deref()).is_some();
        match step.step_type.as_deref() {
            Some("USER_INPUT") => {
                // Bounded time windows skip timestamp-less steps; keep the active planner flags
                // conservatively set if a timestamp-less boundary sits between a planner call and
                // its GENERIC result so SlimGenericStep stays strictly parity-preserving.
                if has_ts {
                    self.last_planner_had_agy_fast = false;
                    self.last_planner_had_spawn = false;
                    self.last_planner_had_calls = false;
                }
            }
            Some("SYSTEM_MESSAGE") if !self.last_planner_had_calls => {
                if has_ts {
                    self.last_planner_had_agy_fast = false;
                    self.last_planner_had_spawn = false;
                }
            }
            Some("PLANNER_RESPONSE") => {
                let calls = step.tool_calls.as_deref().unwrap_or(&[]);
                let has_calls = !calls.is_empty();
                let has_agy_fast = calls
                    .iter()
                    .any(|c| extract_agy_fast_tool_name(c).is_some());
                let has_spawn = calls
                    .iter()
                    .any(|c| matches!(c.name.as_deref(), Some("invoke_subagent" | "swarm")));
                if has_ts {
                    self.last_planner_had_calls = has_calls;
                    self.last_planner_had_agy_fast = has_agy_fast;
                    self.last_planner_had_spawn = has_spawn;
                } else {
                    self.last_planner_had_calls |= has_calls;
                    self.last_planner_had_agy_fast |= has_agy_fast;
                    self.last_planner_had_spawn |= has_spawn;
                }
            }
            _ => {}
        }
    }

    fn apply_committed_line(&mut self, maybe_line: Option<&str>) {
        let Some(line) = maybe_line else {
            self.scan.observe_unparsed_line();
            self.malformed = self.malformed.saturating_add(1);
            return;
        };
        if self.has_valid_step
            && !self.last_planner_had_agy_fast
            && !self.last_planner_had_spawn
            && memmem::find(line.as_bytes(), b"\"GENERIC\"").is_some()
            && let Ok(slim) = serde_json::from_str::<SlimGenericStep>(line)
            && slim.step_type.as_deref() == Some("GENERIC")
        {
            let step = slim.into_transcript_step();
            self.observe_step_timestamp(&step);
            self.estimated_bytes = self
                .estimated_bytes
                .saturating_add(estimate_step_bytes(&step));
            self.steps.push(step);
            return;
        }
        match parse_transcript_jsonl_line(line) {
            ParsedJsonlLine::Step(step) => {
                self.has_valid_step = true;
                self.scan.observe(&step);
                self.update_planner_tracking(&step);
                self.observe_step_timestamp(&step);
                self.estimated_bytes = self
                    .estimated_bytes
                    .saturating_add(estimate_step_bytes(&step));
                self.steps.push(*step);
            }
            ParsedJsonlLine::Malformed => {
                self.scan.observe_unparsed_line();
                self.malformed = self.malformed.saturating_add(1);
            }
            ParsedJsonlLine::Empty => {}
        }
    }

    fn set_trailing_line(&mut self, maybe_line: Option<&str>) {
        let mut scan = self.scan.clone();
        let Some(line) = maybe_line else {
            scan.observe_unparsed_line();
            self.trailing = Some(TrailingLineState {
                step: None,
                valid_step: false,
                malformed: 1,
                identity: scan.finish(),
                ts_ms: None,
                has_step_without_ts: false,
            });
            return;
        };
        if self.has_valid_step
            && !self.last_planner_had_agy_fast
            && !self.last_planner_had_spawn
            && memmem::find(line.as_bytes(), b"\"GENERIC\"").is_some()
            && let Ok(slim) = serde_json::from_str::<SlimGenericStep>(line)
            && slim.step_type.as_deref() == Some("GENERIC")
        {
            let step = slim.into_transcript_step();
            let ts_ms = parse_time_ms(step.created_at.as_deref());
            self.trailing = Some(TrailingLineState {
                has_step_without_ts: ts_ms.is_none(),
                ts_ms,
                step: Some(step),
                valid_step: true,
                malformed: 0,
                identity: scan.finish(),
            });
            return;
        }
        match parse_transcript_jsonl_line(line) {
            ParsedJsonlLine::Step(step) => {
                scan.observe(&step);
                let ts_ms = parse_time_ms(step.created_at.as_deref());
                self.trailing = Some(TrailingLineState {
                    has_step_without_ts: ts_ms.is_none(),
                    ts_ms,
                    step: Some(*step),
                    valid_step: true,
                    malformed: 0,
                    identity: scan.finish(),
                });
            }
            ParsedJsonlLine::Malformed => {
                scan.observe_unparsed_line();
                self.trailing = Some(TrailingLineState {
                    step: None,
                    valid_step: false,
                    malformed: 1,
                    identity: scan.finish(),
                    ts_ms: None,
                    has_step_without_ts: false,
                });
            }
            ParsedJsonlLine::Empty => {
                self.trailing = None;
            }
        }
    }

    pub(crate) fn analyze_for_window(
        &self,
        file: &str,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
    ) -> AnalyzedFileOutcome {
        let has_valid = self.effective_has_valid_step();
        let malformed = self.effective_malformed();
        if !has_valid && malformed > 0 {
            let suffix = if malformed == 1 { "" } else { "s" };
            return AnalyzedFileOutcome::Skipped(SkippedTranscriptFile {
                path: file.to_owned(),
                reason: format!(
                    "corrupted JSONL (0 valid steps, {malformed} malformed line{suffix})"
                ),
                code: None,
            });
        }

        let window = TimeWindow { since_ms, until_ms };
        let trailing_step = self.trailing.as_ref().and_then(|t| t.step.as_ref());
        let steps: Vec<TranscriptStep> = self
            .steps
            .iter()
            .chain(trailing_step)
            .filter(|s| window.contains(s.created_at.as_deref()))
            .cloned()
            .collect();
        if !steps
            .iter()
            .any(|s| s.step_type.as_deref() == Some("PLANNER_RESPONSE"))
        {
            return AnalyzedFileOutcome::Empty;
        }

        let loaded = LoadedSession {
            steps,
            identity: self.effective_identity(),
        };
        let path = Path::new(file);
        let surface = classify_transcript_surface(path);
        let session_id = redact_session_id(path);
        AnalyzedFileOutcome::Session(Box::new(analyze_single_session(
            &loaded,
            &surface,
            &session_id,
        )))
    }
}

fn estimate_json_value_bytes_depth(val: Option<&Value>, depth: usize) -> usize {
    match val {
        Some(Value::String(s)) => s.len(),
        Some(Value::Array(arr)) => {
            let base = arr.len().saturating_mul(24);
            if depth == 0 {
                return base;
            }
            arr.iter().fold(base, |acc, item| {
                acc.saturating_add(estimate_json_value_bytes_depth(Some(item), depth - 1))
            })
        }
        Some(Value::Object(map)) => {
            let base = map.len().saturating_mul(32);
            if depth == 0 {
                return base;
            }
            map.iter().fold(base, |acc, (k, v)| {
                acc.saturating_add(k.len())
                    .saturating_add(estimate_json_value_bytes_depth(Some(v), depth - 1))
            })
        }
        _ => 0,
    }
}

fn estimate_json_value_bytes(val: Option<&Value>) -> usize {
    estimate_json_value_bytes_depth(val, 8)
}

fn estimate_tool_call_bytes(call: &TranscriptToolCall) -> usize {
    std::mem::size_of::<TranscriptToolCall>()
        .saturating_add(call.name.as_ref().map_or(0, String::len))
        .saturating_add(estimate_json_value_bytes(call.args.as_ref()))
        .saturating_add(estimate_json_value_bytes(call.arguments.as_ref()))
}

fn estimate_step_bytes(step: &TranscriptStep) -> usize {
    let calls_bytes = step.tool_calls.as_ref().map_or(0, |calls| {
        calls.iter().fold(0usize, |acc, c| {
            acc.saturating_add(estimate_tool_call_bytes(c))
        })
    });
    std::mem::size_of::<TranscriptStep>()
        .saturating_add(estimate_json_value_bytes(step.content.as_ref()))
        .saturating_add(estimate_json_value_bytes(step.response.as_ref()))
        .saturating_add(estimate_json_value_bytes(step.thinking.as_ref()))
        .saturating_add(estimate_json_value_bytes(step.error.as_ref()))
        .saturating_add(step.model.as_ref().map_or(0, String::len))
        .saturating_add(step.created_at.as_ref().map_or(0, String::len))
        .saturating_add(calls_bytes)
}

fn sha256_file_slice(file: &mut File, start: u64, len: usize) -> io::Result<[u8; 32]> {
    file.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    let mut hasher = Sha256::new();
    hasher.update(&buf);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

fn compute_header_and_tail_hashes(
    file: &mut File,
    offset: u64,
) -> io::Result<([u8; 32], [u8; 32])> {
    if offset == 0 {
        return Ok(([0u8; 32], [0u8; 32]));
    }
    let head_len = usize::try_from(offset.min(FINGERPRINT_WINDOW_BYTES)).unwrap_or(0);
    let header_hash = sha256_file_slice(file, 0, head_len)?;
    if offset <= FINGERPRINT_WINDOW_BYTES {
        return Ok((header_hash, header_hash));
    }
    let tail_len = usize::try_from(FINGERPRINT_WINDOW_BYTES).unwrap_or(0);
    let tail_start = offset.saturating_sub(FINGERPRINT_WINDOW_BYTES);
    let tail_hash = sha256_file_slice(file, tail_start, tail_len)?;
    Ok((header_hash, tail_hash))
}

fn verify_prefix_and_tail(
    file: &mut File,
    offset: u64,
    expected_header: &[u8; 32],
    expected_tail: &[u8; 32],
) -> io::Result<bool> {
    if offset == 0 {
        return Ok(true);
    }
    let head_len = usize::try_from(offset.min(FINGERPRINT_WINDOW_BYTES)).unwrap_or(0);
    let actual_head = sha256_file_slice(file, 0, head_len)?;
    if &actual_head != expected_header {
        return Ok(false);
    }
    if offset <= FINGERPRINT_WINDOW_BYTES {
        return Ok(true);
    }
    let tail_len = usize::try_from(FINGERPRINT_WINDOW_BYTES).unwrap_or(0);
    let tail_start = offset.saturating_sub(FINGERPRINT_WINDOW_BYTES);
    let actual_tail = sha256_file_slice(file, tail_start, tail_len)?;
    Ok(&actual_tail == expected_tail)
}

fn drain_until_newline_counted<R: BufRead>(reader: &mut R) -> io::Result<(u64, bool)> {
    let mut drained = 0u64;
    loop {
        let (consume_len, found) = match reader.fill_buf() {
            Ok([]) => return Ok((drained, false)),
            Ok(available) => available
                .iter()
                .position(|&b| b == b'\n')
                .map_or((available.len(), false), |pos| (pos + 1, true)),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        reader.consume(consume_len);
        drained = drained.saturating_add(u64::try_from(consume_len).unwrap_or(u64::MAX));
        if found {
            return Ok((drained, true));
        }
    }
}

/// Read lines from `start_offset` to EOF, updating `state` in place and returning bytes read.
fn parse_from_offset(
    file: &mut File,
    start_offset: u64,
    state: &mut IncrementalFileState,
) -> io::Result<u64> {
    file.seek(SeekFrom::Start(start_offset))?;
    let mut reader = BufReader::with_capacity(TRANSCRIPT_READ_BUFFER_BYTES, file);
    let mut buf = Vec::new();
    let max_read = u64::try_from(MAX_TRANSCRIPT_LINE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let mut total_read = 0u64;
    let mut committed = start_offset;
    state.trailing = None;

    loop {
        buf.clear();
        let bytes_read = reader.by_ref().take(max_read).read_until(b'\n', &mut buf)?;
        if bytes_read == 0 {
            break;
        }
        let chunk_u64 = u64::try_from(bytes_read).unwrap_or(u64::MAX);
        total_read = total_read.saturating_add(chunk_u64);

        if buf.len() > MAX_TRANSCRIPT_LINE_BYTES && !buf.ends_with(b"\n") {
            let (drained, found_newline) = drain_until_newline_counted(&mut reader)?;
            total_read = total_read.saturating_add(drained);
            if found_newline {
                committed = committed.saturating_add(chunk_u64).saturating_add(drained);
                state.apply_committed_line(None);
            } else {
                state.set_trailing_line(None);
                break;
            }
            continue;
        }

        let complete_line = buf.ends_with(b"\n");
        let maybe_str = std::str::from_utf8(&buf).ok();
        if complete_line {
            committed = committed.saturating_add(chunk_u64);
            state.apply_committed_line(maybe_str);
        } else {
            state.set_trailing_line(maybe_str);
            break;
        }
    }

    let prev_committed = state.committed_offset;
    state.committed_offset = committed;
    let inner_file = reader.into_inner();
    if committed != prev_committed || (committed > 0 && state.header_hash == [0u8; 32]) {
        if prev_committed >= FINGERPRINT_WINDOW_BYTES && committed >= prev_committed {
            let tail_len = usize::try_from(FINGERPRINT_WINDOW_BYTES).unwrap_or(0);
            let tail_start = committed.saturating_sub(FINGERPRINT_WINDOW_BYTES);
            state.tail_hash = sha256_file_slice(inner_file, tail_start, tail_len)?;
        } else {
            let (h, t) = compute_header_and_tail_hashes(inner_file, committed)?;
            state.header_hash = h;
            state.tail_hash = t;
        }
    }
    Ok(total_read)
}

/// Outcome of loading or incrementally updating one transcript file.
pub(crate) struct IncrementalLoadOutput {
    pub(crate) state: Option<Arc<IncrementalFileState>>,
    pub(crate) outcome: AnalyzedFileOutcome,
    pub(crate) used_incremental: bool,
    pub(crate) bytes_read: u64,
}

/// Parse or incrementally update `file` for `[since_ms, until_ms]` without holding any cache lock.
///
/// If `existing` is provided and passes length, `(dev, ino)`, and header+tail SHA-256 checks,
/// only bytes after `committed_offset` are read and parsed. Otherwise falls back cleanly to a
/// full byte-0 parse.
pub(crate) fn load_or_update_transcript_file(
    file: &str,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    existing: Option<Arc<IncrementalFileState>>,
    track_for_incremental: bool,
    keep_state_if_parsed: bool,
) -> IncrementalLoadOutput {
    let path = Path::new(file);
    let mut handle = match File::open(path) {
        Ok(f) => f,
        Err(err) => {
            return IncrementalLoadOutput {
                state: None,
                outcome: AnalyzedFileOutcome::Skipped(make_skipped_entry(file, &err)),
                used_incremental: false,
                bytes_read: 0,
            };
        }
    };
    let meta = match handle.metadata() {
        Ok(m) => m,
        Err(err) => {
            return IncrementalLoadOutput {
                state: None,
                outcome: AnalyzedFileOutcome::Skipped(make_skipped_entry(file, &err)),
                used_incremental: false,
                bytes_read: 0,
            };
        }
    };
    if !meta.is_file() {
        let err = io::Error::other("transcript path is not a regular file");
        return IncrementalLoadOutput {
            state: None,
            outcome: AnalyzedFileOutcome::Skipped(make_skipped_entry(file, &err)),
            used_incremental: false,
            bytes_read: 0,
        };
    }

    let file_len = meta.len();
    let file_id = file_identity(&meta);
    let now = Instant::now();

    // Fast path: reuse verified prefix and read only newly appended tail bytes.
    if let Some(prev_arc) = existing
        && prev_arc.committed_offset > 0
        && prev_arc.file_id == file_id
        && file_len >= prev_arc.committed_offset
        && let Ok(true) = verify_prefix_and_tail(
            &mut handle,
            prev_arc.committed_offset,
            &prev_arc.header_hash,
            &prev_arc.tail_hash,
        )
    {
        let mut prev = Arc::try_unwrap(prev_arc).unwrap_or_else(|arc| (*arc).clone());
        let start = prev.committed_offset;
        match parse_from_offset(&mut handle, start, &mut prev) {
            Ok(bytes_read) => {
                prev.last_touched = now;
                let outcome = prev.analyze_for_window(file, since_ms, until_ms);
                let keep =
                    keep_state_if_parsed && prev.estimated_bytes <= MAX_ENTRY_ESTIMATED_BYTES;
                return IncrementalLoadOutput {
                    state: keep.then(|| Arc::new(prev)),
                    outcome,
                    used_incremental: true,
                    bytes_read,
                };
            }
            Err(err) => {
                return IncrementalLoadOutput {
                    state: None,
                    outcome: AnalyzedFileOutcome::Skipped(make_skipped_entry(file, &err)),
                    used_incremental: false,
                    bytes_read: 0,
                };
            }
        }
    }

    // If this file is not active/tracked and cannot reach `since_ms`, skip without reading it.
    if !track_for_incremental && since_ms.is_some_and(|since| !may_reach_window(path, since)) {
        return IncrementalLoadOutput {
            state: None,
            outcome: AnalyzedFileOutcome::Empty,
            used_incremental: false,
            bytes_read: 0,
        };
    }

    // Full byte-0 parse.
    let mut fresh = IncrementalFileState::empty(file_id, now);
    match parse_from_offset(&mut handle, 0, &mut fresh) {
        Ok(bytes_read) => {
            let outcome = fresh.analyze_for_window(file, since_ms, until_ms);
            let keep = keep_state_if_parsed && fresh.estimated_bytes <= MAX_ENTRY_ESTIMATED_BYTES;
            IncrementalLoadOutput {
                state: keep.then(|| Arc::new(fresh)),
                outcome,
                used_incremental: false,
                bytes_read,
            }
        }
        Err(err) => IncrementalLoadOutput {
            state: None,
            outcome: AnalyzedFileOutcome::Skipped(make_skipped_entry(file, &err)),
            used_incremental: false,
            bytes_read: 0,
        },
    }
}

/// Diagnostic counters for verifying incremental reuse and cross-window parse sharing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncrementalParseStats {
    pub incremental_hits: u64,
    pub full_parses: u64,
    pub bytes_read_incremental: u64,
    pub bytes_read_full: u64,
    pub tick_shared_hits: u64,
}

/// Strictly bounded LRU + idle-evicting cache of active transcript incremental states.
#[derive(Debug, Default)]
pub struct IncrementalTranscriptCache {
    entries: HashMap<PathBuf, Arc<IncrementalFileState>>,
    total_estimated_bytes: usize,
    stats: IncrementalParseStats,
}

impl IncrementalTranscriptCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn stats(&self) -> IncrementalParseStats {
        self.stats
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn should_track(&self, path: &Path, mtime_ns: u128, now_ns: u128) -> bool {
        self.entries.contains_key(path)
            || mtime_ns == 0
            || now_ns.saturating_sub(mtime_ns) <= ACTIVE_FILE_WINDOW_NS
    }

    pub(crate) fn take(&mut self, path: &Path) -> Option<Arc<IncrementalFileState>> {
        let removed = self.entries.remove(path)?;
        self.total_estimated_bytes = self
            .total_estimated_bytes
            .saturating_sub(removed.estimated_bytes);
        Some(removed)
    }

    pub fn remove(&mut self, path: &Path) {
        let _ = self.take(path);
    }

    pub(crate) fn put(&mut self, path: PathBuf, state: Arc<IncrementalFileState>) {
        if state.estimated_bytes > MAX_ENTRY_ESTIMATED_BYTES {
            self.remove(&path);
            return;
        }
        if let Some(old) = self.entries.remove(&path) {
            self.total_estimated_bytes = self
                .total_estimated_bytes
                .saturating_sub(old.estimated_bytes);
        }
        self.total_estimated_bytes = self
            .total_estimated_bytes
            .saturating_add(state.estimated_bytes);
        self.entries.insert(path, state);
        self.enforce_bounds();
    }

    pub(crate) fn record_load(&mut self, used_incremental: bool, bytes_read: u64) {
        if used_incremental {
            self.stats.incremental_hits = self.stats.incremental_hits.saturating_add(1);
            self.stats.bytes_read_incremental =
                self.stats.bytes_read_incremental.saturating_add(bytes_read);
        } else {
            self.stats.full_parses = self.stats.full_parses.saturating_add(1);
            self.stats.bytes_read_full = self.stats.bytes_read_full.saturating_add(bytes_read);
        }
    }

    pub(crate) fn record_tick_shared_hit(&mut self) {
        self.stats.tick_shared_hits = self.stats.tick_shared_hits.saturating_add(1);
    }

    pub fn evict_idle(&mut self) {
        self.evict_idle_after(IDLE_EVICT_AFTER);
    }

    pub(crate) fn evict_idle_after(&mut self, max_idle: Duration) {
        let now = Instant::now();
        self.entries
            .retain(|_, entry| now.saturating_duration_since(entry.last_touched) <= max_idle);
        self.total_estimated_bytes = self.entries.values().map(|e| e.estimated_bytes).sum();
    }

    fn enforce_bounds(&mut self) {
        while self.entries.len() > MAX_INCREMENTAL_FILES
            || self.total_estimated_bytes > MAX_INCREMENTAL_TOTAL_BYTES
        {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_touched)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&victim);
        }
    }
}

/// Ephemeral per-watcher-tick parse cache shared across all cached time windows so an active
/// transcript updated during a tick is read and JSON-parsed once rather than N times.
#[derive(Debug, Default)]
pub(crate) struct TickParsedCache {
    by_file: HashMap<TickFileKey, TickFileEntry>,
    retained_state_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TickFileKey {
    pub(crate) path: PathBuf,
    pub(crate) file_len: u64,
    pub(crate) mtime_ns: u128,
    pub(crate) file_id: (u64, u64),
}

#[derive(Debug)]
struct TickFileEntry {
    /// Timestamp captured immediately before reading disk, preserved so later windows in the same
    /// tick never upgrade an unsettled (`< RACY_WINDOW`) read into a permanently settled entry.
    read_ns: u128,
    state: Option<Arc<IncrementalFileState>>,
    /// Cached full-session analysis when a window already covered every step of `state`.
    full_outcome: Option<AnalyzedFileOutcome>,
    /// Exact window-keyed analysis results `(since_ms, until_ms) -> outcome`.
    by_window: HashMap<(Option<i64>, Option<i64>), AnalyzedFileOutcome>,
}

impl TickParsedCache {
    pub(crate) fn clear(&mut self) {
        self.by_file.clear();
        self.retained_state_bytes = 0;
    }

    pub(crate) fn lookup(
        &mut self,
        key: &TickFileKey,
        file_str: &str,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
    ) -> Option<(AnalyzedFileOutcome, u128)> {
        let entry = self.by_file.get_mut(key)?;
        let read_ns = entry.read_ns;
        if let Some(exact) = entry.by_window.get(&(since_ms, until_ms)) {
            return Some((exact.clone(), read_ns));
        }
        let state = entry.state.as_ref()?;
        if state.window_covers_all_steps(since_ms, until_ms)
            && let Some(full) = &entry.full_outcome
        {
            entry.by_window.insert((since_ms, until_ms), full.clone());
            return Some((full.clone(), read_ns));
        }
        let computed = state.analyze_for_window(file_str, since_ms, until_ms);
        if state.window_covers_all_steps(since_ms, until_ms) && entry.full_outcome.is_none() {
            entry.full_outcome = Some(computed.clone());
        }
        entry
            .by_window
            .insert((since_ms, until_ms), computed.clone());
        Some((computed, read_ns))
    }

    pub(crate) fn insert(
        &mut self,
        key: TickFileKey,
        read_ns: u128,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
        state: Option<Arc<IncrementalFileState>>,
        outcome: AnalyzedFileOutcome,
    ) {
        let covers_all = state
            .as_ref()
            .is_some_and(|st| st.window_covers_all_steps(since_ms, until_ms));
        let entry = self.by_file.entry(key).or_insert_with(|| TickFileEntry {
            read_ns,
            state: None,
            full_outcome: None,
            by_window: HashMap::new(),
        });
        entry.read_ns = entry.read_ns.min(read_ns);
        if entry.state.is_none()
            && let Some(st) = state
            && self.retained_state_bytes.saturating_add(st.estimated_bytes) <= MAX_TICK_STATE_BYTES
        {
            self.retained_state_bytes =
                self.retained_state_bytes.saturating_add(st.estimated_bytes);
            entry.state = Some(st);
        }
        if covers_all && entry.full_outcome.is_none() {
            entry.full_outcome = Some(outcome.clone());
        }
        entry.by_window.insert((since_ms, until_ms), outcome);
    }
}

/// Convenience helper for testing equivalence against `load_single_analyzed_file`.
#[cfg(test)]
pub(crate) fn analyze_via_incremental(
    cache: &mut IncrementalTranscriptCache,
    file: &str,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> (AnalyzedFileOutcome, bool, u64) {
    let path = PathBuf::from(file);
    let existing = cache.take(&path);
    let out = load_or_update_transcript_file(file, since_ms, until_ms, existing, true, true);
    cache.record_load(out.used_incremental, out.bytes_read);
    if let Some(st) = out.state {
        cache.put(path, st);
    }
    (out.outcome, out.used_incremental, out.bytes_read)
}

#[cfg(test)]
mod tests;

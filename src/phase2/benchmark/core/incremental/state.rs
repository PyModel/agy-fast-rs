//! Per-file verified incremental transcript state, bounded memory accounting, and streaming loader.

#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::time::{Instant, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::super::analyze::analyze_session_steps;
use super::super::ledger::{classify_transcript_surface, redact_session_id};
use super::super::session_identity::{IdentityScan, TimeWindow};
use super::super::transcript::{
    AnalyzedFileOutcome, ParsedStepLine, PlannerSlimTracker, StepHeader,
    TRANSCRIPT_READ_BUFFER_BYTES, drain_until_newline_counted, load_single_analyzed_file_counted,
    make_skipped_entry, may_reach_window, parse_transcript_line_with_slim,
};
use super::super::types::{
    MAX_TRANSCRIPT_LINE_BYTES, SessionIdentity, SkippedTranscriptFile, TranscriptMedia,
    TranscriptStep, TranscriptToolCall, parse_time_ms,
};
use super::{FINGERPRINT_WINDOW_BYTES, MAX_ENTRY_ESTIMATED_BYTES, RACY_WINDOW, file_identity};

#[derive(Debug, Clone)]
struct TrailingLineState {
    step: Option<TranscriptStep>,
    valid_step: bool,
    malformed: u64,
    identity: SessionIdentity,
    ts_ms: Option<i64>,
    has_step_without_ts: bool,
    estimated_bytes: usize,
}

/// Verified committed parse state of one active JSONL transcript plus any transient trailing line.
#[derive(Debug, Clone)]
pub(crate) struct IncrementalFileState {
    file_id: (u64, u64),
    file_len: u64,
    mtime_ns: u128,
    /// True when the last parse/verification occurred at least `RACY_WINDOW` after `mtime_ns`
    /// (or when `opts.read_ns` is `None` in unit tests).
    settled: bool,
    committed_offset: u64,
    header_hash: [u8; 32],
    tail_hash: [u8; 32],
    scan: IdentityScan,
    steps: Vec<TranscriptStep>,
    has_valid_step: bool,
    malformed: u64,
    tracker: PlannerSlimTracker,
    min_step_ts_ms: Option<i64>,
    max_step_ts_ms: Option<i64>,
    all_steps_have_ts: bool,
    trailing: Option<TrailingLineState>,
    estimated_bytes: usize,
    budget_exceeded: bool,
    pub(super) last_touched: Instant,
}

fn mtime_ns_from_metadata(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

impl IncrementalFileState {
    fn empty(file_id: (u64, u64), now: Instant) -> Self {
        Self {
            file_id,
            file_len: 0,
            mtime_ns: 0,
            settled: false,
            committed_offset: 0,
            header_hash: [0u8; 32],
            tail_hash: [0u8; 32],
            scan: IdentityScan::default(),
            steps: Vec::new(),
            has_valid_step: false,
            malformed: 0,
            tracker: PlannerSlimTracker::for_multi_window(),
            min_step_ts_ms: None,
            max_step_ts_ms: None,
            all_steps_have_ts: true,
            trailing: None,
            estimated_bytes: 0,
            budget_exceeded: false,
            last_touched: now,
        }
    }

    pub(super) fn effective_estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.scan.estimated_bytes())
            .saturating_add(self.estimated_bytes)
            .saturating_add(self.trailing.as_ref().map_or(0, |t| t.estimated_bytes))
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

    fn push_committed_step(&mut self, step: TranscriptStep, window: TimeWindow) {
        let step_bytes = estimate_step_bytes(&step);
        self.estimated_bytes = self.estimated_bytes.saturating_add(step_bytes);
        if !self.budget_exceeded && self.effective_estimated_bytes() > MAX_ENTRY_ESTIMATED_BYTES {
            self.budget_exceeded = true;
            if !window.is_unbounded() {
                self.steps
                    .retain(|s| window.contains(s.created_at.as_deref()));
            }
        }
        if !self.budget_exceeded || window.contains(step.created_at.as_deref()) {
            self.steps.push(step);
        }
    }

    fn apply_committed_line(&mut self, maybe_line: Option<&str>, window: TimeWindow) {
        let Some(line) = maybe_line else {
            self.scan.observe_unparsed_line();
            self.malformed = self.malformed.saturating_add(1);
            return;
        };
        if self.budget_exceeded
            && self.has_valid_step
            && !window.is_unbounded()
            && let Ok(header) = serde_json::from_str::<StepHeader<'_>>(line)
            && !IdentityScan::is_relevant(header.step_type.as_deref())
            && !window.contains(header.created_at.as_deref())
        {
            return;
        }
        match parse_transcript_line_with_slim(line, self.has_valid_step, &mut self.tracker) {
            ParsedStepLine::SlimGeneric(step) => {
                self.observe_step_timestamp(&step);
                self.push_committed_step(*step, window);
            }
            ParsedStepLine::Full(step) => {
                self.has_valid_step = true;
                self.scan.observe(&step);
                self.tracker.observe(&step);
                self.observe_step_timestamp(&step);
                self.push_committed_step(*step, window);
            }
            ParsedStepLine::Malformed => {
                self.scan.observe_unparsed_line();
                self.malformed = self.malformed.saturating_add(1);
            }
            ParsedStepLine::Empty => {}
        }
    }

    fn set_trailing_line(&mut self, maybe_line: Option<&str>, window: TimeWindow) {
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
                estimated_bytes: 0,
            });
            return;
        };
        let mut tracker = self.tracker.clone();
        match parse_transcript_line_with_slim(line, self.has_valid_step, &mut tracker) {
            ParsedStepLine::SlimGeneric(step) => {
                self.store_trailing_step(*step, &scan, window);
            }
            ParsedStepLine::Full(step) => {
                scan.observe(&step);
                self.store_trailing_step(*step, &scan, window);
            }
            ParsedStepLine::Malformed => {
                scan.observe_unparsed_line();
                self.trailing = Some(TrailingLineState {
                    step: None,
                    valid_step: false,
                    malformed: 1,
                    identity: scan.finish(),
                    ts_ms: None,
                    has_step_without_ts: false,
                    estimated_bytes: 0,
                });
            }
            ParsedStepLine::Empty => {
                self.trailing = None;
            }
        }
    }

    fn store_trailing_step(
        &mut self,
        step: TranscriptStep,
        scan: &IdentityScan,
        window: TimeWindow,
    ) {
        let ts_ms = parse_time_ms(step.created_at.as_deref());
        let step_bytes = estimate_step_bytes(&step);
        let projected_bytes = std::mem::size_of::<Self>()
            .saturating_add(self.scan.estimated_bytes())
            .saturating_add(self.estimated_bytes)
            .saturating_add(step_bytes);
        if projected_bytes > MAX_ENTRY_ESTIMATED_BYTES {
            self.budget_exceeded = true;
        }
        let keep_step = !self.budget_exceeded || window.contains(step.created_at.as_deref());
        self.trailing = Some(TrailingLineState {
            has_step_without_ts: ts_ms.is_none(),
            ts_ms,
            step: keep_step.then_some(step),
            valid_step: true,
            malformed: 0,
            identity: scan.finish(),
            estimated_bytes: step_bytes,
        });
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
        let step_refs: Vec<&TranscriptStep> = self
            .steps
            .iter()
            .chain(trailing_step)
            .filter(|s| window.contains(s.created_at.as_deref()))
            .collect();
        if !step_refs
            .iter()
            .any(|s| s.step_type.as_deref() == Some("PLANNER_RESPONSE"))
        {
            return AnalyzedFileOutcome::Empty;
        }

        let identity = self.effective_identity();
        let path = Path::new(file);
        let surface = classify_transcript_surface(path);
        let session_id = redact_session_id(path);
        AnalyzedFileOutcome::Session(Box::new(analyze_session_steps(
            &step_refs,
            &identity,
            &surface,
            &session_id,
        )))
    }
}

/// Iterative, depth-unbounded byte estimator for JSON values that short-circuits past the single-entry
/// retention cap so deeply nested payloads can neither blow the stack nor undercount retained heap.
fn estimate_json_value_bytes(val: Option<&Value>) -> usize {
    let Some(root) = val else {
        return 0;
    };
    let cap = MAX_ENTRY_ESTIMATED_BYTES.saturating_add(1);
    let mut total = 0usize;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node {
            Value::String(s) => {
                total = total.saturating_add(s.len());
            }
            Value::Array(arr) => {
                total = total.saturating_add(arr.len().saturating_mul(24));
                stack.extend(arr.iter());
            }
            Value::Object(map) => {
                total = total.saturating_add(map.len().saturating_mul(32));
                for (k, v) in map {
                    total = total.saturating_add(k.len());
                    stack.push(v);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
        if total >= cap {
            return cap;
        }
    }
    total
}

fn estimate_opt_string_bytes(opt: Option<&String>) -> usize {
    opt.map_or(0, String::len)
}

fn estimate_tool_call_bytes(call: &TranscriptToolCall) -> usize {
    std::mem::size_of::<TranscriptToolCall>()
        .saturating_add(estimate_json_value_bytes(call.id.as_ref()))
        .saturating_add(estimate_json_value_bytes(call.call_id.as_ref()))
        .saturating_add(estimate_json_value_bytes(call.tool_call_id.as_ref()))
        .saturating_add(estimate_opt_string_bytes(call.name.as_ref()))
        .saturating_add(estimate_json_value_bytes(call.args.as_ref()))
        .saturating_add(estimate_json_value_bytes(call.arguments.as_ref()))
}

fn estimate_media_bytes(media: &TranscriptMedia) -> usize {
    std::mem::size_of::<TranscriptMedia>()
        .saturating_add(estimate_opt_string_bytes(media.mime_type.as_ref()))
        .saturating_add(estimate_opt_string_bytes(media.uri.as_ref()))
}

fn estimate_step_bytes(step: &TranscriptStep) -> usize {
    let calls_bytes = step.tool_calls.as_ref().map_or(0, |calls| {
        calls.iter().fold(0usize, |acc, c| {
            acc.saturating_add(estimate_tool_call_bytes(c))
        })
    });
    let media_bytes = step.media.as_ref().map_or(0, |items| {
        items
            .iter()
            .fold(0usize, |acc, m| acc.saturating_add(estimate_media_bytes(m)))
    });
    std::mem::size_of::<TranscriptStep>()
        .saturating_add(estimate_json_value_bytes(step.step_index.as_ref()))
        .saturating_add(estimate_json_value_bytes(step.id.as_ref()))
        .saturating_add(estimate_json_value_bytes(step.call_id.as_ref()))
        .saturating_add(estimate_json_value_bytes(step.tool_call_id.as_ref()))
        .saturating_add(estimate_opt_string_bytes(step.source.as_ref()))
        .saturating_add(estimate_opt_string_bytes(step.step_type.as_ref()))
        .saturating_add(estimate_opt_string_bytes(step.status.as_ref()))
        .saturating_add(estimate_json_value_bytes(step.error.as_ref()))
        .saturating_add(estimate_opt_string_bytes(step.created_at.as_ref()))
        .saturating_add(estimate_opt_string_bytes(step.model.as_ref()))
        .saturating_add(estimate_json_value_bytes(step.input_tokens.as_ref()))
        .saturating_add(estimate_json_value_bytes(step.cache_read_tokens.as_ref()))
        .saturating_add(estimate_json_value_bytes(step.output_tokens.as_ref()))
        .saturating_add(estimate_json_value_bytes(step.thinking.as_ref()))
        .saturating_add(estimate_json_value_bytes(step.response.as_ref()))
        .saturating_add(estimate_json_value_bytes(step.content.as_ref()))
        .saturating_add(calls_bytes)
        .saturating_add(media_bytes)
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

/// Read lines from `start_offset` to EOF, updating `state` in place and returning bytes read.
fn parse_from_offset(
    file: &mut File,
    start_offset: u64,
    state: &mut IncrementalFileState,
    window: TimeWindow,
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
                state.apply_committed_line(None, window);
            } else {
                state.set_trailing_line(None, window);
                break;
            }
            continue;
        }

        let complete_line = buf.ends_with(b"\n");
        let maybe_str = std::str::from_utf8(&buf).ok();
        if complete_line {
            committed = committed.saturating_add(chunk_u64);
            state.apply_committed_line(maybe_str, window);
        } else {
            state.set_trailing_line(maybe_str, window);
            break;
        }
    }

    let prev_committed = state.committed_offset;
    state.committed_offset = committed;
    let inner_file = reader.into_inner();
    if !state.budget_exceeded
        && (committed != prev_committed || (committed > 0 && state.header_hash == [0u8; 32]))
    {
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

/// Options controlling one [`load_or_update_transcript_file`] call.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct IncrementalLoadOptions {
    pub(crate) since_ms: Option<i64>,
    pub(crate) until_ms: Option<i64>,
    pub(crate) track_for_incremental: bool,
    pub(crate) keep_state_if_parsed: bool,
    /// Wall-clock timestamp captured immediately before reading disk (`None` in direct unit tests
    /// that do not simulate the `RACY_WINDOW` settle check).
    pub(crate) read_ns: Option<u128>,
}

/// Outcome of loading or incrementally updating one transcript file.
pub(crate) struct IncrementalLoadOutput {
    pub(crate) state: Option<Arc<IncrementalFileState>>,
    pub(crate) outcome: AnalyzedFileOutcome,
    pub(crate) used_incremental: bool,
    pub(crate) bytes_read: u64,
    pub(crate) settled: bool,
}

fn finish_loaded_state(
    file: &str,
    opts: IncrementalLoadOptions,
    state: IncrementalFileState,
    used_incremental: bool,
    bytes_read: u64,
) -> IncrementalLoadOutput {
    let settled = state.settled;
    let outcome = state.analyze_for_window(file, opts.since_ms, opts.until_ms);
    let keep = opts.keep_state_if_parsed
        && !state.budget_exceeded
        && state.effective_estimated_bytes() <= MAX_ENTRY_ESTIMATED_BYTES;
    IncrementalLoadOutput {
        state: keep.then(|| Arc::new(state)),
        outcome,
        used_incremental,
        bytes_read,
        settled,
    }
}

/// Parse or incrementally update `file` for `[opts.since_ms, opts.until_ms]` without holding any
/// cache lock.
///
/// If `existing` is provided, was read after `RACY_WINDOW` (`settled == true`), and passes
/// monotonic length, same-size `mtime`, `(dev, ino)`, and 8 KiB header+tail SHA-256 checks, only
/// bytes after `committed_offset` are read and parsed. Otherwise falls back cleanly to a full
/// byte-0 parse — using the bounded windowed reader directly when state retention is not requested
/// so historical scans never retain out-of-window payloads.
pub(crate) fn load_or_update_transcript_file(
    file: &str,
    existing: Option<Arc<IncrementalFileState>>,
    opts: IncrementalLoadOptions,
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
                settled: false,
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
                settled: false,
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
            settled: false,
        };
    }

    let file_len = meta.len();
    let mtime_ns = mtime_ns_from_metadata(&meta);
    let read_settled = opts.read_ns.is_none_or(|read_ns| {
        mtime_ns > 0
            && read_ns
                .checked_sub(mtime_ns)
                .is_some_and(|age| age >= RACY_WINDOW.as_nanos())
    });
    let file_id = file_identity(&meta);
    let now = Instant::now();
    let window = TimeWindow {
        since_ms: opts.since_ms,
        until_ms: opts.until_ms,
    };

    // Fast path: reuse verified settled prefix and read only newly appended tail bytes.
    // Unsettled prior reads (`< RACY_WINDOW` after mtime), any shrink below the last observed
    // length, or any same-length mtime change fail closed to a full byte-0 parse.
    if let Some(prev_arc) = existing
        && prev_arc.settled
        && prev_arc.committed_offset > 0
        && prev_arc.file_id == file_id
        && file_len >= prev_arc.file_len
        && file_len >= prev_arc.committed_offset
        && (file_len > prev_arc.file_len || (mtime_ns > 0 && prev_arc.mtime_ns == mtime_ns))
        && let Ok(true) = verify_prefix_and_tail(
            &mut handle,
            prev_arc.committed_offset,
            &prev_arc.header_hash,
            &prev_arc.tail_hash,
        )
    {
        let mut prev = Arc::try_unwrap(prev_arc).unwrap_or_else(|arc| (*arc).clone());
        let start = prev.committed_offset;
        return match parse_from_offset(&mut handle, start, &mut prev, window) {
            Ok(bytes_read) => {
                prev.file_len = start.saturating_add(bytes_read);
                prev.mtime_ns = mtime_ns;
                prev.settled = read_settled;
                prev.last_touched = now;
                finish_loaded_state(file, opts, prev, true, bytes_read)
            }
            Err(err) => IncrementalLoadOutput {
                state: None,
                outcome: AnalyzedFileOutcome::Skipped(make_skipped_entry(file, &err)),
                used_incremental: false,
                bytes_read: 0,
                settled: false,
            },
        };
    }

    // Cold non-retained files bypass IncrementalFileState entirely so bounded windows skip
    // out-of-window payloads and avoid computing header/tail SHA-256 hashes.
    if !opts.keep_state_if_parsed {
        drop(handle);
        let (outcome, bytes_read) =
            load_single_analyzed_file_counted(file, opts.since_ms, opts.until_ms);
        return IncrementalLoadOutput {
            state: None,
            outcome,
            used_incremental: false,
            bytes_read,
            settled: read_settled,
        };
    }

    // If this file is not active/tracked and cannot reach `since_ms`, skip without reading it.
    if !opts.track_for_incremental
        && opts
            .since_ms
            .is_some_and(|since| !may_reach_window(path, since))
    {
        return IncrementalLoadOutput {
            state: None,
            outcome: AnalyzedFileOutcome::Empty,
            used_incremental: false,
            bytes_read: 0,
            settled: read_settled,
        };
    }

    // Full byte-0 parse for an active or tick-shared transcript (sheds out-of-window steps
    // mid-stream if estimated memory ever crosses `MAX_ENTRY_ESTIMATED_BYTES`).
    let mut fresh = IncrementalFileState::empty(file_id, now);
    match parse_from_offset(&mut handle, 0, &mut fresh, window) {
        Ok(bytes_read) => {
            fresh.file_len = bytes_read;
            fresh.mtime_ns = mtime_ns;
            fresh.settled = read_settled;
            finish_loaded_state(file, opts, fresh, false, bytes_read)
        }
        Err(err) => IncrementalLoadOutput {
            state: None,
            outcome: AnalyzedFileOutcome::Skipped(make_skipped_entry(file, &err)),
            used_incremental: false,
            bytes_read: 0,
            settled: false,
        },
    }
}

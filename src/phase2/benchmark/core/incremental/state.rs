//! Per-file verified incremental transcript state, bounded memory accounting, and streaming loader.

#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::super::analyze::analyze_session_steps;
use super::super::ledger::{classify_transcript_surface, redact_session_id};
use super::super::session_identity::{IdentityScan, TimeWindow};
use super::super::transcript::{
    AnalyzedFileOutcome, AnalyzedFileWithSpan, TRANSCRIPT_READ_BUFFER_BYTES,
    drain_until_newline_counted, load_single_analyzed_file_with_span_from_handle,
    make_skipped_entry, may_reach_window_handle,
};
use super::super::transcript_slim::{
    ParsedStepLine, PlannerSlimTracker, StepHeader, parse_transcript_line_with_slim,
};
use super::super::types::{
    MAX_TRANSCRIPT_LINE_BYTES, SessionIdentity, SkippedTranscriptFile, TranscriptMedia,
    TranscriptStep, TranscriptToolCall, parse_time_ms,
};
use super::{
    FINGERPRINT_WINDOW_BYTES, MAX_ENTRY_ESTIMATED_BYTES, RACY_WINDOW, age_at_least_ns,
    file_identity, system_time_to_epoch_ns,
};

#[derive(Debug, Clone)]
struct TrailingLineState {
    step: Option<TranscriptStep>,
    valid_step: bool,
    step_ts_ms: Option<i64>,
    dropped_for_window: bool,
    malformed: u64,
    identity: SessionIdentity,
    estimated_bytes: usize,
}

/// Verified committed parse state of one active JSONL transcript plus any transient trailing line.
#[derive(Debug, Clone)]
pub(crate) struct IncrementalFileState {
    file_id: (u64, u64),
    file_len: u64,
    mtime_ns: Option<i128>,
    /// True when the last parse/verification occurred at least `RACY_WINDOW` after `mtime_ns`
    /// (or when `opts.read_ns` is `None` in unit tests) and the file size was stable during read.
    settled: bool,
    committed_offset: u64,
    header_hash: [u8; 32],
    tail_hash: [u8; 32],
    scan: IdentityScan,
    steps: Vec<TranscriptStep>,
    has_valid_step: bool,
    all_committed_dated: bool,
    committed_min_ts_ms: Option<i64>,
    committed_max_ts_ms: Option<i64>,
    dropped_any_step: bool,
    malformed: u64,
    tracker: PlannerSlimTracker,
    trailing: Option<TrailingLineState>,
    estimated_bytes: usize,
    budget_exceeded: bool,
}

impl IncrementalFileState {
    fn empty(file_id: (u64, u64)) -> Self {
        Self {
            file_id,
            file_len: 0,
            mtime_ns: None,
            settled: false,
            committed_offset: 0,
            header_hash: [0u8; 32],
            tail_hash: [0u8; 32],
            scan: IdentityScan::default(),
            steps: Vec::new(),
            has_valid_step: false,
            all_committed_dated: true,
            committed_min_ts_ms: None,
            committed_max_ts_ms: None,
            dropped_any_step: false,
            malformed: 0,
            tracker: PlannerSlimTracker::for_multi_window(),
            trailing: None,
            estimated_bytes: 0,
            budget_exceeded: false,
        }
    }

    pub(crate) const fn is_settled(&self) -> bool {
        self.settled
    }

    pub(crate) fn has_dropped_steps(&self) -> bool {
        self.dropped_any_step || self.trailing.as_ref().is_some_and(|t| t.dropped_for_window)
    }

    #[cfg(test)]
    pub(crate) fn steps_buf_ptr_and_spare(&self) -> (usize, bool) {
        (
            self.steps.as_ptr() as usize,
            self.steps.capacity() > self.steps.len(),
        )
    }

    pub(crate) fn matches_meta(
        &self,
        file_len: u64,
        mtime_ns: Option<i128>,
        file_id: (u64, u64),
    ) -> bool {
        self.file_len == file_len && self.mtime_ns == mtime_ns && self.file_id == file_id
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

    fn observe_committed_ts(&mut self, raw: Option<&str>) {
        if let Some(ms) = parse_time_ms(raw) {
            self.committed_min_ts_ms = Some(self.committed_min_ts_ms.map_or(ms, |cur| cur.min(ms)));
            self.committed_max_ts_ms = Some(self.committed_max_ts_ms.map_or(ms, |cur| cur.max(ms)));
        } else {
            self.all_committed_dated = false;
        }
    }

    fn effective_file_span_ms(&self) -> Option<(i64, i64)> {
        if !self.all_committed_dated {
            return None;
        }
        let mut min_ts = self.committed_min_ts_ms;
        let mut max_ts = self.committed_max_ts_ms;
        if let Some(t) = &self.trailing
            && t.valid_step
        {
            let ms = t.step_ts_ms?;
            min_ts = Some(min_ts.map_or(ms, |cur| cur.min(ms)));
            max_ts = Some(max_ts.map_or(ms, |cur| cur.max(ms)));
        }
        min_ts.zip(max_ts)
    }

    fn push_committed_step(&mut self, step: TranscriptStep, window: TimeWindow) {
        self.observe_committed_ts(step.created_at.as_deref());
        let step_bytes = estimate_step_bytes(&step);
        self.estimated_bytes = self.estimated_bytes.saturating_add(step_bytes);
        if !self.budget_exceeded && self.effective_estimated_bytes() > MAX_ENTRY_ESTIMATED_BYTES {
            self.budget_exceeded = true;
            if !window.is_unbounded() {
                let before = self.steps.len();
                self.steps
                    .retain(|s| window.contains(s.created_at.as_deref()));
                if self.steps.len() < before {
                    self.dropped_any_step = true;
                }
            }
        }
        if !self.budget_exceeded || window.contains(step.created_at.as_deref()) {
            self.steps.push(step);
        } else {
            self.dropped_any_step = true;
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
            self.observe_committed_ts(header.created_at.as_deref());
            self.dropped_any_step = true;
            return;
        }
        match parse_transcript_line_with_slim(line, self.has_valid_step, &mut self.tracker) {
            ParsedStepLine::SlimGeneric(step) => {
                self.push_committed_step(*step, window);
            }
            ParsedStepLine::Full(step) => {
                self.has_valid_step = true;
                self.scan.observe(&step);
                self.tracker.observe(&step);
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
            let identity = scan.finish();
            let id_bytes = identity.startup_model.as_ref().map_or(0, String::len);
            self.trailing = Some(TrailingLineState {
                step: None,
                valid_step: false,
                step_ts_ms: None,
                dropped_for_window: false,
                malformed: 1,
                identity,
                estimated_bytes: id_bytes,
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
                let identity = scan.finish();
                let id_bytes = identity.startup_model.as_ref().map_or(0, String::len);
                self.trailing = Some(TrailingLineState {
                    step: None,
                    valid_step: false,
                    step_ts_ms: None,
                    dropped_for_window: false,
                    malformed: 1,
                    identity,
                    estimated_bytes: id_bytes,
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
        let identity = scan.finish();
        let id_bytes = identity.startup_model.as_ref().map_or(0, String::len);
        let trailing_bytes = estimate_step_bytes(&step).saturating_add(id_bytes);
        let projected_bytes = std::mem::size_of::<Self>()
            .saturating_add(self.scan.estimated_bytes())
            .saturating_add(self.estimated_bytes)
            .saturating_add(trailing_bytes);
        if projected_bytes > MAX_ENTRY_ESTIMATED_BYTES {
            self.budget_exceeded = true;
        }
        let step_ts_ms = parse_time_ms(step.created_at.as_deref());
        let in_window = window.contains(step.created_at.as_deref());
        let keep_step = !self.budget_exceeded || in_window;
        self.trailing = Some(TrailingLineState {
            step: keep_step.then_some(step),
            valid_step: true,
            step_ts_ms,
            dropped_for_window: !keep_step,
            malformed: 0,
            identity,
            estimated_bytes: trailing_bytes,
        });
    }

    pub(crate) fn analyze_for_window_with_span(
        &self,
        file: &str,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
    ) -> AnalyzedFileWithSpan {
        let has_valid = self.effective_has_valid_step();
        let malformed = self.effective_malformed();
        if !has_valid && malformed > 0 {
            let suffix = if malformed == 1 { "" } else { "s" };
            return AnalyzedFileWithSpan {
                outcome: AnalyzedFileOutcome::Skipped(SkippedTranscriptFile {
                    path: file.to_owned(),
                    reason: format!(
                        "corrupted JSONL (0 valid steps, {malformed} malformed line{suffix})"
                    ),
                    code: None,
                }),
                file_span_ms: None,
                kept_min_ts_ms: None,
                covers_whole_file: false,
                fast_skipped_before_since: false,
            };
        }

        let window = TimeWindow { since_ms, until_ms };
        let trailing_step = self.trailing.as_ref().and_then(|t| t.step.as_ref());
        let mut dropped_any_in_window =
            self.dropped_any_step || self.trailing.as_ref().is_some_and(|t| t.dropped_for_window);
        let mut step_refs = Vec::new();
        let mut kept_min_ts_ms: Option<i64> = None;
        let mut all_kept_dated = true;
        for step in self.steps.iter().chain(trailing_step) {
            if window.contains(step.created_at.as_deref()) {
                if !window.is_unbounded() {
                    if let Some(ms) = parse_time_ms(step.created_at.as_deref()) {
                        kept_min_ts_ms = Some(kept_min_ts_ms.map_or(ms, |cur| cur.min(ms)));
                    } else {
                        all_kept_dated = false;
                    }
                }
                step_refs.push(step);
            } else {
                dropped_any_in_window = true;
            }
        }
        let file_span_ms = self.effective_file_span_ms();
        let covers_whole_file = !dropped_any_in_window;

        if !step_refs
            .iter()
            .any(|s| s.step_type.as_deref() == Some("PLANNER_RESPONSE"))
        {
            return AnalyzedFileWithSpan {
                outcome: AnalyzedFileOutcome::Empty,
                file_span_ms,
                kept_min_ts_ms: None,
                covers_whole_file,
                fast_skipped_before_since: false,
            };
        }

        let identity = self.effective_identity();
        let path = Path::new(file);
        let surface = classify_transcript_surface(path);
        let session_id = redact_session_id(path);
        AnalyzedFileWithSpan {
            outcome: AnalyzedFileOutcome::Session(Box::new(analyze_session_steps(
                &step_refs,
                &identity,
                &surface,
                &session_id,
            ))),
            file_span_ms,
            kept_min_ts_ms: if window.is_unbounded() || !all_kept_dated {
                None
            } else {
                kept_min_ts_ms
            },
            covers_whole_file,
            fast_skipped_before_since: false,
        }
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

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn read_file_slice(file: &mut File, start: u64, len: usize) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

fn sha256_file_slice(file: &mut File, start: u64, len: usize) -> io::Result<[u8; 32]> {
    let buf = read_file_slice(file, start, len)?;
    Ok(sha256_bytes(&buf))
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

/// Verified prefix/tail slices read from disk so `parse_from_offset` can extend the 8 KiB
/// fingerprint hashes in memory without re-seeking and re-reading the same bytes.
struct VerifiedPrefixSlices {
    head: Vec<u8>,
    tail: Option<Vec<u8>>,
}

fn verify_prefix_and_tail(
    file: &mut File,
    offset: u64,
    expected_header: &[u8; 32],
    expected_tail: &[u8; 32],
) -> io::Result<Option<VerifiedPrefixSlices>> {
    if offset == 0 {
        return Ok(Some(VerifiedPrefixSlices {
            head: Vec::new(),
            tail: None,
        }));
    }
    let head_len = usize::try_from(offset.min(FINGERPRINT_WINDOW_BYTES)).unwrap_or(0);
    let head = read_file_slice(file, 0, head_len)?;
    if &sha256_bytes(&head) != expected_header {
        return Ok(None);
    }
    if offset <= FINGERPRINT_WINDOW_BYTES {
        return Ok(Some(VerifiedPrefixSlices { head, tail: None }));
    }
    let tail_len = usize::try_from(FINGERPRINT_WINDOW_BYTES).unwrap_or(0);
    let tail_start = offset.saturating_sub(FINGERPRINT_WINDOW_BYTES);
    let tail = read_file_slice(file, tail_start, tail_len)?;
    if &sha256_bytes(&tail) != expected_tail {
        return Ok(None);
    }
    Ok(Some(VerifiedPrefixSlices {
        head,
        tail: Some(tail),
    }))
}

/// Tracks the first `FINGERPRINT_WINDOW_BYTES` (header) and last `FINGERPRINT_WINDOW_BYTES` (tail)
/// of committed bytes streamed by `parse_from_offset`, eliminating post-parse seek+read passes.
struct FingerprintTracker {
    window_len: usize,
    track_header: bool,
    header_hasher: Sha256,
    header_len: usize,
    tail_buf: Vec<u8>,
    tail_start: usize,
    tail_full: bool,
    invalidated: bool,
}

impl FingerprintTracker {
    fn new(track_header: bool, seed_head: Option<&[u8]>, seed_tail: Option<&[u8]>) -> Self {
        let window_len = usize::try_from(FINGERPRINT_WINDOW_BYTES).unwrap_or(8 * 1024);
        let mut header_hasher = Sha256::new();
        let mut header_len = 0usize;
        if track_header && let Some(head) = seed_head {
            let take = head.len().min(window_len);
            header_hasher.update(&head[..take]);
            header_len = take;
        }
        let mut tracker = Self {
            window_len,
            track_header,
            header_hasher,
            header_len,
            tail_buf: Vec::with_capacity(window_len),
            tail_start: 0,
            tail_full: false,
            invalidated: false,
        };
        if let Some(tail) = seed_tail {
            tracker.push_tail(tail);
        }
        tracker
    }

    fn push_tail(&mut self, bytes: &[u8]) {
        if bytes.is_empty() || self.window_len == 0 {
            return;
        }
        let win = self.window_len;
        if bytes.len() >= win {
            self.tail_buf.clear();
            self.tail_buf.extend_from_slice(&bytes[bytes.len() - win..]);
            self.tail_start = 0;
            self.tail_full = true;
            return;
        }
        if !self.tail_full {
            let space = win - self.tail_buf.len();
            if bytes.len() <= space {
                self.tail_buf.extend_from_slice(bytes);
                if self.tail_buf.len() == win {
                    self.tail_full = true;
                }
            } else {
                self.tail_buf.extend_from_slice(&bytes[..space]);
                self.tail_full = true;
                let rem = &bytes[space..];
                self.tail_buf[..rem.len()].copy_from_slice(rem);
                self.tail_start = rem.len();
            }
            return;
        }
        let first = (win - self.tail_start).min(bytes.len());
        self.tail_buf[self.tail_start..self.tail_start + first].copy_from_slice(&bytes[..first]);
        let rest = bytes.len() - first;
        if rest > 0 {
            self.tail_buf[..rest].copy_from_slice(&bytes[first..]);
            self.tail_start = rest;
        } else {
            self.tail_start = (self.tail_start + first) % win;
        }
    }

    fn observe(&mut self, bytes: &[u8]) {
        if self.invalidated {
            return;
        }
        if self.track_header && self.header_len < self.window_len {
            let take = (self.window_len - self.header_len).min(bytes.len());
            self.header_hasher.update(&bytes[..take]);
            self.header_len += take;
        }
        self.push_tail(bytes);
    }

    fn finish(self) -> (Option<[u8; 32]>, [u8; 32]) {
        let header = self.track_header.then(|| {
            let mut out = [0u8; 32];
            out.copy_from_slice(&self.header_hasher.finalize());
            out
        });
        let mut th = Sha256::new();
        if self.tail_full {
            th.update(&self.tail_buf[self.tail_start..]);
            th.update(&self.tail_buf[..self.tail_start]);
        } else {
            th.update(&self.tail_buf);
        }
        let mut tail = [0u8; 32];
        tail.copy_from_slice(&th.finalize());
        (header, tail)
    }
}

/// Read lines from `start_offset` to EOF, updating `state` in place and returning bytes read.
fn parse_from_offset(
    file: &mut File,
    start_offset: u64,
    state: &mut IncrementalFileState,
    window: TimeWindow,
    prefix: Option<&VerifiedPrefixSlices>,
) -> io::Result<u64> {
    file.seek(SeekFrom::Start(start_offset))?;
    let mut reader = BufReader::with_capacity(TRANSCRIPT_READ_BUFFER_BYTES, file);
    let mut buf = Vec::new();
    let max_read = u64::try_from(MAX_TRANSCRIPT_LINE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let mut total_read = 0u64;
    let mut committed = start_offset;
    state.trailing = None;

    let prev_committed = state.committed_offset;
    let track_header = prev_committed < FINGERPRINT_WINDOW_BYTES || state.header_hash == [0u8; 32];
    let (seed_head, seed_tail) = match prefix {
        Some(p) => (
            Some(p.head.as_slice()),
            Some(p.tail.as_deref().unwrap_or(p.head.as_slice())),
        ),
        None => (None, None),
    };
    let mut fp = FingerprintTracker::new(track_header, seed_head, seed_tail);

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
                fp.invalidated = true;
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
            if !state.budget_exceeded {
                fp.observe(&buf);
            }
            state.apply_committed_line(maybe_str, window);
        } else {
            state.set_trailing_line(maybe_str, window);
            break;
        }
    }

    state.committed_offset = committed;
    let inner_file = reader.into_inner();
    if !state.budget_exceeded
        && (committed != prev_committed || (committed > 0 && state.header_hash == [0u8; 32]))
    {
        if !fp.invalidated && (start_offset == 0 || prefix.is_some()) {
            let (maybe_head, tail) = fp.finish();
            if let Some(head) = maybe_head {
                state.header_hash = head;
            }
            state.tail_hash = tail;
        } else if prev_committed >= FINGERPRINT_WINDOW_BYTES && committed >= prev_committed {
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
    pub(crate) keep_state_if_parsed: bool,
    /// Wall-clock timestamp captured immediately before reading disk (`None` in direct unit tests
    /// that do not simulate the `RACY_WINDOW` settle check).
    pub(crate) read_ns: Option<u128>,
}

/// Outcome of loading or incrementally updating one transcript file, bound to the exact
/// opened-handle metadata `(file_len, mtime_ns, file_id)` that was read.
pub(crate) struct IncrementalLoadOutput {
    pub(crate) state: Option<Arc<IncrementalFileState>>,
    pub(crate) analyzed: AnalyzedFileWithSpan,
    pub(crate) file_len: u64,
    pub(crate) mtime_ns: Option<i128>,
    pub(crate) file_id: (u64, u64),
    pub(crate) used_incremental: bool,
    pub(crate) bytes_read: u64,
    pub(crate) settled: bool,
}

fn skipped_output(file: &str, err: &io::Error) -> IncrementalLoadOutput {
    IncrementalLoadOutput {
        state: None,
        analyzed: AnalyzedFileWithSpan {
            outcome: AnalyzedFileOutcome::Skipped(make_skipped_entry(file, err)),
            file_span_ms: None,
            kept_min_ts_ms: None,
            covers_whole_file: false,
            fast_skipped_before_since: false,
        },
        file_len: 0,
        mtime_ns: None,
        file_id: (0, 0),
        used_incremental: false,
        bytes_read: 0,
        settled: false,
    }
}

fn finish_loaded_state(
    file: &str,
    opts: IncrementalLoadOptions,
    state: IncrementalFileState,
    used_incremental: bool,
    bytes_read: u64,
) -> IncrementalLoadOutput {
    let settled = state.settled;
    let file_len = state.file_len;
    let mtime_ns = state.mtime_ns;
    let file_id = state.file_id;
    let analyzed = state.analyze_for_window_with_span(file, opts.since_ms, opts.until_ms);
    let keep = opts.keep_state_if_parsed
        && !state.budget_exceeded
        && state.effective_estimated_bytes() <= MAX_ENTRY_ESTIMATED_BYTES;
    IncrementalLoadOutput {
        state: keep.then(|| Arc::new(state)),
        analyzed,
        file_len,
        mtime_ns,
        file_id,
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
        Err(err) => return skipped_output(file, &err),
    };
    let meta = match handle.metadata() {
        Ok(m) => m,
        Err(err) => return skipped_output(file, &err),
    };
    if !meta.is_file() {
        let err = io::Error::other("transcript path is not a regular file");
        return skipped_output(file, &err);
    }

    let file_len = meta.len();
    let mtime_ns = meta.modified().ok().map(system_time_to_epoch_ns);
    let read_settled = opts
        .read_ns
        .is_none_or(|read_ns| age_at_least_ns(read_ns, mtime_ns, RACY_WINDOW));
    let file_id = file_identity(&meta);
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
        && (file_len > prev_arc.file_len || (mtime_ns.is_some() && prev_arc.mtime_ns == mtime_ns))
        && let Ok(Some(verified_prefix)) = verify_prefix_and_tail(
            &mut handle,
            prev_arc.committed_offset,
            &prev_arc.header_hash,
            &prev_arc.tail_hash,
        )
    {
        let mut prev = Arc::try_unwrap(prev_arc).unwrap_or_else(|arc| (*arc).clone());
        let start = prev.committed_offset;
        return match parse_from_offset(
            &mut handle,
            start,
            &mut prev,
            window,
            Some(&verified_prefix),
        ) {
            Ok(bytes_read) => {
                let actual_len = start.saturating_add(bytes_read);
                prev.file_len = actual_len;
                prev.mtime_ns = mtime_ns;
                prev.settled = read_settled && actual_len == file_len;
                finish_loaded_state(file, opts, prev, true, bytes_read)
            }
            Err(err) => skipped_output(file, &err),
        };
    }

    // Cold non-retained files reuse the verified handle directly in the bounded windowed reader
    // so historical scans neither reopen the path (avoiding TOCTOU) nor retain out-of-window
    // payloads or compute header/tail SHA-256 hashes.
    if !opts.keep_state_if_parsed {
        let (analyzed, bytes_read) = load_single_analyzed_file_with_span_from_handle(
            handle,
            &meta,
            file,
            opts.since_ms,
            opts.until_ms,
        );
        let actual_len = if analyzed.fast_skipped_before_since {
            file_len
        } else {
            bytes_read
        };
        let settled =
            read_settled && (analyzed.fast_skipped_before_since || bytes_read == file_len);
        return IncrementalLoadOutput {
            state: None,
            analyzed,
            file_len: actual_len,
            mtime_ns,
            file_id,
            used_incremental: false,
            bytes_read,
            settled,
        };
    }

    // If both mtime and tail step timestamps precede `since_ms`, skip without reading from byte 0.
    // Active files written at or after `since_ms` short-circuit on `meta.modified()` with zero I/O.
    if opts
        .since_ms
        .is_some_and(|since| !may_reach_window_handle(&mut handle, &meta, since))
    {
        return IncrementalLoadOutput {
            state: None,
            analyzed: AnalyzedFileWithSpan {
                outcome: AnalyzedFileOutcome::Empty,
                file_span_ms: None,
                kept_min_ts_ms: None,
                covers_whole_file: false,
                fast_skipped_before_since: true,
            },
            file_len,
            mtime_ns,
            file_id,
            used_incremental: false,
            bytes_read: 0,
            settled: read_settled,
        };
    }

    // Full byte-0 parse for an active transcript (sheds out-of-window steps mid-stream if
    // estimated memory ever crosses `MAX_ENTRY_ESTIMATED_BYTES`).
    let mut fresh = IncrementalFileState::empty(file_id);
    match parse_from_offset(&mut handle, 0, &mut fresh, window, None) {
        Ok(bytes_read) => {
            fresh.file_len = bytes_read;
            fresh.mtime_ns = mtime_ns;
            fresh.settled = read_settled && bytes_read == file_len;
            finish_loaded_state(file, opts, fresh, false, bytes_read)
        }
        Err(err) => skipped_output(file, &err),
    }
}

use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::UNIX_EPOCH;

use memchr::memmem;
use serde::Deserialize;

use super::analyze::analyze_single_session;
use super::cli_parse::extract_agy_fast_tool_name;
use super::discover::collect_transcript_files;
use super::ledger::{
    AnalyzedSession, SessionBenchAccum, build_usage_split_from_analyzed,
    classify_transcript_surface, merge_session_bench, redact_session_id,
};
use super::session_identity::{IdentityScan, TimeWindow};
use super::types::{
    AnalyzeOptions, BenchmarkMetrics, DEFAULT_TRANSCRIPT_READ_CONCURRENCY, LoadedSession,
    MAX_TRANSCRIPT_LINE_BYTES, MAX_TRANSCRIPT_READ_CONCURRENCY, SkippedTranscriptFile,
    TranscriptMedia, TranscriptStep, UsageSplitMetrics, parse_time_ms,
};

pub(super) const TRANSCRIPT_READ_BUFFER_BYTES: usize = 256 * 1024;
const TRANSCRIPT_TAIL_BYTES: u64 = 64 * 1024;
const CREATED_AT_KEY: &[u8] = b"\"created_at\":\"";

pub(super) enum ParsedStepLine {
    Empty,
    Full(Box<TranscriptStep>),
    SlimGeneric(Box<TranscriptStep>),
    Malformed,
}

/// Tracks whether the most recent `PLANNER_RESPONSE` invoked `agy-fast` or spawned a subagent,
/// deciding when subsequent `GENERIC` tool-result lines can take the low-allocation slim parser.
///
/// When constructed via [`Self::for_multi_window`] (for incremental states reused across arbitrary
/// future `[since_ms, until_ms]` windows), clearing active flags on a `USER_INPUT` or subsequent
/// `PLANNER_RESPONSE` is permitted only while timestamps stay monotonic (`t_planner <= t_sep <= t_generic`).
/// Because time windows are convex intervals, monotonic timestamps guarantee every window containing
/// both a planner call and a following `GENERIC` step also contains any timestamped boundary between
/// them. Any missing boundary timestamp or out-of-order timestamp fails closed to full parsing.
#[derive(Debug, Clone)]
pub(super) struct PlannerSlimTracker {
    multi_window: bool,
    last_planner_had_agy_fast: bool,
    last_planner_had_spawn: bool,
    last_planner_had_calls: bool,
    ever_had_special_planner: bool,
    max_seen_ts_ms: Option<i64>,
    monotonic_timestamps: bool,
}

impl PlannerSlimTracker {
    pub(super) const fn for_single_window() -> Self {
        Self {
            multi_window: false,
            last_planner_had_agy_fast: false,
            last_planner_had_spawn: false,
            last_planner_had_calls: false,
            ever_had_special_planner: false,
            max_seen_ts_ms: None,
            monotonic_timestamps: true,
        }
    }

    pub(super) const fn for_multi_window() -> Self {
        Self {
            multi_window: true,
            last_planner_had_agy_fast: false,
            last_planner_had_spawn: false,
            last_planner_had_calls: false,
            ever_had_special_planner: false,
            max_seen_ts_ms: None,
            monotonic_timestamps: true,
        }
    }

    pub(super) const fn can_attempt_slim_generic(&self) -> bool {
        if self.last_planner_had_agy_fast || self.last_planner_had_spawn {
            return false;
        }
        if self.multi_window && self.ever_had_special_planner && !self.monotonic_timestamps {
            return false;
        }
        true
    }

    fn record_timestamp(&mut self, ts: Option<i64>) -> bool {
        if let Some(t) = ts {
            if self.max_seen_ts_ms.is_some_and(|max_t| t < max_t) {
                self.monotonic_timestamps = false;
                return false;
            }
            self.max_seen_ts_ms = Some(self.max_seen_ts_ms.map_or(t, |m| m.max(t)));
        }
        true
    }

    fn accept_slim_generic(&mut self, slim: &SlimGenericStep) -> bool {
        if !self.multi_window {
            return true;
        }
        let ts = parse_time_ms(slim.created_at.as_deref());
        let ordered = self.record_timestamp(ts);
        ordered || !self.ever_had_special_planner
    }

    /// Update tracker state for a parsed step.
    pub(super) fn observe(&mut self, step: &TranscriptStep) {
        let ts = parse_time_ms(step.created_at.as_deref());
        if self.multi_window {
            let _ = self.record_timestamp(ts);
        }
        let can_clear = !self.multi_window || (ts.is_some() && self.monotonic_timestamps);
        match step.step_type.as_deref() {
            Some("USER_INPUT") => {
                if can_clear {
                    self.last_planner_had_agy_fast = false;
                    self.last_planner_had_spawn = false;
                    self.last_planner_had_calls = false;
                }
            }
            Some("SYSTEM_MESSAGE") if !self.last_planner_had_calls => {
                if can_clear {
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
                if has_agy_fast || has_spawn {
                    self.ever_had_special_planner = true;
                }
                if can_clear {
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
}

pub(super) fn parse_transcript_line_with_slim(
    raw_line: &str,
    has_valid_step: bool,
    tracker: &mut PlannerSlimTracker,
) -> ParsedStepLine {
    if has_valid_step
        && tracker.can_attempt_slim_generic()
        && memmem::find(raw_line.as_bytes(), b"\"GENERIC\"").is_some()
        && let Ok(slim) = serde_json::from_str::<SlimGenericStep>(raw_line)
        && slim.step_type.as_deref() == Some("GENERIC")
        && tracker.accept_slim_generic(&slim)
    {
        return ParsedStepLine::SlimGeneric(Box::new(slim.into_transcript_step()));
    }
    match parse_transcript_jsonl_line(raw_line) {
        ParsedJsonlLine::Empty => ParsedStepLine::Empty,
        ParsedJsonlLine::Step(step) => ParsedStepLine::Full(step),
        ParsedJsonlLine::Malformed => ParsedStepLine::Malformed,
    }
}

enum ParsedJsonlLine {
    Empty,
    Step(Box<TranscriptStep>),
    Malformed,
}

fn parse_transcript_jsonl_line(raw_line: &str) -> ParsedJsonlLine {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return ParsedJsonlLine::Empty;
    }
    if !trimmed.starts_with('{') {
        return ParsedJsonlLine::Malformed;
    }
    match serde_json::from_str::<TranscriptStep>(trimmed) {
        Ok(step) => ParsedJsonlLine::Step(Box::new(step)),
        Err(_) => ParsedJsonlLine::Malformed,
    }
}

fn observe_parsed_line(
    line: &str,
    scan: &mut IdentityScan,
    steps: &mut Vec<TranscriptStep>,
) -> bool {
    match parse_transcript_jsonl_line(line) {
        ParsedJsonlLine::Step(step) => {
            scan.observe(&step);
            steps.push(*step);
            true
        }
        ParsedJsonlLine::Malformed => {
            scan.observe_unparsed_line();
            false
        }
        ParsedJsonlLine::Empty => true,
    }
}

/// Load a transcript from JSONL text into a [`LoadedSession`], preserving whole-session
/// [`super::SessionIdentity`] (including `startup_model` uncertainty when malformed lines
/// precede the first `PLANNER_RESPONSE`).
#[must_use]
pub fn load_transcript_jsonl(content: &str) -> LoadedSession {
    let mut steps = Vec::new();
    let mut scan = IdentityScan::default();
    for line in content.lines() {
        let _ = observe_parsed_line(line, &mut scan, &mut steps);
    }
    LoadedSession {
        steps,
        identity: scan.finish(),
    }
}

/// Parse valid transcript steps from JSONL text, dropping malformed lines.
///
/// Prefer [`load_transcript_jsonl`] when constructing a [`LoadedSession`] so malformed lines
/// before the first `PLANNER_RESPONSE` preserve `startup_model` uncertainty.
#[must_use]
pub fn parse_transcript_jsonl(content: &str) -> Vec<TranscriptStep> {
    load_transcript_jsonl(content).steps
}

pub(super) fn drain_until_newline_counted<R: BufRead>(reader: &mut R) -> io::Result<(u64, bool)> {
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

/// Calls `on_line` for every line (`Some(line)` when readable UTF-8 within the size cap, or
/// `None` for oversized/non-UTF-8 lines) and returns `(malformed_count, bytes_read)`.
fn for_each_transcript_line_from_file(
    mut file: File,
    mut on_line: impl FnMut(Option<&str>) -> bool,
) -> io::Result<(u64, u64)> {
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::with_capacity(TRANSCRIPT_READ_BUFFER_BYTES, file);
    let mut malformed = 0u64;
    let mut total_read = 0u64;
    let mut buf = Vec::new();
    let max_read = u64::try_from(MAX_TRANSCRIPT_LINE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    loop {
        buf.clear();
        let bytes_read = reader.by_ref().take(max_read).read_until(b'\n', &mut buf)?;
        if bytes_read == 0 {
            return Ok((malformed, total_read));
        }
        total_read = total_read.saturating_add(u64::try_from(bytes_read).unwrap_or(u64::MAX));
        if buf.len() > MAX_TRANSCRIPT_LINE_BYTES && !buf.ends_with(b"\n") {
            let (drained, _) = drain_until_newline_counted(&mut reader)?;
            total_read = total_read.saturating_add(drained);
            let _ = on_line(None);
            malformed += 1;
            continue;
        }
        if let Ok(line) = std::str::from_utf8(&buf) {
            if !on_line(Some(line)) {
                malformed += 1;
            }
        } else {
            let _ = on_line(None);
            malformed += 1;
        }
    }
}

fn for_each_transcript_line(
    file_path: &Path,
    on_line: impl FnMut(Option<&str>) -> bool,
) -> io::Result<(u64, u64)> {
    for_each_transcript_line_from_file(File::open(file_path)?, on_line)
}

pub(super) fn load_transcript_jsonl_file_detailed(
    file_path: &Path,
) -> io::Result<(LoadedSession, u64)> {
    let mut steps = Vec::new();
    let mut scan = IdentityScan::default();
    let (malformed, _) = for_each_transcript_line(file_path, |maybe_line| {
        let Some(line) = maybe_line else {
            scan.observe_unparsed_line();
            return false;
        };
        observe_parsed_line(line, &mut scan, &mut steps)
    })?;
    Ok((
        LoadedSession {
            steps,
            identity: scan.finish(),
        },
        malformed,
    ))
}

/// The two fields that decide whether a line matters to a bounded window.
#[derive(Deserialize)]
pub(super) struct StepHeader<'a> {
    #[serde(rename = "type", borrow, default)]
    pub(super) step_type: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    pub(super) created_at: Option<Cow<'a, str>>,
}

struct WindowedTranscript {
    session: LoadedSession,
    /// At least one line was a valid step, inside the window or not.
    has_valid_step: bool,
    malformed: u64,
    bytes_read: u64,
}

/// Minimal fields needed for non-`agy-fast` `GENERIC` steps so `serde_json` skips large tool
/// result bodies without heap allocations while still validating JSON syntax.
#[derive(Deserialize)]
#[serde(default)]
#[derive(Default)]
struct SlimGenericStep {
    step_index: Option<serde_json::Value>,
    id: Option<serde_json::Value>,
    call_id: Option<serde_json::Value>,
    tool_call_id: Option<serde_json::Value>,
    #[serde(rename = "type")]
    step_type: Option<String>,
    status: Option<String>,
    created_at: Option<String>,
    media: Option<Vec<TranscriptMedia>>,
}

impl SlimGenericStep {
    fn into_transcript_step(self) -> TranscriptStep {
        TranscriptStep {
            step_index: self.step_index,
            id: self.id,
            call_id: self.call_id,
            tool_call_id: self.tool_call_id,
            step_type: self.step_type,
            status: self.status,
            created_at: self.created_at,
            media: self.media,
            ..TranscriptStep::default()
        }
    }
}

/// Loads the steps inside `window` from an already-opened [`File`].
///
/// Most bytes are tool results, so a line outside the window is decoded in full only when
/// it can affect the session identity, and `GENERIC` replies to non-`agy-fast` turns drop
/// their body strings immediately.
fn load_windowed_transcript_from_file(
    file: File,
    window: TimeWindow,
) -> io::Result<WindowedTranscript> {
    let mut steps = Vec::new();
    let mut scan = IdentityScan::default();
    let mut has_valid_step = false;
    let mut tracker = PlannerSlimTracker::for_single_window();
    let (malformed, bytes_read) = for_each_transcript_line_from_file(file, |maybe_line| {
        let Some(line) = maybe_line else {
            scan.observe_unparsed_line();
            return false;
        };
        if has_valid_step
            && !window.is_unbounded()
            && let Ok(header) = serde_json::from_str::<StepHeader<'_>>(line)
            && !IdentityScan::is_relevant(header.step_type.as_deref())
            && !window.contains(header.created_at.as_deref())
        {
            return true;
        }
        match parse_transcript_line_with_slim(line, has_valid_step, &mut tracker) {
            ParsedStepLine::SlimGeneric(step) => {
                if window.contains(step.created_at.as_deref()) {
                    steps.push(*step);
                }
                true
            }
            ParsedStepLine::Full(step) => {
                has_valid_step = true;
                scan.observe(&step);
                if window.contains(step.created_at.as_deref()) {
                    tracker.observe(&step);
                    steps.push(*step);
                }
                true
            }
            ParsedStepLine::Malformed => {
                scan.observe_unparsed_line();
                false
            }
            ParsedStepLine::Empty => true,
        }
    })?;
    Ok(WindowedTranscript {
        session: LoadedSession {
            steps,
            identity: scan.finish(),
        },
        has_valid_step,
        malformed,
        bytes_read,
    })
}

/// Whether an already-opened transcript can hold steps at or after `since_ms`.
///
/// Transcripts are append-only, so one is skipped only when both independent clocks agree:
/// the file was last written before the window, and so was every step in its tail. Anything
/// unreadable or without a timestamp in the tail counts as a possible match.
pub(super) fn may_reach_window_handle(file: &mut File, meta: &fs::Metadata, since_ms: i64) -> bool {
    let mut written_before = || -> io::Result<bool> {
        let modified = meta
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        if modified >= since_ms {
            return Ok(false);
        }
        let tail_start = meta.len().saturating_sub(TRANSCRIPT_TAIL_BYTES);
        file.seek(SeekFrom::Start(tail_start))?;
        let mut tail = Vec::new();
        file.by_ref()
            .take(TRANSCRIPT_TAIL_BYTES)
            .read_to_end(&mut tail)?;
        let mut newest = None;
        for at in memmem::find_iter(&tail, CREATED_AT_KEY) {
            let value = tail.get(at + CREATED_AT_KEY.len()..).unwrap_or_default();
            let end = memchr::memchr(b'"', value).unwrap_or(0);
            let stamp = std::str::from_utf8(value.get(..end).unwrap_or_default()).ok();
            newest = newest.max(parse_time_ms(stamp));
        }
        Ok(newest.is_some_and(|ms| ms < since_ms))
    };
    !written_before().unwrap_or(false)
}

fn may_reach_window(file_path: &Path, since_ms: i64) -> bool {
    let Ok(mut file) = File::open(file_path) else {
        return true;
    };
    let Ok(meta) = file.metadata() else {
        return true;
    };
    may_reach_window_handle(&mut file, &meta, since_ms)
}

/// Load a transcript JSONL file into a [`LoadedSession`], preserving whole-session
/// [`super::SessionIdentity`] (including `startup_model` uncertainty when invalid UTF-8,
/// oversized, or malformed lines precede the first `PLANNER_RESPONSE`).
pub fn load_transcript_jsonl_file(file_path: &Path) -> io::Result<LoadedSession> {
    let (session, _) = load_transcript_jsonl_file_detailed(file_path)?;
    Ok(session)
}

/// Parse valid transcript steps from a JSONL file, dropping malformed lines.
///
/// Prefer [`load_transcript_jsonl_file`] when constructing a [`LoadedSession`] so malformed,
/// oversized, or invalid UTF-8 lines before the first `PLANNER_RESPONSE` preserve
/// `startup_model` uncertainty.
pub fn parse_transcript_jsonl_file(file_path: &Path) -> io::Result<Vec<TranscriptStep>> {
    let (session, _) = load_transcript_jsonl_file_detailed(file_path)?;
    Ok(session.steps)
}

pub(super) fn extract_io_code(err: &io::Error) -> Option<String> {
    if err.kind() == io::ErrorKind::PermissionDenied {
        #[cfg(unix)]
        {
            match err.raw_os_error() {
                Some(13) => return Some("EACCES".to_string()),
                Some(1) => return Some("EPERM".to_string()),
                _ => {}
            }
        }
        return Some("EACCES".to_string());
    }
    if err.kind() == io::ErrorKind::NotFound {
        return Some("ENOENT".to_string());
    }
    None
}

pub(super) fn make_skipped_entry(file_path: &str, err: &io::Error) -> SkippedTranscriptFile {
    let code = extract_io_code(err);
    let msg = err.to_string();
    let reason = if let Some(c) = &code
        && !msg.contains(c.as_str())
    {
        format!("{c}: {msg}")
    } else {
        msg
    };
    SkippedTranscriptFile {
        path: file_path.to_string(),
        reason,
        code,
    }
}

fn normalize_read_concurrency(concurrency: Option<usize>) -> Result<usize, String> {
    let Some(c) = concurrency else {
        return Ok(std::thread::available_parallelism()
            .map_or(DEFAULT_TRANSCRIPT_READ_CONCURRENCY, |n| {
                n.get().clamp(4, 16)
            }));
    };
    if c < 1 {
        return Err("concurrency must be a positive integer".to_string());
    }
    Ok(c.min(MAX_TRANSCRIPT_READ_CONCURRENCY))
}

fn sort_files_by_recent_mtime(
    files: &[String],
    skipped: &mut Vec<SkippedTranscriptFile>,
) -> Vec<String> {
    let mut with_mtime: Vec<(String, u128)> = Vec::with_capacity(files.len());
    for file in files {
        match fs::metadata(file).and_then(|m| m.modified()) {
            Ok(mtime) => {
                let ns = mtime.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
                with_mtime.push((file.clone(), ns));
            }
            Err(err) => skipped.push(make_skipped_entry(file, &err)),
        }
    }
    with_mtime.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    with_mtime.into_iter().map(|(f, _)| f).collect()
}

enum LoadedOutcome {
    Session(LoadedSession),
    Empty,
    Skipped(SkippedTranscriptFile),
}

fn finalize_windowed_transcript(
    file: &str,
    loaded: io::Result<WindowedTranscript>,
) -> (LoadedOutcome, u64) {
    let loaded = match loaded {
        Ok(res) => res,
        Err(err) => return (LoadedOutcome::Skipped(make_skipped_entry(file, &err)), 0),
    };
    let bytes_read = loaded.bytes_read;
    if !loaded.has_valid_step && loaded.malformed > 0 {
        let malformed = loaded.malformed;
        let suffix = if malformed == 1 { "" } else { "s" };
        return (
            LoadedOutcome::Skipped(SkippedTranscriptFile {
                path: file.to_string(),
                reason: format!(
                    "corrupted JSONL (0 valid steps, {malformed} malformed line{suffix})"
                ),
                code: None,
            }),
            bytes_read,
        );
    }
    if !loaded
        .session
        .steps
        .iter()
        .any(|s| s.step_type.as_deref() == Some("PLANNER_RESPONSE"))
    {
        return (LoadedOutcome::Empty, bytes_read);
    }
    (LoadedOutcome::Session(loaded.session), bytes_read)
}

fn load_single_transcript_file_from_handle(
    mut handle: File,
    meta: &fs::Metadata,
    file: &str,
    window: TimeWindow,
) -> (LoadedOutcome, u64) {
    if window
        .since_ms
        .is_some_and(|since| !may_reach_window_handle(&mut handle, meta, since))
    {
        return (LoadedOutcome::Empty, 0);
    }
    finalize_windowed_transcript(file, load_windowed_transcript_from_file(handle, window))
}

fn load_single_transcript_file_counted(file: &str, window: TimeWindow) -> (LoadedOutcome, u64) {
    let path = Path::new(file);
    if window
        .since_ms
        .is_some_and(|since| !may_reach_window(path, since))
    {
        return (LoadedOutcome::Empty, 0);
    }
    let loaded = File::open(path).and_then(|f| load_windowed_transcript_from_file(f, window));
    finalize_windowed_transcript(file, loaded)
}

fn load_single_transcript_file(file: &str, window: TimeWindow) -> LoadedOutcome {
    load_single_transcript_file_counted(file, window).0
}

pub fn load_sessions_from_files(
    ordered_files: &[String],
    options: &mut AnalyzeOptions,
) -> Result<Vec<LoadedSession>, String> {
    let concurrency = normalize_read_concurrency(options.concurrency)?;
    let window = TimeWindow {
        since_ms: options.since_ms,
        until_ms: options.until_ms,
    };
    let mut sessions = Vec::new();
    if concurrency <= 1 || ordered_files.len() <= 1 {
        for file in ordered_files {
            if let Some(limit) = options.recent
                && sessions.len() >= limit
            {
                break;
            }
            match load_single_transcript_file(file, window) {
                LoadedOutcome::Session(s) => sessions.push(s),
                LoadedOutcome::Skipped(sk) => options.skipped_files.push(sk),
                LoadedOutcome::Empty => {}
            }
        }
        return Ok(sessions);
    }

    let batch_size = if let Some(limit) = options.recent {
        concurrency.max(limit).min(ordered_files.len())
    } else {
        ordered_files.len()
    };

    let mut offset = 0usize;
    while offset < ordered_files.len() {
        if let Some(limit) = options.recent
            && sessions.len() >= limit
        {
            break;
        }
        let remaining_needed = options.recent.map_or(batch_size, |lim| {
            lim.saturating_sub(sessions.len()).max(concurrency)
        });
        let end = (offset + remaining_needed).min(ordered_files.len());
        let slice = &ordered_files[offset..end];
        let worker_count = concurrency.min(slice.len());
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let results: Vec<std::sync::Mutex<Option<LoadedOutcome>>> = (0..slice.len())
            .map(|_| std::sync::Mutex::new(None))
            .collect();

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    loop {
                        let i = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(file) = slice.get(i) else {
                            break;
                        };
                        let outcome = load_single_transcript_file(file, window);
                        if let Some(slot) = results.get(i)
                            && let Ok(mut guard) = slot.lock()
                        {
                            *guard = Some(outcome);
                        }
                    }
                });
            }
        });

        for slot in results {
            if let Some(limit) = options.recent
                && sessions.len() >= limit
            {
                break;
            }
            let outcome = slot.into_inner().ok().flatten();
            match outcome {
                Some(LoadedOutcome::Session(s)) => sessions.push(s),
                Some(LoadedOutcome::Skipped(sk)) => options.skipped_files.push(sk),
                Some(LoadedOutcome::Empty) | None => {}
            }
        }
        offset = end;
    }
    Ok(sessions)
}

/// Result of loading and analyzing a single transcript file in one pass.
#[derive(Debug, Clone)]
pub enum AnalyzedFileOutcome {
    Session(Box<AnalyzedSession>),
    Empty,
    Skipped(SkippedTranscriptFile),
}

fn into_analyzed_outcome(file: &str, loaded: LoadedOutcome) -> AnalyzedFileOutcome {
    match loaded {
        LoadedOutcome::Session(session) => {
            let path = Path::new(file);
            let surface = classify_transcript_surface(path);
            let session_id = redact_session_id(path);
            AnalyzedFileOutcome::Session(Box::new(analyze_single_session(
                &session,
                &surface,
                &session_id,
            )))
        }
        LoadedOutcome::Empty => AnalyzedFileOutcome::Empty,
        LoadedOutcome::Skipped(sk) => AnalyzedFileOutcome::Skipped(sk),
    }
}

/// Load a single already-opened transcript file within `[since_ms, until_ms]`, returning both the
/// analyzed outcome and exact byte count read without reopening the path or retaining raw steps.
pub(super) fn load_single_analyzed_file_from_handle(
    handle: File,
    meta: &fs::Metadata,
    file: &str,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> (AnalyzedFileOutcome, u64) {
    let window = TimeWindow { since_ms, until_ms };
    let (loaded, bytes_read) = load_single_transcript_file_from_handle(handle, meta, file, window);
    (into_analyzed_outcome(file, loaded), bytes_read)
}

/// Load a single transcript file within `[since_ms, until_ms]`, analyze it immediately, and
/// drop the raw [`LoadedSession`] before returning.
#[must_use]
pub fn load_single_analyzed_file(
    file: &str,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> AnalyzedFileOutcome {
    let window = TimeWindow { since_ms, until_ms };
    let (loaded, _) = load_single_transcript_file_counted(file, window);
    into_analyzed_outcome(file, loaded)
}

fn load_analyzed_sessions(
    inputs: &[String],
    options: &mut AnalyzeOptions,
) -> Result<Vec<AnalyzedSession>, String> {
    if options.recent == Some(0) {
        return Err("recent must be a positive integer".to_string());
    }
    if let (Some(s), Some(u)) = (options.since_ms, options.until_ms)
        && s > u
    {
        return Err("sinceMs must be less than or equal to untilMs".to_string());
    }
    let concurrency = normalize_read_concurrency(options.concurrency)?;
    let files = collect_transcript_files(inputs, &mut options.skipped_files);
    let ordered = if options.recent.is_some() {
        sort_files_by_recent_mtime(&files, &mut options.skipped_files)
    } else {
        files
    };
    let since_ms = options.since_ms;
    let until_ms = options.until_ms;

    let mut analyzed = Vec::new();
    if concurrency <= 1 || ordered.len() <= 1 {
        for file in &ordered {
            if let Some(limit) = options.recent
                && analyzed.len() >= limit
            {
                break;
            }
            match load_single_analyzed_file(file, since_ms, until_ms) {
                AnalyzedFileOutcome::Session(s) => analyzed.push(*s),
                AnalyzedFileOutcome::Skipped(sk) => options.skipped_files.push(sk),
                AnalyzedFileOutcome::Empty => {}
            }
        }
        return Ok(analyzed);
    }

    let batch_size = if let Some(limit) = options.recent {
        concurrency.max(limit).min(ordered.len())
    } else {
        ordered.len()
    };

    let mut offset = 0usize;
    while offset < ordered.len() {
        if let Some(limit) = options.recent
            && analyzed.len() >= limit
        {
            break;
        }
        let remaining_needed = options.recent.map_or(batch_size, |lim| {
            lim.saturating_sub(analyzed.len()).max(concurrency)
        });
        let end = (offset + remaining_needed).min(ordered.len());
        let slice = &ordered[offset..end];
        let worker_count = concurrency.min(slice.len());
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let results: Vec<std::sync::Mutex<Option<AnalyzedFileOutcome>>> = (0..slice.len())
            .map(|_| std::sync::Mutex::new(None))
            .collect();

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    loop {
                        let i = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(file) = slice.get(i) else {
                            break;
                        };
                        let outcome = load_single_analyzed_file(file, since_ms, until_ms);
                        if let Some(slot) = results.get(i)
                            && let Ok(mut guard) = slot.lock()
                        {
                            *guard = Some(outcome);
                        }
                    }
                });
            }
        });

        for slot in results {
            if let Some(limit) = options.recent
                && analyzed.len() >= limit
            {
                break;
            }
            match slot.into_inner().ok().flatten() {
                Some(AnalyzedFileOutcome::Session(s)) => analyzed.push(*s),
                Some(AnalyzedFileOutcome::Skipped(sk)) => options.skipped_files.push(sk),
                Some(AnalyzedFileOutcome::Empty) | None => {}
            }
        }
        offset = end;
    }
    Ok(analyzed)
}

pub fn analyze_paths(
    inputs: &[String],
    options: &mut AnalyzeOptions,
) -> Result<BenchmarkMetrics, String> {
    let sessions = load_analyzed_sessions(inputs, options)?;
    let accs: Vec<&SessionBenchAccum> = sessions.iter().map(|s| &s.bench).collect();
    Ok(merge_session_bench(&accs))
}

pub fn analyze_paths_by_usage(
    inputs: &[String],
    options: &mut AnalyzeOptions,
) -> Result<UsageSplitMetrics, String> {
    let sessions = load_analyzed_sessions(inputs, options)?;
    Ok(build_usage_split_from_analyzed(&sessions))
}

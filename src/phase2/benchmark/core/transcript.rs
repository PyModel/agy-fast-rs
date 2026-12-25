use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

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

const TRANSCRIPT_READ_BUFFER_BYTES: usize = 256 * 1024;
const TRANSCRIPT_TAIL_BYTES: u64 = 64 * 1024;
const CREATED_AT_KEY: &[u8] = b"\"created_at\"";
/// Longest possible byte distance from a `\u` escape inside `"created_at"` (10 chars * 6 bytes)
/// to its closing quote.
const MAX_ESCAPED_KEY_TAIL_BYTES: usize = 64;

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

fn drain_until_newline<R: BufRead>(reader: &mut R) -> io::Result<()> {
    loop {
        let (consume_len, found) = match reader.fill_buf() {
            Ok([]) => return Ok(()),
            Ok(available) => available
                .iter()
                .position(|&b| b == b'\n')
                .map_or((available.len(), false), |pos| (pos + 1, true)),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        reader.consume(consume_len);
        if found {
            return Ok(());
        }
    }
}

/// Calls `on_line` for every line (`Some(line)` when readable UTF-8 within the size cap, or
/// `None` for oversized/non-UTF-8 lines) and returns the malformed-line count.
fn for_each_transcript_line(
    file_path: &Path,
    mut on_line: impl FnMut(Option<&str>) -> bool,
) -> io::Result<u64> {
    let mut reader = BufReader::with_capacity(TRANSCRIPT_READ_BUFFER_BYTES, File::open(file_path)?);
    let mut malformed = 0u64;
    let mut buf = Vec::new();
    let max_read = u64::try_from(MAX_TRANSCRIPT_LINE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    loop {
        buf.clear();
        let bytes_read = reader.by_ref().take(max_read).read_until(b'\n', &mut buf)?;
        if bytes_read == 0 {
            return Ok(malformed);
        }
        if buf.len() > MAX_TRANSCRIPT_LINE_BYTES && !buf.ends_with(b"\n") {
            drain_until_newline(&mut reader)?;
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

pub(super) fn load_transcript_jsonl_file_detailed(
    file_path: &Path,
) -> io::Result<(LoadedSession, u64)> {
    let mut steps = Vec::new();
    let mut scan = IdentityScan::default();
    let malformed = for_each_transcript_line(file_path, |maybe_line| {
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
struct StepHeader<'a> {
    #[serde(rename = "type", borrow, default)]
    step_type: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    created_at: Option<Cow<'a, str>>,
}

struct WindowedTranscript {
    session: LoadedSession,
    /// At least one line was a valid step, inside the window or not.
    has_valid_step: bool,
    /// At least one valid step was excluded by the requested time window.
    dropped_any_step: bool,
    /// Minimum and maximum `created_at` ms across every valid step in the file when all valid
    /// steps carried absolute ISO-8601 timestamps.
    file_span_ms: Option<(i64, i64)>,
    malformed: u64,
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

/// Loads the steps inside `window`.
///
/// Most bytes are tool results, so a line outside the window is decoded in full only when
/// it can affect the session identity, and `GENERIC` replies to non-`agy-fast` turns drop
/// their body strings immediately.
fn load_windowed_transcript(
    file_path: &Path,
    window: TimeWindow,
) -> io::Result<WindowedTranscript> {
    let mut steps = Vec::new();
    let mut scan = IdentityScan::default();
    let mut has_valid_step = false;
    let mut dropped_any_step = false;
    let mut all_steps_dated = true;
    let mut file_min_ts_ms: Option<i64> = None;
    let mut file_max_ts_ms: Option<i64> = None;
    let mut last_planner_had_agy_fast = false;
    let mut last_planner_had_spawn = false;
    let mut last_planner_had_calls = false;
    let mut observe_step_ts = |raw: Option<&str>, kept: bool| {
        if !kept {
            dropped_any_step = true;
        }
        if let Some(ms) = parse_time_ms(raw) {
            file_min_ts_ms = Some(file_min_ts_ms.map_or(ms, |cur| cur.min(ms)));
            file_max_ts_ms = Some(file_max_ts_ms.map_or(ms, |cur| cur.max(ms)));
        } else {
            all_steps_dated = false;
        }
    };
    let malformed = for_each_transcript_line(file_path, |maybe_line| {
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
            observe_step_ts(header.created_at.as_deref(), false);
            return true;
        }
        if has_valid_step
            && !last_planner_had_agy_fast
            && !last_planner_had_spawn
            && memmem::find(line.as_bytes(), b"\"GENERIC\"").is_some()
            && let Ok(slim) = serde_json::from_str::<SlimGenericStep>(line)
            && slim.step_type.as_deref() == Some("GENERIC")
        {
            let step = slim.into_transcript_step();
            let in_window = window.contains(step.created_at.as_deref());
            observe_step_ts(step.created_at.as_deref(), in_window);
            if in_window {
                steps.push(step);
            }
            return true;
        }
        match parse_transcript_jsonl_line(line) {
            ParsedJsonlLine::Step(step) => {
                has_valid_step = true;
                scan.observe(&step);
                let in_window = window.contains(step.created_at.as_deref());
                observe_step_ts(step.created_at.as_deref(), in_window);
                if in_window {
                    match step.step_type.as_deref() {
                        Some("USER_INPUT") => {
                            last_planner_had_agy_fast = false;
                            last_planner_had_spawn = false;
                            last_planner_had_calls = false;
                        }
                        Some("SYSTEM_MESSAGE") if !last_planner_had_calls => {
                            last_planner_had_agy_fast = false;
                            last_planner_had_spawn = false;
                        }
                        Some("PLANNER_RESPONSE") => {
                            let calls = step.tool_calls.as_deref().unwrap_or(&[]);
                            last_planner_had_calls = !calls.is_empty();
                            last_planner_had_agy_fast = calls
                                .iter()
                                .any(|c| extract_agy_fast_tool_name(c).is_some());
                            last_planner_had_spawn = calls.iter().any(|c| {
                                matches!(c.name.as_deref(), Some("invoke_subagent" | "swarm"))
                            });
                        }
                        _ => {}
                    }
                    steps.push(*step);
                }
                true
            }
            ParsedJsonlLine::Malformed => {
                scan.observe_unparsed_line();
                false
            }
            ParsedJsonlLine::Empty => true,
        }
    })?;
    let file_span_ms = if all_steps_dated {
        file_min_ts_ms.zip(file_max_ts_ms)
    } else {
        None
    };
    Ok(WindowedTranscript {
        session: LoadedSession {
            steps,
            identity: scan.finish(),
        },
        has_valid_step,
        dropped_any_step,
        file_span_ms,
        malformed,
    })
}

fn system_time_to_epoch_ms(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(err) => {
            // Floor pre-epoch sub-millisecond timestamps toward -infinity so `modified < since_ms`
            // matches `t < since_ms` exactly for every integer millisecond `since_ms`.
            let secs = err.duration().as_secs();
            let subsec_nanos = err.duration().subsec_nanos();
            let millis_ceil = secs
                .saturating_mul(1_000)
                .saturating_add(u64::from(subsec_nanos.div_ceil(1_000_000)));
            i64::try_from(millis_ceil).map_or(i64::MIN, |m| -m)
        }
    }
}

fn skip_json_ws(bytes: &[u8], mut idx: usize) -> usize {
    while let Some(&b) = bytes.get(idx) {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            idx += 1;
        } else {
            break;
        }
    }
    idx
}

fn has_odd_preceding_backslashes(bytes: &[u8], idx: usize) -> bool {
    let mut count = 0usize;
    let mut pos = idx;
    while pos > 0 && bytes.get(pos - 1) == Some(&b'\\') {
        count += 1;
        pos -= 1;
    }
    count & 1 == 1
}

/// Returns `true` if `tail` contains a `\uXXXX` escape inside what looks like a JSON object key
/// (`"... \uXXXX ...":`), so `may_reach_window` defers conservatively on escaped `"created_at"`
/// keys (e.g. `"created\u005fat"`) without tripping on `\u` escapes inside string values.
fn tail_has_escaped_json_key(tail: &[u8]) -> bool {
    for at in memmem::find_iter(tail, b"\\u") {
        if has_odd_preceding_backslashes(tail, at) {
            continue;
        }
        let mut i = at + 2;
        let limit = tail.len().min(i + MAX_ESCAPED_KEY_TAIL_BYTES);
        while i < limit {
            match tail.get(i) {
                Some(&b'\\') => {
                    i += 2;
                    if i > tail.len() {
                        return true;
                    }
                }
                Some(&b'"') => {
                    let after_quote = skip_json_ws(tail, i + 1);
                    if tail.get(after_quote).is_none_or(|&b| b == b':') {
                        return true;
                    }
                    break;
                }
                Some(&b'\n' | &b'\r') => break,
                Some(_) => i += 1,
                None => return true,
            }
        }
    }
    false
}

/// Whether a transcript can hold steps at or after `since_ms`.
///
/// Transcripts are append-only with absolute ISO-8601 step timestamps, so one is skipped only
/// when both independent clocks agree: the file was last written before `since_ms`, and every
/// recognized `"created_at"` timestamp in its tail also precedes `since_ms`. Any unreadable file,
/// tail with no parsed timestamp, JSON-escaped `"created_at"` key/value, or truncated value
/// defers to the full JSONL parser.
fn may_reach_window(file_path: &Path, since_ms: i64) -> bool {
    let written_before = || -> io::Result<bool> {
        let mut file = File::open(file_path)?;
        let meta = file.metadata()?;
        let modified = system_time_to_epoch_ms(meta.modified()?);
        if modified >= since_ms {
            return Ok(false);
        }
        let tail_start = meta.len().saturating_sub(TRANSCRIPT_TAIL_BYTES);
        file.seek(SeekFrom::Start(tail_start))?;
        let mut tail = Vec::new();
        file.take(TRANSCRIPT_TAIL_BYTES).read_to_end(&mut tail)?;
        let mut newest = None;
        for at in memmem::find_iter(&tail, CREATED_AT_KEY) {
            if tail_start > 0 && at == 0 {
                // Match begins right at the arbitrary tail boundary; preceding escape state is
                // unknown, so defer conservatively to the full parser.
                return Ok(false);
            }
            if has_odd_preceding_backslashes(&tail, at) {
                continue;
            }
            let after_key = skip_json_ws(&tail, at + CREATED_AT_KEY.len());
            let Some(&colon) = tail.get(after_key) else {
                return Ok(false);
            };
            if colon != b':' {
                continue;
            }
            let val_start = skip_json_ws(&tail, after_key + 1);
            let Some(&first) = tail.get(val_start) else {
                return Ok(false);
            };
            if first == b'n' {
                if tail
                    .get(val_start..)
                    .is_some_and(|s| s.starts_with(b"null"))
                {
                    continue;
                }
                return Ok(false);
            }
            if first != b'"' {
                return Ok(false);
            }
            let Some(raw_val) = tail.get(val_start + 1..) else {
                return Ok(false);
            };
            let mut end = None;
            for (i, &b) in raw_val.iter().enumerate() {
                if b == b'\\' {
                    // Escaped JSON string value (e.g. `\u005a`): defer to full parser.
                    return Ok(false);
                }
                if b == b'"' {
                    end = Some(i);
                    break;
                }
            }
            let Some(end_idx) = end else {
                return Ok(false);
            };
            let Ok(stamp) = std::str::from_utf8(raw_val.get(..end_idx).unwrap_or_default()) else {
                return Ok(false);
            };
            if let Some(ms) = parse_time_ms(Some(stamp)) {
                if ms >= since_ms {
                    return Ok(false);
                }
                newest = newest.max(Some(ms));
            }
        }
        Ok(newest.is_some_and(|ms| ms < since_ms) && !tail_has_escaped_json_key(&tail))
    };
    !written_before().unwrap_or(false)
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

#[derive(Debug, Clone, Copy, Default)]
struct LoadSpanMeta {
    file_span_ms: Option<(i64, i64)>,
    covers_whole_file: bool,
    fast_skipped_before_since: bool,
}

enum LoadedOutcome {
    Session {
        session: LoadedSession,
        meta: LoadSpanMeta,
    },
    Empty(LoadSpanMeta),
    Skipped(SkippedTranscriptFile),
}

fn load_single_transcript_file(file: &str, window: TimeWindow) -> LoadedOutcome {
    let path = Path::new(file);
    if window
        .since_ms
        .is_some_and(|since| !may_reach_window(path, since))
    {
        return LoadedOutcome::Empty(LoadSpanMeta {
            fast_skipped_before_since: true,
            ..LoadSpanMeta::default()
        });
    }
    let loaded = match load_windowed_transcript(path, window) {
        Ok(res) => res,
        Err(err) => return LoadedOutcome::Skipped(make_skipped_entry(file, &err)),
    };
    if !loaded.has_valid_step && loaded.malformed > 0 {
        let malformed = loaded.malformed;
        let suffix = if malformed == 1 { "" } else { "s" };
        return LoadedOutcome::Skipped(SkippedTranscriptFile {
            path: file.to_string(),
            reason: format!("corrupted JSONL (0 valid steps, {malformed} malformed line{suffix})"),
            code: None,
        });
    }
    let meta = LoadSpanMeta {
        file_span_ms: loaded.file_span_ms,
        covers_whole_file: !loaded.dropped_any_step,
        fast_skipped_before_since: false,
    };
    if !loaded
        .session
        .steps
        .iter()
        .any(|s| s.step_type.as_deref() == Some("PLANNER_RESPONSE"))
    {
        return LoadedOutcome::Empty(meta);
    }
    LoadedOutcome::Session {
        session: loaded.session,
        meta,
    }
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
                LoadedOutcome::Session { session, .. } => sessions.push(session),
                LoadedOutcome::Skipped(sk) => options.skipped_files.push(sk),
                LoadedOutcome::Empty(_) => {}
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
                Some(LoadedOutcome::Session { session, .. }) => sessions.push(session),
                Some(LoadedOutcome::Skipped(sk)) => options.skipped_files.push(sk),
                Some(LoadedOutcome::Empty(_)) | None => {}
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

/// Single-pass transcript analysis bundled with whole-file timestamp span metadata so a shared
/// corpus cache can reuse parsed sessions across arbitrary query windows without re-reading disk.
#[derive(Debug, Clone)]
pub(crate) struct AnalyzedFileWithSpan {
    pub outcome: AnalyzedFileOutcome,
    /// Whole-file `[min_ts, max_ts]` across all valid steps when every step has an absolute timestamp.
    pub file_span_ms: Option<(i64, i64)>,
    /// Minimum timestamp across kept steps when bounded and all kept steps are dated.
    pub kept_min_ts_ms: Option<i64>,
    /// `true` when zero valid steps were filtered out by `[since_ms, until_ms]`.
    pub covers_whole_file: bool,
    /// `true` when `may_reach_window` skipped reading the file because it precedes `since_ms`.
    pub fast_skipped_before_since: bool,
}

/// Load a single transcript file within `[since_ms, until_ms]`, analyze it immediately, and
/// drop the raw [`LoadedSession`] before returning.
#[must_use]
pub fn load_single_analyzed_file(
    file: &str,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> AnalyzedFileOutcome {
    load_single_analyzed_file_with_span(file, since_ms, until_ms).outcome
}

/// Like [`load_single_analyzed_file`], also returning whole-file timestamp span evidence for
/// cross-window and monotonic cache reuse.
#[must_use]
pub(crate) fn load_single_analyzed_file_with_span(
    file: &str,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> AnalyzedFileWithSpan {
    let window = TimeWindow { since_ms, until_ms };
    match load_single_transcript_file(file, window) {
        LoadedOutcome::Session { session, meta } => {
            let kept_min_ts_ms = if window.is_unbounded() {
                None
            } else {
                let mut min_ts: Option<i64> = None;
                let mut all_dated = true;
                for step in &session.steps {
                    if let Some(ms) = parse_time_ms(step.created_at.as_deref()) {
                        min_ts = Some(min_ts.map_or(ms, |cur| cur.min(ms)));
                    } else {
                        all_dated = false;
                        break;
                    }
                }
                if all_dated { min_ts } else { None }
            };
            let path = Path::new(file);
            let surface = classify_transcript_surface(path);
            let session_id = redact_session_id(path);
            AnalyzedFileWithSpan {
                outcome: AnalyzedFileOutcome::Session(Box::new(analyze_single_session(
                    &session,
                    &surface,
                    &session_id,
                ))),
                file_span_ms: meta.file_span_ms,
                kept_min_ts_ms,
                covers_whole_file: meta.covers_whole_file,
                fast_skipped_before_since: meta.fast_skipped_before_since,
            }
        }
        LoadedOutcome::Empty(meta) => AnalyzedFileWithSpan {
            outcome: AnalyzedFileOutcome::Empty,
            file_span_ms: meta.file_span_ms,
            kept_min_ts_ms: None,
            covers_whole_file: meta.covers_whole_file,
            fast_skipped_before_since: meta.fast_skipped_before_since,
        },
        LoadedOutcome::Skipped(sk) => AnalyzedFileWithSpan {
            outcome: AnalyzedFileOutcome::Skipped(sk),
            file_span_ms: None,
            kept_min_ts_ms: None,
            covers_whole_file: false,
            fast_skipped_before_since: false,
        },
    }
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

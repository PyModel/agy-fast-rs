use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::UNIX_EPOCH;

use memchr::memmem;
use serde::Deserialize;

use super::analyze::{analyze_transcript_sessions, analyze_transcript_sessions_refs};
use super::cli_parse::{IdentityScan, TimeWindow, session_uses_agy_fast};
use super::discover::collect_transcript_files;
use super::types::{
    AnalyzeOptions, BenchmarkMetrics, DEFAULT_TRANSCRIPT_READ_CONCURRENCY, LoadedSession,
    MAX_TRANSCRIPT_LINE_BYTES, MAX_TRANSCRIPT_READ_CONCURRENCY, SessionKind, SkippedTranscriptFile,
    TranscriptStep, UsageSplitBucket, UsageSplitByKind, UsageSplitMetrics, parse_time_ms,
};

const TRANSCRIPT_READ_BUFFER_BYTES: usize = 256 * 1024;
const TRANSCRIPT_TAIL_BYTES: u64 = 64 * 1024;
const CREATED_AT_KEY: &[u8] = b"\"created_at\":\"";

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

#[must_use]
pub fn parse_transcript_jsonl(content: &str) -> Vec<TranscriptStep> {
    let mut steps = Vec::new();
    for line in content.lines() {
        if let ParsedJsonlLine::Step(step) = parse_transcript_jsonl_line(line) {
            steps.push(*step);
        }
    }
    steps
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

/// Calls `on_line` for every line within the size cap and returns the malformed-line count:
/// lines that are oversized, not UTF-8, or rejected by `on_line`.
fn for_each_transcript_line(
    file_path: &Path,
    mut on_line: impl FnMut(&str) -> bool,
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
            malformed += 1;
            continue;
        }
        if !std::str::from_utf8(&buf).is_ok_and(&mut on_line) {
            malformed += 1;
        }
    }
}

pub(super) fn parse_transcript_jsonl_file_detailed(
    file_path: &Path,
) -> io::Result<(Vec<TranscriptStep>, u64)> {
    let mut steps = Vec::new();
    let malformed =
        for_each_transcript_line(file_path, |line| match parse_transcript_jsonl_line(line) {
            ParsedJsonlLine::Step(step) => {
                steps.push(*step);
                true
            }
            ParsedJsonlLine::Malformed => false,
            ParsedJsonlLine::Empty => true,
        })?;
    Ok((steps, malformed))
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
    malformed: u64,
}

/// Loads the steps inside `window`.
///
/// Most bytes are tool results, so a line outside the window is decoded in full only when
/// it can affect the session identity.
fn load_windowed_transcript(
    file_path: &Path,
    window: TimeWindow,
) -> io::Result<WindowedTranscript> {
    let mut steps = Vec::new();
    let mut scan = IdentityScan::default();
    let mut has_valid_step = false;
    let malformed = for_each_transcript_line(file_path, |line| {
        if has_valid_step
            && !window.is_unbounded()
            && let Ok(header) = serde_json::from_str::<StepHeader<'_>>(line)
            && !IdentityScan::is_relevant(header.step_type.as_deref())
            && !window.contains(header.created_at.as_deref())
        {
            return true;
        }
        match parse_transcript_jsonl_line(line) {
            ParsedJsonlLine::Step(step) => {
                has_valid_step = true;
                scan.observe(&step);
                if window.contains(step.created_at.as_deref()) {
                    steps.push(*step);
                }
                true
            }
            ParsedJsonlLine::Malformed => false,
            ParsedJsonlLine::Empty => true,
        }
    })?;
    Ok(WindowedTranscript {
        session: LoadedSession {
            steps,
            identity: scan.finish(),
        },
        has_valid_step,
        malformed,
    })
}

/// Whether a transcript can hold steps at or after `since_ms`.
///
/// Transcripts are append-only, so one is skipped only when both independent clocks agree:
/// the file was last written before the window, and so was every step in its tail. Anything
/// unreadable or without a timestamp in the tail counts as a possible match.
fn may_reach_window(file_path: &Path, since_ms: i64) -> bool {
    let written_before = || -> io::Result<bool> {
        let mut file = File::open(file_path)?;
        let meta = file.metadata()?;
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
        file.take(TRANSCRIPT_TAIL_BYTES).read_to_end(&mut tail)?;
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

pub fn parse_transcript_jsonl_file(file_path: &Path) -> io::Result<Vec<TranscriptStep>> {
    let (steps, _) = parse_transcript_jsonl_file_detailed(file_path)?;
    Ok(steps)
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
        return Ok(DEFAULT_TRANSCRIPT_READ_CONCURRENCY);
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

fn load_single_transcript_file(file: &str, window: TimeWindow) -> LoadedOutcome {
    let path = Path::new(file);
    if window
        .since_ms
        .is_some_and(|since| !may_reach_window(path, since))
    {
        return LoadedOutcome::Empty;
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
    if !loaded
        .session
        .steps
        .iter()
        .any(|s| s.step_type.as_deref() == Some("PLANNER_RESPONSE"))
    {
        return LoadedOutcome::Empty;
    }
    LoadedOutcome::Session(loaded.session)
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

fn load_filtered_sessions(
    inputs: &[String],
    options: &mut AnalyzeOptions,
) -> Result<Vec<LoadedSession>, String> {
    if options.recent == Some(0) {
        return Err("recent must be a positive integer".to_string());
    }
    if let (Some(s), Some(u)) = (options.since_ms, options.until_ms)
        && s > u
    {
        return Err("sinceMs must be less than or equal to untilMs".to_string());
    }
    let _ = normalize_read_concurrency(options.concurrency)?;
    let files = collect_transcript_files(inputs, &mut options.skipped_files);
    let ordered = if options.recent.is_some() {
        sort_files_by_recent_mtime(&files, &mut options.skipped_files)
    } else {
        files
    };
    load_sessions_from_files(&ordered, options)
}

pub fn analyze_paths(
    inputs: &[String],
    options: &mut AnalyzeOptions,
) -> Result<BenchmarkMetrics, String> {
    let sessions = load_filtered_sessions(inputs, options)?;
    Ok(analyze_transcript_sessions(&sessions))
}

/// Analyzes each group on its own thread. Every group keeps its session order, so float
/// sums match a serial run.
fn analyze_groups<const N: usize>(groups: &[Vec<&LoadedSession>; N]) -> [BenchmarkMetrics; N] {
    std::thread::scope(|scope| {
        groups
            .each_ref()
            .map(|group| scope.spawn(|| analyze_transcript_sessions_refs(group)))
            .map(|worker| match worker.join() {
                Ok(metrics) => metrics,
                Err(panic) => std::panic::resume_unwind(panic),
            })
    })
}

pub fn analyze_paths_by_usage(
    inputs: &[String],
    options: &mut AnalyzeOptions,
) -> Result<UsageSplitMetrics, String> {
    let sessions = load_filtered_sessions(inputs, options)?;
    let uses_fast: Vec<bool> = sessions
        .iter()
        .map(|s| session_uses_agy_fast(&s.steps))
        .collect();
    let select = |kind: Option<SessionKind>, fast: Option<bool>| -> Vec<&LoadedSession> {
        sessions
            .iter()
            .zip(&uses_fast)
            .filter(|(s, used)| {
                kind.is_none_or(|k| s.identity.kind == k) && fast.is_none_or(|f| **used == f)
            })
            .map(|(s, _)| s)
            .collect()
    };
    let [all, main, subagent, swarm] = [
        None,
        Some(SessionKind::Main),
        Some(SessionKind::Subagent),
        Some(SessionKind::Swarm),
    ]
    .map(|kind| [None, Some(true), Some(false)].map(|fast| select(kind, fast)));

    let [all, main, subagent, swarm] = std::thread::scope(|scope| {
        [&all, &main, &subagent, &swarm]
            .map(|groups| scope.spawn(|| analyze_groups(groups)))
            .map(|worker| {
                let [overall, with_agy_fast, without_agy_fast] = match worker.join() {
                    Ok(metrics) => metrics,
                    Err(panic) => std::panic::resume_unwind(panic),
                };
                UsageSplitBucket {
                    overall,
                    with_agy_fast,
                    without_agy_fast,
                }
            })
    });
    Ok(UsageSplitMetrics {
        overall: all.overall,
        with_agy_fast: all.with_agy_fast,
        without_agy_fast: all.without_agy_fast,
        by_session_kind: Some(UsageSplitByKind {
            main,
            subagent,
            swarm,
        }),
    })
}

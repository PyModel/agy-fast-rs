use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::utils::fs_utils::resolve_path;

use super::analyze::{analyze_transcript_sessions, analyze_transcript_sessions_refs};
use super::cli_parse::{classify_session_kind, filter_steps_by_time, session_uses_agy_fast};
use super::types::{
    ALWAYS_SKIP_DIRS, AnalyzeOptions, BRAIN_SKIP_DIRS, BenchmarkMetrics,
    DEFAULT_TRANSCRIPT_READ_CONCURRENCY, LoadedSession, MAX_TRANSCRIPT_LINE_BYTES,
    MAX_TRANSCRIPT_READ_CONCURRENCY, SYSTEM_GENERATED_SKIP_DIRS, SessionKind,
    SkippedTranscriptFile, TranscriptStep, UsageSplitBucket, UsageSplitByKind, UsageSplitMetrics,
};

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

pub(super) fn parse_transcript_jsonl_file_detailed(
    file_path: &Path,
) -> io::Result<(Vec<TranscriptStep>, u64)> {
    let file = File::open(file_path)?;
    let mut reader = BufReader::new(file);
    let mut steps = Vec::new();
    let mut malformed = 0u64;
    let mut buf = Vec::new();
    let max_read = u64::try_from(MAX_TRANSCRIPT_LINE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    loop {
        buf.clear();
        let bytes_read = reader.by_ref().take(max_read).read_until(b'\n', &mut buf)?;
        if bytes_read == 0 {
            break;
        }
        if buf.len() > MAX_TRANSCRIPT_LINE_BYTES && !buf.ends_with(b"\n") {
            drain_until_newline(&mut reader)?;
            malformed += 1;
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            malformed += 1;
            continue;
        };
        match parse_transcript_jsonl_line(line) {
            ParsedJsonlLine::Step(step) => steps.push(*step),
            ParsedJsonlLine::Malformed => malformed += 1,
            ParsedJsonlLine::Empty => {}
        }
    }
    Ok((steps, malformed))
}

pub fn parse_transcript_jsonl_file(file_path: &Path) -> io::Result<Vec<TranscriptStep>> {
    let (steps, _) = parse_transcript_jsonl_file_detailed(file_path)?;
    Ok(steps)
}

fn is_jsonl_path(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "jsonl")
}

fn is_brain_path(target: &Path) -> bool {
    target.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s == ".system_generated" || s == "brain"
    })
}

fn extract_io_code(err: &io::Error) -> Option<String> {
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

fn make_skipped_entry(file_path: &str, err: &io::Error) -> SkippedTranscriptFile {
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

struct WalkState<'a> {
    found: Vec<String>,
    seen_real_files: BTreeSet<String>,
    visited_real_dirs: BTreeSet<String>,
    seen_skipped_paths: BTreeSet<String>,
    skipped: &'a mut Vec<SkippedTranscriptFile>,
}

impl WalkState<'_> {
    fn record_permission_error(&mut self, target: &Path, err: &io::Error) {
        let code = extract_io_code(err);
        if !matches!(code.as_deref(), Some("EACCES" | "EPERM")) {
            return;
        }
        let target_str = target.to_string_lossy().into_owned();
        let resolved = resolve_path(&target_str, None)
            .to_string_lossy()
            .into_owned();
        if self.seen_skipped_paths.insert(resolved) {
            self.skipped.push(make_skipped_entry(&target_str, err));
        }
    }

    fn record_file(&mut self, file_path: &Path, root_canon: &Path) {
        let real_path = match fs::canonicalize(file_path) {
            Ok(p) => p,
            Err(err) => {
                self.record_permission_error(file_path, &err);
                return;
            }
        };
        if !real_path.starts_with(root_canon) {
            return;
        }
        let file_str = file_path.to_string_lossy().into_owned();
        let key = real_path.to_string_lossy().into_owned();
        if self.seen_real_files.insert(key) {
            self.found.push(file_str);
        }
    }

    fn walk(&mut self, target: &Path, root_canon: &Path, depth: usize, in_brain_layout: bool) {
        if depth > 10 {
            return;
        }
        let stat = match fs::metadata(target) {
            Ok(s) => s,
            Err(err) => {
                self.record_permission_error(target, &err);
                return;
            }
        };
        if stat.is_file() {
            if is_jsonl_path(target) {
                self.record_file(target, root_canon);
            }
            return;
        }
        if !stat.is_dir() {
            return;
        }

        let real_dir_path = match fs::canonicalize(target) {
            Ok(p) => p,
            Err(err) => {
                self.record_permission_error(target, &err);
                return;
            }
        };
        if !real_dir_path.starts_with(root_canon) {
            return;
        }
        let real_dir = real_dir_path.to_string_lossy().into_owned();
        if !self.visited_real_dirs.insert(real_dir) {
            return;
        }

        let entries = match fs::read_dir(target) {
            Ok(e) => e,
            Err(err) => {
                self.record_permission_error(target, &err);
                return;
            }
        };

        let mut resolved_entries: Vec<(String, std::path::PathBuf, bool, bool)> = Vec::new();
        for entry_res in entries {
            let Ok(entry) = entry_res else {
                continue;
            };
            let full_path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                resolved_entries.push((name, full_path, true, false));
            } else if ft.is_file() {
                resolved_entries.push((name, full_path, false, true));
            } else if ft.is_symlink() {
                let target_canon = match fs::canonicalize(&full_path) {
                    Ok(c) => c,
                    Err(err) => {
                        self.record_permission_error(&full_path, &err);
                        continue;
                    }
                };
                if !target_canon.starts_with(root_canon) {
                    continue;
                }
                match fs::metadata(&target_canon) {
                    Ok(link_stat) => {
                        resolved_entries.push((
                            name,
                            full_path,
                            link_stat.is_dir(),
                            link_stat.is_file(),
                        ));
                    }
                    Err(err) => self.record_permission_error(&full_path, &err),
                }
            }
        }

        let has_system_generated_child = resolved_entries
            .iter()
            .any(|(n, _, is_dir, _)| *is_dir && n == ".system_generated");
        let is_system_generated_dir = target.file_name().is_some_and(|n| n == ".system_generated");
        let brain_context = in_brain_layout
            || is_system_generated_dir
            || has_system_generated_child
            || is_brain_path(target);

        let has_full = resolved_entries
            .iter()
            .any(|(n, _, _, is_file)| *is_file && n == "transcript_full.jsonl");
        let has_basic = resolved_entries
            .iter()
            .any(|(n, _, _, is_file)| *is_file && n == "transcript.jsonl");
        if has_full {
            self.record_file(&target.join("transcript_full.jsonl"), root_canon);
        } else if has_basic {
            self.record_file(&target.join("transcript.jsonl"), root_canon);
        }

        for (name, full_path, is_dir, is_file) in resolved_entries {
            if is_dir {
                if ALWAYS_SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                if brain_context && BRAIN_SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                if has_system_generated_child && name != ".system_generated" {
                    continue;
                }
                if is_system_generated_dir && SYSTEM_GENERATED_SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                self.walk(&full_path, root_canon, depth + 1, brain_context);
            } else if is_file
                && is_jsonl_path(&full_path)
                && name != "transcript_full.jsonl"
                && name != "transcript.jsonl"
                && !brain_context
                && !has_full
                && !has_basic
            {
                self.record_file(&full_path, root_canon);
            }
        }
    }
}

pub fn collect_transcript_files(
    inputs: &[String],
    skipped: &mut Vec<SkippedTranscriptFile>,
) -> Vec<String> {
    let mut state = WalkState {
        found: Vec::new(),
        seen_real_files: BTreeSet::new(),
        visited_real_dirs: BTreeSet::new(),
        seen_skipped_paths: BTreeSet::new(),
        skipped,
    };
    for inp in inputs {
        let resolved = resolve_path(inp, None);
        let root_canon = match fs::canonicalize(&resolved) {
            Ok(p) => p,
            Err(err) => {
                state.record_permission_error(&resolved, &err);
                continue;
            }
        };
        state.walk(&resolved, &root_canon, 0, false);
    }
    state.found.sort();
    state.found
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

fn load_single_transcript_file(
    file: &str,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> LoadedOutcome {
    let (raw_steps, malformed) = match parse_transcript_jsonl_file_detailed(Path::new(file)) {
        Ok(res) => res,
        Err(err) => return LoadedOutcome::Skipped(make_skipped_entry(file, &err)),
    };
    if raw_steps.is_empty() && malformed > 0 {
        let suffix = if malformed == 1 { "" } else { "s" };
        return LoadedOutcome::Skipped(SkippedTranscriptFile {
            path: file.to_string(),
            reason: format!("corrupted JSONL (0 valid steps, {malformed} malformed line{suffix})"),
            code: None,
        });
    }
    let session = filter_steps_by_time(&raw_steps, since_ms, until_ms);
    if !session
        .steps
        .iter()
        .any(|s| s.step_type.as_deref() == Some("PLANNER_RESPONSE"))
    {
        return LoadedOutcome::Empty;
    }
    LoadedOutcome::Session(session)
}

pub fn load_sessions_from_files(
    ordered_files: &[String],
    options: &mut AnalyzeOptions,
) -> Result<Vec<LoadedSession>, String> {
    let concurrency = normalize_read_concurrency(options.concurrency)?;
    let mut sessions = Vec::new();
    if concurrency <= 1 || ordered_files.len() <= 1 {
        for file in ordered_files {
            if let Some(limit) = options.recent
                && sessions.len() >= limit
            {
                break;
            }
            match load_single_transcript_file(file, options.since_ms, options.until_ms) {
                LoadedOutcome::Session(s) => sessions.push(s),
                LoadedOutcome::Skipped(sk) => options.skipped_files.push(sk),
                LoadedOutcome::Empty => {}
            }
        }
        return Ok(sessions);
    }

    let since_ms = options.since_ms;
    let until_ms = options.until_ms;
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
                        let outcome = load_single_transcript_file(file, since_ms, until_ms);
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

fn split_sessions_by_usage(sessions: &[&LoadedSession]) -> UsageSplitBucket {
    let mut with_fast = Vec::new();
    let mut without_fast = Vec::new();
    for &s in sessions {
        if session_uses_agy_fast(&s.steps) {
            with_fast.push(s);
        } else {
            without_fast.push(s);
        }
    }
    UsageSplitBucket {
        overall: analyze_transcript_sessions_refs(sessions),
        with_agy_fast: analyze_transcript_sessions_refs(&with_fast),
        without_agy_fast: analyze_transcript_sessions_refs(&without_fast),
    }
}

pub fn analyze_paths_by_usage(
    inputs: &[String],
    options: &mut AnalyzeOptions,
) -> Result<UsageSplitMetrics, String> {
    let sessions = load_filtered_sessions(inputs, options)?;
    let all_refs: Vec<&LoadedSession> = sessions.iter().collect();
    let mut main_list = Vec::new();
    let mut subagent_list = Vec::new();
    let mut swarm_list = Vec::new();
    for &s in &all_refs {
        match classify_session_kind(s.identity_steps()) {
            SessionKind::Swarm => swarm_list.push(s),
            SessionKind::Subagent => subagent_list.push(s),
            SessionKind::Main => main_list.push(s),
        }
    }
    let top = split_sessions_by_usage(&all_refs);
    Ok(UsageSplitMetrics {
        overall: top.overall,
        with_agy_fast: top.with_agy_fast,
        without_agy_fast: top.without_agy_fast,
        by_session_kind: Some(UsageSplitByKind {
            main: split_sessions_by_usage(&main_list),
            subagent: split_sessions_by_usage(&subagent_list),
            swarm: split_sessions_by_usage(&swarm_list),
        }),
    })
}

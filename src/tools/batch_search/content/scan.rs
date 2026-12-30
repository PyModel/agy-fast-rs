use super::super::dedup::has_generated_header;
use crate::utils::fs_utils::read_regular_file_prefix;

use super::{
    BTreeMap, DecodeTextBufferOptions, DecodedTextBuffer, FileMatches, MAX_ORDINARY_FILE_BYTES,
    MatchedLineInfo, OutputMode, Path, REGEX_UNSAFE_WHOLE_FILE_RE, Regex, RegexBuilder, SearchLine,
    SearchQuery, SearchQueryType, SkipReason, TextFileEncoding, analyze_rg_identity_escapes,
    decode_text_buffer, detect_utf16_bom, is_likely_binary, memmem, read_regular_file_bounded,
    utf16_len,
};
use crate::utils::trigram::{FileStamp, GramFilter, GramQuery, IndexedContents, IndexedFile};

/// Yields the number and text of each line that may match. Lines end at `\n`, less a `\r` directly
/// before it, and nothing follows a final `\n`.
///
/// `next_match(from)` returns a position that no match at or after `from` precedes.
fn candidate_lines<'c>(
    content: &'c str,
    next_match: impl Fn(usize) -> Option<usize> + 'c,
) -> impl Iterator<Item = (usize, &'c str)> {
    let bytes = content.as_bytes();
    let (mut start, mut index) = (0usize, 0usize);
    std::iter::from_fn(move || {
        let passed = bytes.get(start..next_match(start)?)?;
        if let Some(last_break) = memchr::memrchr(b'\n', passed) {
            index += memchr::memchr_iter(b'\n', passed).count();
            start += last_break + 1;
        }
        let rest = content.get(start..).filter(|rest| !rest.is_empty())?;
        let (line, taken) = match memchr::memchr(b'\n', rest.as_bytes()) {
            Some(end) => {
                let line = rest.get(..end)?;
                (line.strip_suffix('\r').unwrap_or(line), end + 1)
            }
            None => (rest, rest.len()),
        };
        start += taken;
        index += 1;
        Some((index - 1, line))
    })
}

/// Copies the matched lines and up to `around` lines on each side of them, keyed by line number.
fn excerpt(content: &str, matched: &[MatchedLineInfo], around: usize) -> BTreeMap<usize, String> {
    let mut wanted = matched.iter().map(|m| m.line_index).peekable();
    let mut lines = BTreeMap::new();
    let mut keep_to = None;
    for (index, line) in candidate_lines(content, Some) {
        while let Some(next) = wanted.next_if(|&next| next <= index + around) {
            keep_to = Some(next + around);
        }
        if keep_to.is_some_and(|to| index <= to) {
            lines.insert(index, line.to_owned());
        } else if wanted.peek().is_none() {
            break;
        }
    }
    lines
}

/// `None` means that `is_over` ended the scan.
fn multiline_match_spans(
    content: &str,
    regex: &Regex,
    is_over: &dyn Fn() -> bool,
) -> Option<Vec<(usize, usize)>> {
    let mut spans = Vec::new();
    let mut previous_end: Option<usize> = None;
    let bytes = content.as_bytes();
    for m in regex.find_iter(content) {
        if is_over() {
            return None;
        }
        let start = m.start();
        let end = m.end();
        if start == content.len() && (content.is_empty() || content.ends_with('\n')) {
            break;
        }
        if start == end {
            let adj_prev = previous_end == Some(start);
            let between_crlf = start > 0
                && bytes.get(start - 1).copied() == Some(b'\r')
                && bytes.get(start).copied() == Some(b'\n');
            if adj_prev || between_crlf {
                continue;
            }
        }
        previous_end = Some(end);
        spans.push((start, end));
    }
    Some(spans)
}

fn multiline_match_lines(
    content: &str,
    spans: Vec<(usize, usize)>,
    limit: usize,
) -> Vec<MatchedLineInfo> {
    let mut results: Vec<MatchedLineInfo> = Vec::new();
    let bytes = content.as_bytes();
    let mut line = 0usize;
    let mut line_start = 0usize;
    let mut next_break = memchr::memchr(b'\n', bytes);

    for (start, raw_end) in spans {
        let end = if raw_end > start { raw_end - 1 } else { start };
        while let Some(nb) = next_break {
            if nb >= start {
                break;
            }
            line += 1;
            line_start = nb + 1;
            next_break = memchr::memchr(b'\n', bytes.get(line_start..).unwrap_or(&[]))
                .map(|off| line_start + off);
        }
        loop {
            if results.last().is_none_or(|r| r.line_index != line) {
                let raw_line_end = next_break.unwrap_or(content.len());
                let line_end = if raw_line_end > line_start
                    && bytes.get(raw_line_end - 1).copied() == Some(b'\r')
                {
                    raw_line_end - 1
                } else {
                    raw_line_end
                };
                let line_str = content.get(line_start..line_end).unwrap_or("");
                let ms_bytes = start.saturating_sub(line_start).min(line_str.len());
                let match_end_bytes = raw_end
                    .saturating_sub(line_start)
                    .max(ms_bytes)
                    .min(line_str.len());
                let match_start = utf16_len(line_str.get(..ms_bytes).unwrap_or(""));
                let match_end = utf16_len(line_str.get(..match_end_bytes).unwrap_or(""));
                results.push(MatchedLineInfo {
                    line_index: line,
                    match_start: Some(match_start),
                    match_end: Some(match_end),
                });
            }
            if results.len() >= limit {
                return results;
            }
            let Some(nb) = next_break else {
                break;
            };
            if nb >= end {
                break;
            }
            line += 1;
            line_start = nb + 1;
            next_break = memchr::memchr(b'\n', bytes.get(line_start..).unwrap_or(&[]))
                .map(|off| line_start + off);
        }
    }
    results
}

/// `lines` holds every line of the file that `kept_matches` and their context can show.
#[optimize(speed)]
pub(super) fn build_file_matches(
    rel_file: String,
    lines: &BTreeMap<usize, String>,
    kept_matches: &[MatchedLineInfo],
    context_lines: usize,
    encoding: TextFileEncoding,
    is_generated_header: bool,
) -> FileMatches {
    let mut line_map: BTreeMap<usize, SearchLine> = BTreeMap::new();
    for m in kept_matches {
        let m_idx = m.line_index;
        let from = m_idx.saturating_sub(context_lines);
        for (&j, text) in lines.range(from..=m_idx + context_lines) {
            let ln = j + 1;
            if j == m_idx {
                match line_map.entry(ln) {
                    std::collections::btree_map::Entry::Occupied(mut occ) => {
                        let prev = occ.get_mut();
                        if !prev.is_match {
                            prev.is_match = true;
                            prev.match_start = m.match_start;
                            prev.match_end = m.match_end;
                        }
                    }
                    std::collections::btree_map::Entry::Vacant(vac) => {
                        vac.insert(SearchLine {
                            line_number: ln,
                            text: text.clone(),
                            is_match: true,
                            match_start: m.match_start,
                            match_end: m.match_end,
                        });
                    }
                }
            } else {
                line_map.entry(ln).or_insert_with(|| SearchLine {
                    line_number: ln,
                    text: text.clone(),
                    is_match: false,
                    match_start: None,
                    match_end: None,
                });
            }
        }
    }
    FileMatches {
        file: rel_file,
        lines: line_map.into_values().collect(),
        count: None,
        encoding: if encoding == TextFileEncoding::Gb18030 {
            Some(encoding)
        } else {
            None
        },
        is_generated_header,
    }
}

fn compile_search_regex(
    query_type: SearchQueryType,
    pattern: &str,
    case_sensitive: bool,
    multiline: bool,
) -> Result<(Regex, String), String> {
    let build = |pat: &str| -> Result<Regex, regex::Error> {
        RegexBuilder::new(pat)
            .case_insensitive(!case_sensitive)
            .multi_line(multiline)
            .dot_matches_new_line(multiline)
            .crlf(multiline)
            .build()
    };
    if query_type == SearchQueryType::Text {
        let escaped = regex::escape(pattern);
        let re = build(&escaped).map_err(|e| format!("Invalid regex '{pattern}': {e}"))?;
        return Ok((re, escaped));
    }
    match build(pattern) {
        Ok(re) => Ok((re, pattern.to_string())),
        Err(err) => {
            let msg = err.to_string();
            if msg
                .to_ascii_lowercase()
                .contains("unrecognized escape sequence")
            {
                let analysis = analyze_rg_identity_escapes(pattern);
                if analysis.sanitized != pattern
                    && let Ok(re) = build(&analysis.sanitized)
                {
                    return Ok((re, analysis.sanitized));
                }
            }
            Err(format!("Invalid regex '{pattern}': {err}"))
        }
    }
}

pub(super) struct ScannedFile {
    pub(super) rel_file: String,
    pub(super) lines: BTreeMap<usize, String>,
    pub(super) matched_lines: Vec<MatchedLineInfo>,
    pub(super) count: usize,
    pub(super) file_truncated: bool,
    pub(super) encoding: TextFileEncoding,
    pub(super) is_generated_header: bool,
}

#[derive(Clone)]
pub(super) struct ScanPlan {
    regex: Regex,
    whole_file_regex: Option<Regex>,
    regex_has_dollar: bool,
    context_lines: usize,
    literal_finder: Option<memmem::Finder<'static>>,
    can_raw_fmatch_fast_path: bool,
    pattern_is_ascii: bool,
    can_text_ci_precheck: bool,
    multiline: bool,
    pub(super) output_mode: OutputMode,
    pub(super) per_file_cap: usize,
    pub(super) required_grams: Option<GramQuery>,
}

pub(super) fn build_scan_plan(
    query: &SearchQuery,
    per_file_cap: usize,
    context_lines: usize,
) -> Result<ScanPlan, String> {
    let case_sensitive = query.case_sensitive != Some(false);
    let multiline = query.multiline == Some(true);
    let (regex, compiled_source) =
        compile_search_regex(query.query_type, &query.pattern, case_sensitive, multiline)?;

    let can_buf_precheck = query.query_type == SearchQueryType::Text
        && case_sensitive
        && !multiline
        && !query.pattern.is_empty()
        && !query.pattern.contains('\u{FFFD}');
    let literal_finder =
        can_buf_precheck.then(|| memmem::Finder::new(query.pattern.as_bytes()).into_owned());
    // Raw-byte FilesWithMatches fast path is only sound when a raw match guarantees a single-line
    // decoded match (no CR/LF crossing line boundaries and no BOM stripped during UTF-8 decoding).
    let can_raw_fmatch_fast_path =
        literal_finder.is_some() && !query.pattern.contains(['\n', '\r', '\u{FEFF}']);
    let pattern_is_ascii = query.pattern.is_ascii();
    let can_text_ci_precheck = query.query_type == SearchQueryType::Text
        && !case_sensitive
        && !multiline
        && !query.pattern.is_empty();
    let regex_has_dollar =
        query.query_type == SearchQueryType::Regex && query.pattern.contains('$');
    let regex_unsafe = query.query_type == SearchQueryType::Regex
        && REGEX_UNSAFE_WHOLE_FILE_RE
            .as_ref()
            .is_some_and(|re| re.is_match(&query.pattern));
    let whole_file_regex =
        if query.query_type == SearchQueryType::Regex && !multiline && !regex_unsafe {
            RegexBuilder::new(&compiled_source)
                .case_insensitive(!case_sensitive)
                .multi_line(true)
                .build()
                .ok()
        } else {
            None
        };
    let required_grams = if multiline {
        None
    } else if query.query_type == SearchQueryType::Text {
        if query.pattern.contains(['\n', '\r']) {
            None
        } else {
            GramQuery::literal(&query.pattern, case_sensitive)
        }
    } else if query.query_type == SearchQueryType::Regex {
        GramQuery::regex(&compiled_source, case_sensitive)
    } else {
        None
    };

    Ok(ScanPlan {
        regex,
        whole_file_regex,
        regex_has_dollar,
        context_lines,
        literal_finder,
        can_raw_fmatch_fast_path,
        pattern_is_ascii,
        can_text_ci_precheck,
        multiline,
        output_mode: query.output_mode,
        per_file_cap,
        required_grams,
    })
}

pub(super) enum FileContents {
    Text(Vec<u8>),
    Binary,
    /// Deleted after the search listed it.
    Gone,
}

/// One file read for scanning.
pub(super) struct ReadFile {
    pub(super) contents: FileContents,
    /// The file is still the version that the index describes.
    pub(super) unchanged: bool,
    /// An index entry for a version that the index does not describe yet.
    pub(super) fresh: Option<IndexedFile>,
    /// Bytes read from disk, binary files included.
    pub(super) bytes: usize,
}

/// Looks at the start of a large file. `None` means that it is text, which needs a full read.
pub(super) fn read_large_binary(abs_file: &Path) -> Result<Option<ReadFile>, SkipReason> {
    let head = read_regular_file_prefix(abs_file, 8192).map_err(|_| SkipReason::Unreadable)?;
    if detect_utf16_bom(&head).is_some() {
        return Err(SkipReason::Encoding);
    }
    Ok(is_likely_binary(&head).then_some(ReadFile {
        contents: FileContents::Binary,
        unchanged: false,
        fresh: None,
        bytes: head.len(),
    }))
}

/// Reads `abs_file` when it has at most `max_bytes`. `known` is the version that the index
/// describes, if any.
pub(super) fn read_scannable_file(
    abs_file: &Path,
    known: Option<FileStamp>,
    index: bool,
    max_bytes: u64,
) -> Result<ReadFile, SkipReason> {
    use std::io::ErrorKind;

    let mut read = ReadFile {
        contents: FileContents::Gone,
        unchanged: false,
        fresh: None,
        bytes: 0,
    };
    let opened = std::time::SystemTime::now();
    let (buf, _, meta) = match read_regular_file_bounded(abs_file, max_bytes) {
        Ok(data) => data,
        Err(err) => {
            return match err.kind() {
                ErrorKind::NotFound => Ok(read),
                ErrorKind::PermissionDenied => Err(SkipReason::PermissionDenied),
                ErrorKind::FileTooLarge => Err(SkipReason::TooLarge),
                _ => Err(SkipReason::Unreadable),
            };
        }
    };
    if detect_utf16_bom(&buf).is_some() {
        return Err(SkipReason::Encoding);
    }
    let is_binary = is_likely_binary(&buf);
    read.bytes = buf.len();
    // The stamp predates the read, so a write during the read or a replacement of the path leaves
    // an entry that no longer matches the file.
    if index && let Some(stamp) = FileStamp::from_metadata(&meta, opened) {
        if known.is_some_and(|known| known.proves(&stamp)) {
            read.unchanged = true;
        } else {
            let contents = if is_binary {
                IndexedContents::Binary
            } else {
                GramFilter::of_text(&buf).map_or(IndexedContents::Opaque, IndexedContents::Filter)
            };
            read.fresh = Some(IndexedFile {
                stamp: Some(stamp),
                contents,
            });
        }
    }
    read.contents = if is_binary {
        FileContents::Binary
    } else {
        FileContents::Text(buf)
    };
    Ok(read)
}

#[cfg(unix)]
#[test]
fn an_overwrite_that_restores_the_modified_time_is_read_as_a_new_version() -> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let file = tmp.path().join("data");
    let modified = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1500);
    let write = |body: &str| {
        std::fs::write(&file, body)?;
        std::fs::File::open(&file)?.set_modified(modified)
    };
    let read = |known| {
        read_scannable_file(&file, known, true, 1024)
            .map_err(|reason| std::io::Error::other(format!("{reason:?}")))
    };
    let stamp_of = |read: ReadFile| read.fresh.and_then(|fresh| fresh.stamp);

    // A version this new proves nothing yet: the next write could leave the same stamp.
    write("bar")?;
    let unsettled = stamp_of(read(None)?);
    assert!(unsettled.is_some());
    assert!(!read(unsettled)?.unchanged);

    std::thread::sleep(std::time::Duration::from_millis(300));
    let settled = stamp_of(read(unsettled)?);
    let again = read(settled)?;
    assert!(again.unchanged && again.fresh.is_none());

    write("foo")?;
    let changed = read(settled)?;
    assert!(!changed.unchanged && changed.fresh.is_some());
    assert!(matches!(changed.contents, FileContents::Text(text) if text == b"foo"));
    Ok(())
}

pub(super) enum LazyDecodedBuffer {
    Unloaded,
    Failed,
    Decoded(DecodedTextBuffer),
}

impl LazyDecodedBuffer {
    fn get_or_decode(&mut self, abs_file: &Path, buf: &[u8]) -> Option<&DecodedTextBuffer> {
        if matches!(self, Self::Unloaded) {
            let label = abs_file.display().to_string();
            *self = match decode_text_buffer(
                buf,
                &DecodeTextBufferOptions {
                    decode_utf16: false,
                    allow_legacy_encoding: true,
                    file_path: Some(&label),
                },
            ) {
                Ok(decoded) => Self::Decoded(decoded),
                Err(_) => Self::Failed,
            };
        }
        match self {
            Self::Decoded(d) => Some(d),
            Self::Unloaded | Self::Failed => None,
        }
    }
}

/// After this many matches with little text between them, a scan checks every line by itself.
const MAX_CLOSE_MATCHES: u32 = 8;
const CLOSE_BYTES: usize = 4096;

/// Search complete lines in bounded chunks. A miss hands the next line back to
/// the caller so it can check the deadline. An oversized line is scanned once.
fn next_literal_candidate(content: &str, from: usize, regex: &Regex) -> Option<usize> {
    const CHUNK_BYTES: usize = 64 * 1024;
    let rest = content.get(from..)?;
    let Some(chunk) = rest.as_bytes().get(..CHUNK_BYTES) else {
        return regex.find(rest).map(|hit| from + hit.start());
    };
    let Some(last) = memchr::memrchr(b'\n', chunk) else {
        return Some(from);
    };
    let lines = rest.get(..=last)?;
    Some(from + regex.find(lines).map_or(lines.len(), |hit| hit.start()))
}

/// Scans one file. When `is_over` ends the scan, the result is `SkipReason::LargeFileLimit`.
#[optimize(speed)]
pub(super) fn scan_file_bytes(
    abs_file: &Path,
    make_rel_file: impl FnOnce() -> String,
    buf: &[u8],
    decoded_slot: &mut LazyDecodedBuffer,
    plan: &ScanPlan,
    is_over: &dyn Fn() -> bool,
) -> Result<Option<ScannedFile>, SkipReason> {
    if let Some(ref finder) = plan.literal_finder
        && finder.find(buf).is_none()
        && (plan.pattern_is_ascii || std::str::from_utf8(buf).is_ok())
    {
        return Ok(None);
    }

    // Ultra-fast path for FilesWithMatches + safe single-line literal text:
    // if UTF-8 is valid (no GB18030 needed) and the needle is already present in `buf`,
    // we do not need to copy/decode or split lines at all.
    if plan.output_mode == OutputMode::FilesWithMatches
        && !plan.multiline
        && plan.can_raw_fmatch_fast_path
        && let Ok(raw_utf8) = std::str::from_utf8(buf)
    {
        let rel_file = make_rel_file();
        let is_generated_header = has_generated_header(&rel_file, raw_utf8);
        return Ok(Some(ScannedFile {
            rel_file,
            lines: BTreeMap::new(),
            matched_lines: vec![MatchedLineInfo {
                line_index: 0,
                match_start: Some(0),
                match_end: Some(0),
            }],
            count: 1,
            file_truncated: false,
            encoding: TextFileEncoding::Utf8,
            is_generated_header,
        }));
    }

    let decoded = decoded_slot
        .get_or_decode(abs_file, buf)
        .ok_or(SkipReason::Encoding)?;
    let content = &decoded.content;
    // A match within one line is also a match at the same place in the whole file, so the next match
    // in the file is never after the next matching line.
    // One search of a large file can take many seconds and cannot be interrupted, but a scan of its
    // lines can.
    let is_large = buf.len() as u64 > MAX_ORDINARY_FILE_BYTES;
    let whole_file_regex = if is_large {
        None
    } else if plan.can_text_ci_precheck {
        Some(&plan.regex)
    } else {
        plan.whole_file_regex
            .as_ref()
            .filter(|_| !plan.regex_has_dollar || memchr::memchr(b'\r', buf).is_none())
    };
    // A search of the whole file skips the text before the next match. It can also read to the end
    // of the file each time, when a match crosses a line or could have become longer. So after a
    // match that crosses a line, or a few matches close together, every line is checked by itself.
    let close_matches = std::cell::Cell::new(0u32);
    let next_match = |from: usize| match (&plan.literal_finder, whole_file_regex) {
        (Some(finder), _) => finder
            .find(content.as_bytes().get(from..)?)
            .map(|at| from + at),
        (None, _) if is_large && plan.can_text_ci_precheck => {
            next_literal_candidate(content, from, &plan.regex)
        }
        (None, Some(regex)) if close_matches.get() < MAX_CLOSE_MATCHES => {
            let found = regex.find_at(content, from)?;
            if memchr::memchr(b'\n', found.as_str().as_bytes()).is_some() {
                close_matches.set(MAX_CLOSE_MATCHES);
            } else if found.start() - from < CLOSE_BYTES {
                close_matches.set(close_matches.get() + 1);
            }
            Some(found.start())
        }
        (None, _) => Some(from),
    };

    let summary = matches!(
        plan.output_mode,
        OutputMode::Count | OutputMode::FilesWithMatches
    );
    let mut matched_lines: Vec<MatchedLineInfo> = Vec::new();
    let mut lines = BTreeMap::new();
    let mut count = 0usize;
    let mut file_truncated = false;

    if plan.multiline && summary {
        count = multiline_match_spans(content, &plan.regex, is_over)
            .ok_or(SkipReason::LargeFileLimit)?
            .len();
        if plan.output_mode == OutputMode::FilesWithMatches {
            count = count.min(1);
        }
    } else if plan.multiline {
        let cap = plan.per_file_cap.max(1);
        let spans = multiline_match_spans(content, &plan.regex, is_over)
            .ok_or(SkipReason::LargeFileLimit)?;
        matched_lines = multiline_match_lines(content, spans, cap.saturating_add(1));
        if matched_lines.len() > cap {
            matched_lines.truncate(cap);
            file_truncated = true;
        }
        count = matched_lines.len();
    } else if summary {
        for (_, line) in candidate_lines(content, next_match) {
            if is_over() {
                return Err(SkipReason::LargeFileLimit);
            }
            let matched = if let Some(ref f) = plan.literal_finder {
                f.find(line.as_bytes()).is_some()
            } else {
                plan.regex.is_match(line)
            };
            if matched {
                count += 1;
                if plan.output_mode == OutputMode::FilesWithMatches {
                    break;
                }
            }
        }
    } else {
        for (idx, line) in candidate_lines(content, next_match) {
            if is_over() {
                return Err(SkipReason::LargeFileLimit);
            }
            let hit: Option<(usize, usize)> = if let Some(ref f) = plan.literal_finder {
                f.find(line.as_bytes()).map(|start| {
                    let end = start + f.needle().len();
                    (start, end)
                })
            } else {
                plan.regex.find(line).map(|m| (m.start(), m.end()))
            };
            if let Some((start_b, end_b)) = hit {
                if matched_lines.len() >= plan.per_file_cap {
                    file_truncated = true;
                    break;
                }
                // No context means this is the entire excerpt. A second pass would
                // visit every line that the candidate search just skipped.
                if plan.context_lines == 0 {
                    lines.insert(idx, line.to_owned());
                }
                let ms = Some(utf16_len(line.get(..start_b).unwrap_or("")));
                let me = Some(utf16_len(line.get(..end_b).unwrap_or("")));
                matched_lines.push(MatchedLineInfo {
                    line_index: idx,
                    match_start: ms,
                    match_end: me,
                });
            }
        }
        count = matched_lines.len();
    }

    if count == 0 {
        return Ok(None);
    }
    let rel_file = make_rel_file();
    let is_generated_header = has_generated_header(&rel_file, content);
    Ok(Some(ScannedFile {
        rel_file,
        lines: if !summary && (plan.multiline || plan.context_lines > 0) {
            excerpt(content, &matched_lines, plan.context_lines)
        } else {
            lines
        },
        matched_lines,
        count,
        file_truncated,
        encoding: decoded.encoding,
        is_generated_header,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    type Shown = (Vec<(usize, String, bool)>, usize, bool);

    fn query(kind: &str, pattern: &str, case_sensitive: bool, count: bool) -> SearchQuery {
        SearchQuery {
            query_type: if kind == "text" {
                SearchQueryType::Text
            } else {
                SearchQueryType::Regex
            },
            pattern: pattern.to_owned(),
            case_sensitive: Some(case_sensitive),
            output_mode: if count {
                OutputMode::Count
            } else {
                OutputMode::Content
            },
            path: None,
            cwd: None,
            glob: None,
            file_type: None,
            multiline: None,
            enclosing: None,
            dedup: None,
            group_noisy: None,
            sort_by: None,
            context_lines: None,
            max_results: None,
        }
    }

    /// What a search must show, taken line by line without any shortcut.
    fn expected(text: &str, regex: &Regex, cap: usize, context: usize) -> Option<Shown> {
        let mut all: Vec<&str> = text.split('\n').collect();
        if all.last() == Some(&"") {
            all.pop();
        }
        let last = all.len().saturating_sub(1);
        let all: Vec<&str> = all
            .iter()
            .enumerate()
            .map(|(n, line)| {
                let ends = n < last || text.ends_with('\n');
                line.strip_suffix('\r').filter(|_| ends).unwrap_or(line)
            })
            .collect();
        let hits: Vec<usize> = (0..all.len())
            .filter(|&n| all.get(n).is_some_and(|line| regex.is_match(line)))
            .collect();
        let kept = hits.get(..cap).unwrap_or(&hits);
        let shown = all
            .iter()
            .enumerate()
            .filter(|(n, _)| kept.iter().any(|hit| n.abs_diff(*hit) <= context))
            .map(|(n, line)| (n + 1, (*line).to_owned(), kept.contains(&n)))
            .collect();
        (!hits.is_empty()).then_some((shown, hits.len(), hits.len() > cap))
    }

    #[test]
    fn large_literal_search_keeps_unicode_boundaries_and_checks_deadlines() -> Result<(), String> {
        let plan = build_scan_plan(&query("text", "kelvin", false, false), 10, 0)?;
        let mut text = "x\n".repeat(1_100_000);
        text.push_str(&"y".repeat(70_000));
        text.push_str("\u{212A}elvin\r\nKELVIN\n");
        let calls = std::cell::Cell::new(0);
        let run = |limit| {
            calls.set(0);
            scan_file_bytes(
                Path::new("f"),
                || "f".to_owned(),
                text.as_bytes(),
                &mut LazyDecodedBuffer::Unloaded,
                &plan,
                &|| {
                    calls.set(calls.get() + 1);
                    calls.get() > limit
                },
            )
        };
        assert!(matches!(run(2), Err(SkipReason::LargeFileLimit)));
        let found = run(64)
            .map_err(|e| format!("{e:?}"))?
            .ok_or("missing matches")?;
        assert_eq!(found.count, 2);
        assert_eq!(found.matched_lines[0].line_index, 1_100_000);
        assert_eq!(found.matched_lines[1].line_index, 1_100_001);
        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(3_000))]

        #[test]
        fn prop_shortcuts_show_what_a_plain_line_scan_shows(
            text in prop::collection::vec(
                prop::sample::select(vec!["ab", "B", "c ", "\u{e9}", "\n", "\n", "\r\n", "\r", " "]),
                0..24,
            ),
            pattern in prop::sample::select(vec![
                "ab", "b", "B", "^", "$", "^$", "b$", "^b", r"\bab", r"\Bb", r"a?b\s", r"\s", r"[^a]",
                "a*", "ab|c", r"b\s+c", "(?i)AB", r"c\s*$", "\u{e9}", r"\W+b", "(?s).", r"\r",
            ]),
            kind in prop::sample::select(vec!["text", "regex"]),
            case_sensitive in any::<bool>(),
            cap in 1usize..5,
            context in 0usize..3,
        ) {
            let text = text.concat();
            let plan = |count| {
                build_scan_plan(&query(kind, pattern, case_sensitive, count), cap, context)
                    .map_err(TestCaseError::fail)
            };
            let run = |plan: &ScanPlan| {
                scan_file_bytes(
                    Path::new("f"),
                    || "f".to_owned(),
                    text.as_bytes(),
                    &mut LazyDecodedBuffer::Unloaded,
                    plan,
                    &|| false,
                )
                .map_err(|reason| TestCaseError::fail(format!("{reason:?}")))
            };
            let full = plan(false)?;
            let want = expected(&text, &full.regex, cap, context);
            let got = run(&full)?.map(|file| {
                let shown = build_file_matches(
                    file.rel_file,
                    &file.lines,
                    &file.matched_lines,
                    context,
                    file.encoding,
                    file.is_generated_header,
                );
                let lines: Vec<_> = shown
                    .lines
                    .into_iter()
                    .map(|line| (line.line_number, line.text, line.is_match))
                    .collect();
                (lines, file.file_truncated)
            });
            prop_assert_eq!(
                got,
                want.clone().map(|(lines, _, truncated)| (lines, truncated)),
                "{:?} {} {:?}", text, kind, pattern
            );
            let counted = run(&plan(true)?)?.map(|file| file.count);
            prop_assert_eq!(counted, want.map(|(_, count, _)| count), "{:?} {:?}", text, pattern);
        }
    }
}

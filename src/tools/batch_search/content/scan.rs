use super::{
    BTreeMap, DecodeTextBufferOptions, DecodedTextBuffer, FileMatches, MAX_CONTENT_FILE_BYTES,
    MatchedLineInfo, NewlyIndexedTrigrams, OutputMode, Path, REGEX_UNSAFE_WHOLE_FILE_RE, Regex,
    RegexBuilder, SearchLine, SearchQuery, SearchQueryType, TextFileEncoding,
    analyze_rg_identity_escapes, decode_text_buffer, extract_conservative_regex_trigrams,
    extract_literal_query_trigrams, is_likely_binary, memmem, read_regular_file_bounded, utf16_len,
};
use crate::utils::trigram::{FileStamp, extract_with_limit};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Zero-allocation borrowed line iterator matching `split_lines_like_js`:
/// strips `\r` only immediately before `\n` and drops only a trailing empty slice after a final `\n`.
fn iter_lines_like_js(content: &str) -> impl Iterator<Item = &str> {
    let bytes = content.as_bytes();
    let mut start = 0usize;
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        if let Some(rel_nl) = memchr::memchr(b'\n', bytes.get(start..).unwrap_or(&[])) {
            let nl = start + rel_nl;
            let end = if nl > start && bytes.get(nl - 1).copied() == Some(b'\r') {
                nl - 1
            } else {
                nl
            };
            let line = content.get(start..end).unwrap_or("");
            start = nl + 1;
            Some(line)
        } else {
            done = true;
            let tail = content.get(start..).unwrap_or("");
            if tail.is_empty() { None } else { Some(tail) }
        }
    })
}

fn split_lines_like_js(content: &str) -> Vec<String> {
    iter_lines_like_js(content).map(str::to_string).collect()
}

fn multiline_match_spans(content: &str, regex: &Regex) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut previous_end: Option<usize> = None;
    let bytes = content.as_bytes();
    for m in regex.find_iter(content) {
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
    spans
}

fn multiline_match_lines(content: &str, regex: &Regex, limit: usize) -> Vec<MatchedLineInfo> {
    let mut results: Vec<MatchedLineInfo> = Vec::new();
    let bytes = content.as_bytes();
    let mut line = 0usize;
    let mut line_start = 0usize;
    let mut next_break = memchr::memchr(b'\n', bytes);

    for (start, raw_end) in multiline_match_spans(content, regex) {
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

pub(super) fn build_file_matches(
    rel_file: String,
    all_lines: &[String],
    kept_matches: &[MatchedLineInfo],
    context_lines: usize,
    encoding: TextFileEncoding,
) -> FileMatches {
    let mut line_map: BTreeMap<usize, SearchLine> = BTreeMap::new();
    for m in kept_matches {
        let m_idx = m.line_index;
        let from = m_idx.saturating_sub(context_lines);
        let to = (m_idx + context_lines).min(all_lines.len().saturating_sub(1));
        for j in from..=to {
            let ln = j + 1;
            let text = all_lines.get(j).cloned().unwrap_or_default();
            if j == m_idx {
                let already_match = line_map.get(&ln).is_some_and(|prev| prev.is_match);
                if !already_match {
                    line_map.insert(
                        ln,
                        SearchLine {
                            line_number: ln,
                            text,
                            is_match: true,
                            match_start: m.match_start,
                            match_end: m.match_end,
                        },
                    );
                }
            } else {
                line_map.entry(ln).or_insert(SearchLine {
                    line_number: ln,
                    text,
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
    pub(super) lines: Vec<String>,
    pub(super) matched_lines: Vec<MatchedLineInfo>,
    pub(super) count: usize,
    pub(super) file_truncated: bool,
    pub(super) encoding: TextFileEncoding,
}

#[derive(Clone)]
pub(super) struct ScanPlan {
    regex: Regex,
    whole_file_regex: Option<Regex>,
    regex_has_dollar: bool,
    literal_finder: Option<memmem::Finder<'static>>,
    can_raw_fmatch_fast_path: bool,
    pattern_is_ascii: bool,
    can_text_ci_precheck: bool,
    multiline: bool,
    pub(super) output_mode: OutputMode,
    pub(super) per_file_cap: usize,
    pub(super) required_trigrams: Option<Vec<u32>>,
}

pub(super) fn build_scan_plan(
    query: &SearchQuery,
    per_file_cap: usize,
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
    let required_trigrams = if multiline {
        None
    } else if query.query_type == SearchQueryType::Text {
        if query.pattern.contains(['\n', '\r']) {
            None
        } else {
            extract_literal_query_trigrams(&query.pattern, case_sensitive)
        }
    } else if query.query_type == SearchQueryType::Regex {
        extract_conservative_regex_trigrams(&compiled_source, case_sensitive)
    } else {
        None
    };

    Ok(ScanPlan {
        regex,
        whole_file_regex,
        regex_has_dollar,
        literal_finder,
        can_raw_fmatch_fast_path,
        pattern_is_ascii,
        can_text_ci_precheck,
        multiline,
        output_mode: query.output_mode,
        per_file_cap,
        required_trigrams,
    })
}

pub(super) fn read_scannable_file_bytes(
    abs_file: &Path,
    rel: Option<String>,
    indexed: Option<FileStamp>,
    remaining: &AtomicUsize,
    batch: &mut NewlyIndexedTrigrams,
) -> Result<Option<(Vec<u8>, bool)>, bool> {
    let (buf, file, meta) = match read_regular_file_bounded(abs_file, MAX_CONTENT_FILE_BYTES) {
        Ok(data) => data,
        Err(err) => {
            return match err.kind() {
                std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput => Ok(None),
                std::io::ErrorKind::PermissionDenied => Err(true),
                _ => Err(false),
            };
        }
    };
    if is_likely_binary(&buf) {
        return Ok(None);
    }
    let mut budget = remaining.load(Ordering::Relaxed);
    if (indexed.is_some() || (rel.is_some() && budget > 0))
        && let Some(stamp) = FileStamp::from_metadata(&meta)
        && file
            .metadata()
            .ok()
            .and_then(|m| FileStamp::from_metadata(&m))
            == Some(stamp)
    {
        if indexed == Some(stamp) {
            return Ok(Some((buf, true)));
        }
        if budget > 0
            && let Some(key) = rel
            && FileStamp::read(abs_file) == Some(stamp)
            && let Some(tris) = extract_with_limit(&buf, budget)
        {
            while let Some(left) = budget.checked_sub(tris.len()) {
                match remaining.compare_exchange_weak(
                    budget,
                    left,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        batch.push((key, stamp, Some(tris)));
                        break;
                    }
                    Err(current) => budget = current,
                }
            }
        }
    }
    Ok(Some((buf, false)))
}

pub(super) enum LazyDecodedBuffer {
    Unloaded,
    Failed,
    Decoded(DecodedTextBuffer),
}

#[cfg(unix)]
#[test]
fn opened_file_must_match_mask_and_fit_posting_budget() -> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let file = tmp.path().join("data");
    std::fs::write(&file, "bar")?;
    let modified = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1500);
    std::fs::File::open(&file)?.set_modified(modified)?;
    let old = FileStamp::read(&file).ok_or_else(|| std::io::Error::other("stamp"))?;
    std::fs::write(&file, "bar foo")?;
    std::fs::File::open(&file)?.set_modified(modified)?;
    let mut batch = Vec::new();
    for budget in [0, 1, 5] {
        let result = read_scannable_file_bytes(
            &file,
            Some("data".into()),
            Some(old),
            &AtomicUsize::new(budget),
            &mut batch,
        );
        assert_eq!(result, Ok(Some((b"bar foo".to_vec(), false))));
        assert_eq!(batch.len(), usize::from(budget == 5));
    }
    Ok(())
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

pub(super) fn scan_file_bytes(
    abs_file: &Path,
    rel_file: String,
    buf: &[u8],
    decoded_slot: &mut LazyDecodedBuffer,
    plan: &ScanPlan,
) -> Option<ScannedFile> {
    if let Some(ref finder) = plan.literal_finder
        && finder.find(buf).is_none()
        && (plan.pattern_is_ascii || std::str::from_utf8(buf).is_ok())
    {
        return None;
    }

    // Ultra-fast path for FilesWithMatches + safe single-line literal text:
    // if UTF-8 is valid (no GB18030 needed) and the needle is already present in `buf`,
    // we do not need to copy/decode or split lines at all.
    if plan.output_mode == OutputMode::FilesWithMatches
        && !plan.multiline
        && plan.can_raw_fmatch_fast_path
        && std::str::from_utf8(buf).is_ok()
    {
        return Some(ScannedFile {
            rel_file,
            lines: Vec::new(),
            matched_lines: vec![MatchedLineInfo {
                line_index: 0,
                match_start: Some(0),
                match_end: Some(0),
            }],
            count: 1,
            file_truncated: false,
            encoding: TextFileEncoding::Utf8,
        });
    }

    let decoded = decoded_slot.get_or_decode(abs_file, buf)?;
    let content = &decoded.content;
    if plan.can_text_ci_precheck && !plan.regex.is_match(content) {
        return None;
    }
    if let Some(wfr) = &plan.whole_file_regex
        && (!plan.regex_has_dollar || memchr::memchr(b'\r', buf).is_none())
        && !wfr.is_match(content)
    {
        return None;
    }

    let summary = matches!(
        plan.output_mode,
        OutputMode::Count | OutputMode::FilesWithMatches
    );
    let mut lines: Vec<String> = Vec::new();
    let mut matched_lines: Vec<MatchedLineInfo> = Vec::new();
    let mut count = 0usize;
    let mut file_truncated = false;

    if plan.multiline && summary {
        for _ in multiline_match_spans(content, &plan.regex) {
            count += 1;
            if plan.output_mode == OutputMode::FilesWithMatches {
                break;
            }
        }
    } else if plan.multiline {
        let cap = plan.per_file_cap.max(1);
        matched_lines = multiline_match_lines(content, &plan.regex, cap.saturating_add(1));
        if matched_lines.len() > cap {
            matched_lines.truncate(cap);
            file_truncated = true;
        }
        count = matched_lines.len();
        if count > 0 {
            lines = split_lines_like_js(content);
        }
    } else if summary {
        // Zero-allocation line scan over `&str` slices matching `split_lines_like_js` exactly.
        for line in iter_lines_like_js(content) {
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
        for (idx, line) in iter_lines_like_js(content).enumerate() {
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
        if count > 0 {
            lines = split_lines_like_js(content);
        }
    }

    if count == 0 {
        return None;
    }
    Some(ScannedFile {
        rel_file,
        lines: if summary { Vec::new() } else { lines },
        matched_lines,
        count,
        file_truncated,
        encoding: decoded.encoding,
    })
}

pub(super) fn scan_single_file(
    abs_file: &Path,
    rel_file: String,
    plan: &ScanPlan,
    rel_for_trigram: Option<String>,
    remaining: &AtomicUsize,
    newly_indexed: &mut NewlyIndexedTrigrams,
) -> Result<Option<ScannedFile>, bool> {
    let Some((buf, _)) =
        read_scannable_file_bytes(abs_file, rel_for_trigram, None, remaining, newly_indexed)?
    else {
        return Ok(None);
    };
    let mut decoded_slot = LazyDecodedBuffer::Unloaded;
    Ok(scan_file_bytes(
        abs_file,
        rel_file,
        &buf,
        &mut decoded_slot,
        plan,
    ))
}

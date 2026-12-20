use super::{
    CHECKMARK_PREFIX_RE, CHECKMARK_SUMMARY_ALLOW_PATTERN, CHECKMARK_TEST_FILE_LINE_PATTERN,
    EXIT0_TEST_HEADER_LINE_PATTERN, EXIT0_WARNING_LINE_PATTERN, HashMap, INDIVIDUAL_PASS_PROOF_RE,
    INDIVIDUAL_TEST_LINE_PATTERN, INVOCATION_BANNER_LINE_PATTERN, NODE_TEST_SUMMARY_LINE_PATTERN,
    NONZERO_SKIPPED_PATTERN, NONZERO_WARNINGS_COUNT_RE, POSITIVE_TESTS_PASSED_PATTERN,
    PYTEST_VERBOSE_PASS_PATTERN, PassSummaryCandidate, PreparedOutputKind, SKIPPED_WORD_RE,
    SOURCE_FILE_PROGRESS_PATTERN, TIMING_BREAKDOWN_LINE_PATTERN, ZERO_TESTS_RAN_PATTERN,
    ZERO_WARNINGS_LINE_PATTERN, is_green_build_or_pass_line, is_summary_line,
    is_unambiguous_test_pass_line, js_trim, re_is_match, slice_safe_chars, strip_monorepo_prefix,
    utf16_len,
};

/// Status lines of test runners around their results: cargo, pytest, Jest, Vitest and Go.
static RUNNER_STATUS_RE: std::sync::LazyLock<Option<regex::Regex>> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:Running \S+(?: \S+)? \(target[/\\]\S+\)|Doc-tests \S+",
            r"|=+ test session starts =+|platform \S+ -- Python \S+, pytest",
            r"|(?:rootdir|configfile|plugins|cachedir|testpaths): |collect(?:ed|ing) \d+ items?",
            r"|Snapshots:\s+\d+|Time:\s+[\d.]+ ?m?s|Ran all test suites",
            r"|RUN\s+v\d\S*|Start at\s+[\d:]+|Duration\s+[\d.]+m?s",
            r"|\?\s+\S+\s+\[no test files\])",
        ))
        .ok()
    });

fn is_invocation_banner_line(inner: &str) -> bool {
    re_is_match(&INVOCATION_BANNER_LINE_PATTERN, inner)
}

fn is_individual_test_case_line(inner: &str) -> bool {
    if re_is_match(&INDIVIDUAL_TEST_LINE_PATTERN, inner)
        || re_is_match(&SOURCE_FILE_PROGRESS_PATTERN, inner)
        || re_is_match(&PYTEST_VERBOSE_PASS_PATTERN, inner)
        || re_is_match(&CHECKMARK_TEST_FILE_LINE_PATTERN, inner)
    {
        return true;
    }
    if re_is_match(&CHECKMARK_PREFIX_RE, inner) {
        return !re_is_match(&CHECKMARK_SUMMARY_ALLOW_PATTERN, inner);
    }
    false
}

fn format_node_test_summary_fields(fields: &HashMap<String, String>) -> String {
    let mut parts: Vec<String> = Vec::new();
    for key in ["tests", "pass", "fail"] {
        if let Some(val) = fields.get(key) {
            parts.push(format!("{key} {val}"));
        }
    }
    for key in ["skipped", "cancelled", "todo"] {
        if let Some(val) = fields.get(key)
            && val != "0"
        {
            parts.push(format!("{key} {val}"));
        }
    }
    parts.join(" | ")
}

pub(super) fn collapse_node_test_summary_blocks(lines: &[&str]) -> Vec<PassSummaryCandidate> {
    let mut out: Vec<PassSummaryCandidate> = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let Some(&line) = lines.get(i) else {
            break;
        };
        let (prefix, inner) = strip_monorepo_prefix(line);
        let first_match = NODE_TEST_SUMMARY_LINE_PATTERN
            .as_ref()
            .and_then(|re| re.captures(inner));
        if first_match.is_none() {
            out.push(PassSummaryCandidate {
                text: line.to_owned(),
                is_node_test_summary: false,
            });
            i += 1;
            continue;
        }

        let block_start = i;
        let mut fields: HashMap<String, String> = HashMap::new();
        while i < lines.len() {
            let Some(&cur) = lines.get(i) else {
                break;
            };
            let (cur_prefix, cur_inner) = strip_monorepo_prefix(cur);
            if cur_prefix != prefix {
                break;
            }
            let Some(caps) = NODE_TEST_SUMMARY_LINE_PATTERN
                .as_ref()
                .and_then(|re| re.captures(cur_inner))
            else {
                break;
            };
            let Some(key_m) = caps.get(1) else {
                break;
            };
            let Some(val_m) = caps.get(2) else {
                break;
            };
            let key = key_m.as_str().to_owned();
            if fields.contains_key(&key) {
                break;
            }
            fields.insert(key, js_trim(val_m.as_str()).to_owned());
            i += 1;
        }

        if fields.contains_key("tests")
            && (fields.contains_key("pass") || fields.contains_key("fail"))
        {
            let formatted = format_node_test_summary_fields(&fields);
            out.push(PassSummaryCandidate {
                text: if prefix.is_empty() {
                    formatted
                } else {
                    format!("{prefix}{formatted}")
                },
                is_node_test_summary: true,
            });
        } else {
            for &raw_line in lines.get(block_start..i).unwrap_or(&[]) {
                out.push(PassSummaryCandidate {
                    text: raw_line.to_owned(),
                    is_node_test_summary: false,
                });
            }
        }
    }

    out
}

fn clean_pass_summary_line(inner: &str) -> &str {
    let bytes = inner.as_bytes();
    let mut start = 0usize;
    while bytes.get(start) == Some(&b'=') {
        start += 1;
    }
    let mut end = bytes.len();
    while end > start && bytes.get(end - 1) == Some(&b'=') {
        end -= 1;
    }
    if start < 3 {
        start = 0;
    }
    if bytes.len() - end < 3 {
        end = bytes.len();
    }
    let trimmed = js_trim(inner.get(start..end).unwrap_or(inner));
    if trimmed.is_empty() { inner } else { trimmed }
}

fn has_nonzero_warnings_count(text: &str) -> bool {
    let bytes = text.as_bytes();
    let Some(re) = NONZERO_WARNINGS_COUNT_RE.as_ref() else {
        return false;
    };
    re.find_iter(text)
        .any(|m| m.start() == 0 || !matches!(bytes.get(m.start() - 1), Some(b':' | b'0'..=b'9')))
}

fn extract_exit_zero_signals(lines: &[&str], summary_text: &str) -> Option<String> {
    let mut zero_tests_detected = false;
    let mut positive_tests_passed = false;
    let mut hidden_skipped_count = 0usize;
    let mut warning_lines: Vec<&str> = Vec::new();

    for &line in lines {
        let (_, inner) = strip_monorepo_prefix(line);
        if is_invocation_banner_line(inner) || re_is_match(&EXIT0_TEST_HEADER_LINE_PATTERN, inner) {
            continue;
        }
        if is_unambiguous_test_pass_line(inner)
            && !re_is_match(&CHECKMARK_SUMMARY_ALLOW_PATTERN, inner)
        {
            if re_is_match(&ZERO_TESTS_RAN_PATTERN, inner) {
                zero_tests_detected = true;
            } else if re_is_match(&INDIVIDUAL_PASS_PROOF_RE, inner) {
                positive_tests_passed = true;
            }
            continue;
        }

        if re_is_match(&POSITIVE_TESTS_PASSED_PATTERN, inner) {
            positive_tests_passed = true;
        }
        if re_is_match(&ZERO_TESTS_RAN_PATTERN, inner) {
            zero_tests_detected = true;
        }
        if let Some(re) = NONZERO_SKIPPED_PATTERN.as_ref() {
            for caps in re.captures_iter(inner) {
                if let Some(n) = caps
                    .get(1)
                    .or_else(|| caps.get(2))
                    .and_then(|m| m.as_str().parse::<usize>().ok())
                {
                    // Scope is not established across repeated summary lines; keep a
                    // conservative maximum instead of double-counting the same skipped tests.
                    hidden_skipped_count = hidden_skipped_count.max(n);
                }
            }
        }
        if re_is_match(&EXIT0_WARNING_LINE_PATTERN, inner)
            && !re_is_match(&ZERO_WARNINGS_LINE_PATTERN, inner)
        {
            warning_lines.push(line);
        }
    }

    let visible_summary_prefix = if utf16_len(summary_text) > 240 {
        slice_safe_chars(summary_text, 240)
    } else {
        summary_text
    };
    let mut notes: Vec<String> = Vec::new();
    if zero_tests_detected && !positive_tests_passed {
        notes.push("WARNING: 0 tests ran!".to_owned());
    }
    if hidden_skipped_count > 0 && !re_is_match(&SKIPPED_WORD_RE, visible_summary_prefix) {
        notes.push(format!("{hidden_skipped_count} skipped"));
    }
    if let Some(&first_warn) = warning_lines.first()
        && !has_nonzero_warnings_count(visible_summary_prefix)
        && !(warning_lines.len() == 1
            && re_is_match(&EXIT0_WARNING_LINE_PATTERN, visible_summary_prefix))
    {
        let sample = if utf16_len(first_warn) > 96 {
            format!("{}...", slice_safe_chars(first_warn, 93))
        } else {
            first_warn.to_owned()
        };
        let suffix = if warning_lines.len() == 1 { "" } else { "s" };
        notes.push(format!(
            "{} warning{suffix} (e.g. {sample})",
            warning_lines.len()
        ));
    }

    if notes.is_empty() {
        None
    } else {
        Some(notes.join("; "))
    }
}

pub(super) struct SummarizedPass {
    pub(super) kind: PreparedOutputKind,
    pub(super) body_text: String,
    pub(super) pass_base_text: Option<String>,
    pub(super) pass_signals: Option<String>,
}

fn finalize_pass_summary(lines: &[&str], base_summary: String) -> SummarizedPass {
    if let Some(signals) = extract_exit_zero_signals(lines, &base_summary) {
        SummarizedPass {
            kind: PreparedOutputKind::PassSummary,
            body_text: format!("{base_summary} [{signals}]"),
            pass_base_text: Some(base_summary),
            pass_signals: Some(signals),
        }
    } else {
        SummarizedPass {
            kind: PreparedOutputKind::PassSummary,
            body_text: base_summary,
            pass_base_text: None,
            pass_signals: None,
        }
    }
}

/// `true` when a line is not one of a known build, lint or test tool. Such a line is data that
/// the caller may need, so a summary alone would hide it.
fn has_unknown_line(lines: &[&str]) -> bool {
    lines.iter().any(|line| {
        let (_, inner) = strip_monorepo_prefix(line);
        !(is_invocation_banner_line(inner)
            || is_individual_test_case_line(inner)
            || is_green_build_or_pass_line(line)
            || is_summary_line(inner)
            || re_is_match(&TIMING_BREAKDOWN_LINE_PATTERN, inner)
            || re_is_match(&RUNNER_STATUS_RE, inner)
            || re_is_match(&EXIT0_TEST_HEADER_LINE_PATTERN, inner)
            || re_is_match(&EXIT0_WARNING_LINE_PATTERN, inner)
            || re_is_match(&NODE_TEST_SUMMARY_LINE_PATTERN, inner))
    })
}

fn mark_mixed(lines: &[&str], mut summary: SummarizedPass) -> SummarizedPass {
    if has_unknown_line(lines) {
        summary.kind = PreparedOutputKind::PassMixed;
    }
    summary
}

pub(super) fn summarize_passing_output(combined: &str) -> SummarizedPass {
    let lines: Vec<&str> = combined
        .split('\n')
        .map(js_trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return SummarizedPass {
            kind: PreparedOutputKind::PassEmpty,
            body_text: "OK".to_owned(),
            pass_base_text: None,
            pass_signals: None,
        };
    }

    let non_banner_lines: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !is_invocation_banner_line(strip_monorepo_prefix(l).1))
        .collect();
    if non_banner_lines.is_empty() {
        let base = if lines.len() <= 2 {
            lines.join(" | ")
        } else {
            lines.last().copied().unwrap_or("").to_owned()
        };
        return finalize_pass_summary(&lines, base);
    }

    let candidates = collapse_node_test_summary_blocks(&non_banner_lines);
    let summary_entries: Vec<&PassSummaryCandidate> = candidates
        .iter()
        .filter(|c| {
            if c.is_node_test_summary {
                return true;
            }
            let (_, inner) = strip_monorepo_prefix(&c.text);
            !re_is_match(&TIMING_BREAKDOWN_LINE_PATTERN, inner)
                && !is_individual_test_case_line(inner)
                && is_summary_line(inner)
        })
        .collect();

    if let Some(&last) = summary_entries.last() {
        if last.is_node_test_summary {
            let prev = if summary_entries.len() >= 2 {
                summary_entries.get(summary_entries.len() - 2).copied()
            } else {
                None
            };
            let base = if let Some(p) = prev
                && p.is_node_test_summary
            {
                format!("{} | {}", p.text, last.text)
            } else {
                last.text.clone()
            };
            return mark_mixed(&lines, finalize_pass_summary(&lines, base));
        }
        let start = summary_entries.len().saturating_sub(2);
        let picked: Vec<String> = summary_entries
            .get(start..)
            .unwrap_or(&[])
            .iter()
            .map(|entry| {
                let (prefix, inner) = strip_monorepo_prefix(&entry.text);
                let cleaned = clean_pass_summary_line(inner);
                if prefix.is_empty() {
                    cleaned.to_owned()
                } else {
                    format!("{prefix}{cleaned}")
                }
            })
            .collect();
        return mark_mixed(&lines, finalize_pass_summary(&lines, picked.join(" | ")));
    }

    let (base, kind) = if candidates.len() <= 2 {
        let all: Vec<&str> = candidates.iter().map(|c| c.text.as_str()).collect();
        (all.join(" | "), PreparedOutputKind::PassSummary)
    } else {
        let last = candidates.last().map_or("", |c| c.text.as_str());
        (last.to_owned(), PreparedOutputKind::PassData)
    };
    SummarizedPass {
        kind,
        ..finalize_pass_summary(&lines, base)
    }
}

pub(super) fn get_tail_lines(text: &str, count: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let start = lines.len().saturating_sub(count);
    lines.get(start..).unwrap_or(&[]).join("\n")
}

use super::{
    ALWAYS_NOISE_LINE_PATTERNS, BENIGN_TRAILING_KEYWORD_RE, BENIGN_ZERO_COUNT_LEADING_CORE_RE,
    BENIGN_ZERO_COUNT_TRAILING_CORE_RE, CHECKMARK_BUILD_SUMMARY_RE, CHECKMARK_NON_EMPTY_RE, Cow,
    ERROR_BULLET_EXCLUDE_RE, ERROR_BULLET_RE, ERROR_LINE_MAIN_RE, FAIL_GLYPH_RE,
    FOLD_DANGER_TOKEN_PATTERN, GREEN_BUILD_OR_PASS_PATTERNS, JSON_INFO_LOG_ERROR_RE,
    JSON_INFO_LOG_PATTERNS, MIN_FOLD_RUN_LINES, MONOREPO_PREFIX_PATTERN, PROTECTED_TAIL_LINES,
    PYTEST_ROOT_CAUSE_LINE_PATTERN, ROOT_CAUSE_HEADER_PATTERN, SUMMARY_DURATION_SUFFIX_RE,
    SUMMARY_LABEL_COUNT_RE, SUMMARY_LINE_MAIN_RE, UNAMBIGUOUS_TEST_PASS_OTHER_PATTERNS,
    ZERO_INDEXED_ENTITY_RE, floor_boundary, is_js_whitespace, js_trim, re_is_match,
    re_set_is_match, slice_safe_chars, utf16_len,
};

fn is_valid_trailing_zero_suffix(rest: &str) -> bool {
    let trimmed = rest.trim_start_matches(is_js_whitespace);
    let Some(first) = trimmed.as_bytes().first().copied() else {
        return true;
    };
    if matches!(first, b',' | b';' | b')' | b']' | b'|') {
        return true;
    }
    if first == b'.' {
        return !trimmed.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
    }
    // `0` is a word char, so `\b` before a keyword requires at least one whitespace char.
    if rest.len() == trimmed.len() {
        return false;
    }
    re_is_match(&BENIGN_TRAILING_KEYWORD_RE, trimmed)
}

#[test]
fn benign_counts_accept_unicode_separators() {
    for line in ["no error", "no\u{a0}error"] {
        assert_eq!(strip_benign_zero_counts(line).trim(), "");
    }
}

fn contains_ascii_no_word(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i + 2 < bytes.len() {
        if bytes[i].eq_ignore_ascii_case(&b'n')
            && bytes[i + 1].eq_ignore_ascii_case(&b'o')
            && (i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_'))
        {
            return true;
        }
        i += 1;
    }
    false
}

pub(super) fn strip_benign_zero_counts(line: &str) -> Cow<'_, str> {
    if memchr::memchr(b'0', line.as_bytes()).is_none() && !contains_ascii_no_word(line) {
        return Cow::Borrowed(line);
    }
    let after_leading = if let Some(re) = BENIGN_ZERO_COUNT_LEADING_CORE_RE.as_ref() {
        let mut out = String::new();
        let mut last = 0usize;
        let mut changed = false;
        for m in re.find_iter(line) {
            let rest = line.get(m.end()..).unwrap_or("");
            let valid_end = rest.chars().next().is_none_or(|ch| {
                is_js_whitespace(ch) || matches!(ch, ',' | ';' | '.' | ')' | ']' | '|')
            });
            if !valid_end {
                continue;
            }
            let prefix_start = floor_boundary(line, m.start().saturating_sub(24));
            let prefix = line.get(prefix_start..m.start()).unwrap_or("");
            if re_is_match(&ZERO_INDEXED_ENTITY_RE, prefix) {
                continue;
            }
            if !changed {
                out.reserve(line.len());
                changed = true;
            }
            out.push_str(line.get(last..m.start()).unwrap_or(""));
            out.push(' ');
            last = m.end();
        }
        if changed {
            out.push_str(line.get(last..).unwrap_or(""));
            Cow::Owned(out)
        } else {
            Cow::Borrowed(line)
        }
    } else {
        Cow::Borrowed(line)
    };

    let Some(re) = BENIGN_ZERO_COUNT_TRAILING_CORE_RE.as_ref() else {
        return after_leading;
    };
    let src = after_leading.as_ref();
    let mut out = String::new();
    let mut last = 0usize;
    let mut changed = false;
    for m in re.find_iter(src) {
        let is_paren = m.as_str().ends_with(')');
        if !is_paren {
            let rest = src.get(m.end()..).unwrap_or("");
            if !is_valid_trailing_zero_suffix(rest) {
                continue;
            }
        }
        if !changed {
            out.reserve(src.len());
            changed = true;
        }
        out.push_str(src.get(last..m.start()).unwrap_or(""));
        out.push(' ');
        last = m.end();
    }
    if changed {
        out.push_str(src.get(last..).unwrap_or(""));
        Cow::Owned(out)
    } else {
        after_leading
    }
}

pub(super) fn matches_error_line_pattern(cleaned: &str) -> bool {
    if re_is_match(&ERROR_LINE_MAIN_RE, cleaned) {
        return true;
    }
    if let Some(re) = ERROR_BULLET_RE.as_ref()
        && let Some(caps) = re.captures(cleaned)
        && let Some(m) = caps.get(1)
    {
        return !re_is_match(&ERROR_BULLET_EXCLUDE_RE, m.as_str());
    }
    false
}

pub(super) fn is_root_cause_header_line(line: &str) -> bool {
    re_is_match(&ROOT_CAUSE_HEADER_PATTERN, line)
        || re_is_match(&PYTEST_ROOT_CAUSE_LINE_PATTERN, line)
}

pub(super) fn is_error_line(line: &str) -> bool {
    let cleaned = strip_benign_zero_counts(line);
    matches_error_line_pattern(&cleaned)
}

pub(super) fn has_fold_danger_token(line: &str) -> bool {
    let cleaned = strip_benign_zero_counts(line);
    matches_error_line_pattern(&cleaned) || re_is_match(&FOLD_DANGER_TOKEN_PATTERN, &cleaned)
}

pub(super) fn is_failure_noise_line(line: &str) -> bool {
    if re_set_is_match(&ALWAYS_NOISE_LINE_PATTERNS, line) {
        return true;
    }
    if re_set_is_match(&JSON_INFO_LOG_PATTERNS, line) {
        let cleaned = strip_benign_zero_counts(line);
        return !re_is_match(&JSON_INFO_LOG_ERROR_RE, &cleaned);
    }
    false
}

pub(super) fn is_summary_line(inner: &str) -> bool {
    if re_is_match(&SUMMARY_LINE_MAIN_RE, inner) {
        return true;
    }
    if let Some(re) = SUMMARY_LABEL_COUNT_RE.as_ref() {
        for m in re.find_iter(inner) {
            let rest = inner.get(m.end()..).unwrap_or("");
            if !re_is_match(&SUMMARY_DURATION_SUFFIX_RE, rest) {
                return true;
            }
        }
    }
    false
}

pub(super) fn strip_monorepo_prefix(line: &str) -> (String, &str) {
    let Some(m) = MONOREPO_PREFIX_PATTERN
        .as_ref()
        .and_then(|re| re.find(line))
    else {
        return (String::new(), line);
    };
    let inner = js_trim(line.get(m.end()..).unwrap_or(""));
    if inner.is_empty() {
        return (String::new(), line);
    }
    let prefix = format!("{} ", m.as_str().trim_end_matches(is_js_whitespace));
    (prefix, inner)
}

pub(super) fn is_unambiguous_test_pass_line(trimmed: &str) -> bool {
    if trimmed.is_empty() || re_is_match(&FAIL_GLYPH_RE, trimmed) {
        return false;
    }
    if re_is_match(&CHECKMARK_NON_EMPTY_RE, trimmed)
        && !re_is_match(&CHECKMARK_BUILD_SUMMARY_RE, trimmed)
    {
        return true;
    }
    re_set_is_match(&UNAMBIGUOUS_TEST_PASS_OTHER_PATTERNS, trimmed)
}

pub(super) fn is_green_build_or_pass_line(line: &str) -> bool {
    let trimmed = js_trim(line);
    if trimmed.is_empty() {
        return false;
    }
    if is_unambiguous_test_pass_line(trimmed) {
        return true;
    }

    let (prefix, inner) = strip_monorepo_prefix(trimmed);
    if !prefix.is_empty() && is_unambiguous_test_pass_line(inner) {
        return true;
    }

    if has_fold_danger_token(trimmed) {
        return false;
    }

    if re_set_is_match(&GREEN_BUILD_OR_PASS_PATTERNS, trimmed) {
        return true;
    }

    if !prefix.is_empty() {
        if inner == "Done" {
            return true;
        }
        return re_set_is_match(&GREEN_BUILD_OR_PASS_PATTERNS, inner);
    }

    false
}

fn format_last_collapsed_preview(line: &str) -> String {
    let trimmed = js_trim(line);
    if utf16_len(trimmed) <= 120 {
        return trimmed.to_owned();
    }
    format!("{}...", slice_safe_chars(trimmed, 117))
}

pub(super) fn fold_green_build_phase_lines(lines: Vec<String>) -> (Vec<String>, usize) {
    let foldable_end = lines.len().saturating_sub(PROTECTED_TAIL_LINES);
    if foldable_end < MIN_FOLD_RUN_LINES {
        return (lines, 0);
    }

    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut collapsed_lines = 0usize;
    let mut i = 0usize;

    while i < foldable_end {
        let Some(cur_line) = lines.get(i) else {
            break;
        };
        if !is_green_build_or_pass_line(cur_line) {
            out.push(cur_line.clone());
            i += 1;
            continue;
        }

        let start = i;
        let mut last_green = i;
        let mut green_count = 1usize;
        i += 1;

        while i < foldable_end {
            let Some(cur) = lines.get(i) else {
                break;
            };
            if is_green_build_or_pass_line(cur) {
                last_green = i;
                green_count += 1;
                i += 1;
            } else if js_trim(cur).is_empty() {
                i += 1;
            } else {
                break;
            }
        }

        if green_count >= MIN_FOLD_RUN_LINES {
            let run_len = last_green - start + 1;
            let last_line = lines.get(last_green).map_or("", String::as_str);
            let placeholder = format!(
                "... (collapsed {run_len} build/pass lines; last: {})",
                format_last_collapsed_preview(last_line)
            );
            let mut original_run_chars = run_len - 1;
            for line in lines.get(start..=last_green).unwrap_or(&[]) {
                original_run_chars += utf16_len(line);
            }
            if utf16_len(&placeholder) < original_run_chars {
                out.push(placeholder);
                collapsed_lines += run_len;
            } else {
                for line in lines.get(start..=last_green).unwrap_or(&[]) {
                    out.push(line.clone());
                }
            }
        } else {
            for line in lines.get(start..=last_green).unwrap_or(&[]) {
                out.push(line.clone());
            }
        }
        i = last_green + 1;
    }

    for line in lines.get(foldable_end..).unwrap_or(&[]) {
        out.push(line.clone());
    }

    (out, collapsed_lines)
}

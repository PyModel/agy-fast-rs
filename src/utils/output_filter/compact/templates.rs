use super::{
    Cow, ERROR_LINE_MAIN_RE, LazyLock, PROTECTED_TAIL_LINES, Regex, is_root_cause_header_line,
    re_is_match,
};

static TEMPLATE_TS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?(?-u:\b)|(?-u:\b)\d{2}:\d{2}:\d{2}(?:\.\d+)?(?-u:\b)").ok()
});
static TEMPLATE_UUID_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i-u:\b)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}(?-u:\b)")
        .ok()
});
static TEMPLATE_HEX_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i-u:\b)0x[0-9a-f]+(?-u:\b)|(?i-u:\b)[0-9a-f]{8,}(?-u:\b)").ok()
});
static TEMPLATE_DUR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)\d+(?:\.\d+)?(?:ns|us|µs|ms|s|m)(?-u:\b)").ok());
static TEMPLATE_NUM_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)\d+(?:\.\d+)*(?-u:\b)").ok());
static TEMPLATE_SOURCE_PATH_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|[\s(\[])[^\s:\[\]()]+:\d+(?::\d+)?(?:\b|:|\s|$)").ok());

fn normalize_log_template(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let s1 = TEMPLATE_TS_RE
        .as_ref()
        .map_or(Cow::Borrowed(trimmed), |r| r.replace_all(trimmed, "<TS>"));
    let s2 = TEMPLATE_UUID_RE
        .as_ref()
        .map_or(Cow::Borrowed(s1.as_ref()), |r| r.replace_all(&s1, "<UUID>"));
    let s3 = TEMPLATE_HEX_RE
        .as_ref()
        .map_or(Cow::Borrowed(s2.as_ref()), |r| r.replace_all(&s2, "<HEX>"));
    let s4 = TEMPLATE_DUR_RE
        .as_ref()
        .map_or(Cow::Borrowed(s3.as_ref()), |r| r.replace_all(&s3, "<DUR>"));
    match TEMPLATE_NUM_RE.as_ref() {
        Some(r) => r.replace_all(&s4, "<NUM>").into_owned(),
        None => s4.into_owned(),
    }
}

fn is_protected_from_template_fold(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.starts_with("... (collapsed ")
        || trimmed.starts_with("... (folded ")
        || trimmed.starts_with("... [truncated")
    {
        return true;
    }
    is_root_cause_header_line(trimmed)
        || re_is_match(&TEMPLATE_SOURCE_PATH_RE, trimmed)
        || re_is_match(&ERROR_LINE_MAIN_RE, trimmed)
}

/// Linear repetitive log template folder: normalizes volatile tokens (`<TS>`, `<UUID>`, `<HEX>`,
/// `<DUR>`, `<NUM>`) and folds repeating 2..=6-line blocks (>= 3 reps) and >= 4-line runs while
/// preserving root causes, `file:line` diagnostics, protected tail lines, and never expanding length.
#[must_use]
pub fn fold_repetitive_log_templates(lines: Vec<String>) -> (Vec<String>, usize) {
    const MIN_BLOCK_PERIOD: usize = 2;
    const MAX_BLOCK_PERIOD: usize = 6;
    const MIN_BLOCK_REPS: usize = 3;
    const MIN_SINGLE_RUN: usize = 4;
    const MAX_SCAN_LINES: usize = 20_000;

    if lines.len() <= PROTECTED_TAIL_LINES + MIN_SINGLE_RUN || lines.len() > MAX_SCAN_LINES {
        return (lines, 0);
    }
    let fold_end = lines.len().saturating_sub(PROTECTED_TAIL_LINES);
    let templates: Vec<Option<String>> = lines
        .iter()
        .take(fold_end)
        .map(|l| (!is_protected_from_template_fold(l)).then(|| normalize_log_template(l)))
        .collect();

    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut folded_count = 0usize;
    let mut i = 0usize;
    while i < fold_end {
        let Some(cur_tpl) = templates.get(i).and_then(Option::as_deref) else {
            if let Some(line) = lines.get(i) {
                out.push(line.clone());
            }
            i += 1;
            continue;
        };

        // 1. Check repeating single-line template run (>= 4 consecutive matching lines).
        let mut single_end = i + 1;
        while single_end < fold_end
            && templates
                .get(single_end)
                .and_then(Option::as_deref)
                .is_some_and(|t| t == cur_tpl)
        {
            single_end += 1;
        }
        let run_len = single_end - i;
        if run_len >= MIN_SINGLE_RUN {
            let omitted = run_len - 1;
            let first_line = lines.get(i).map_or("", String::as_str);
            let marker = format!("... (folded {omitted} similar lines)");
            let orig_bytes: usize = lines
                .get(i..single_end)
                .unwrap_or(&[])
                .iter()
                .map(|l| l.len() + 1)
                .sum();
            if first_line.len() + 1 + marker.len() + 1 < orig_bytes {
                out.push(first_line.to_owned());
                out.push(marker);
                folded_count += omitted;
                i = single_end;
                continue;
            }
        }

        // 2. Check repeating multi-line block (period 2..=6, >= 3 consecutive reps).
        let mut matched_block: Option<(usize, usize)> = None;
        for period in MIN_BLOCK_PERIOD..=MAX_BLOCK_PERIOD {
            if i + period * MIN_BLOCK_REPS > fold_end {
                break;
            }
            let block_valid =
                (0..period).all(|k| templates.get(i + k).and_then(Option::as_ref).is_some());
            if !block_valid {
                continue;
            }
            let mut reps = 1usize;
            while i + (reps + 1) * period <= fold_end {
                let matches_next = (0..period).all(|k| {
                    templates.get(i + k).and_then(Option::as_ref)
                        == templates
                            .get(i + reps * period + k)
                            .and_then(Option::as_ref)
                });
                if !matches_next {
                    break;
                }
                reps += 1;
            }
            if reps >= MIN_BLOCK_REPS {
                matched_block = Some((period, reps));
                break;
            }
        }
        if let Some((period, reps)) = matched_block {
            let total_lines = period * reps;
            let omitted_lines = total_lines - period;
            let marker = format!(
                "... (folded {} repeated {period}-line blocks; {omitted_lines} lines)",
                reps - 1
            );
            let first_bytes: usize = lines
                .get(i..i + period)
                .unwrap_or(&[])
                .iter()
                .map(|l| l.len() + 1)
                .sum();
            let orig_bytes: usize = lines
                .get(i..i + total_lines)
                .unwrap_or(&[])
                .iter()
                .map(|l| l.len() + 1)
                .sum();
            if first_bytes + marker.len() + 1 < orig_bytes {
                out.extend_from_slice(lines.get(i..i + period).unwrap_or(&[]));
                out.push(marker);
                folded_count += omitted_lines;
                i += total_lines;
                continue;
            }
        }

        if let Some(line) = lines.get(i) {
            out.push(line.clone());
        }
        i += 1;
    }

    if folded_count == 0 {
        return (lines, 0);
    }
    out.extend_from_slice(lines.get(fold_end..).unwrap_or(&[]));
    (out, folded_count)
}

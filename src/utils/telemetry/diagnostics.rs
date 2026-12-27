//! Producer-specific diagnostics shared by live classification and legacy reads.
//! Only trust complete headers and failure details. Paths can contain error keywords.

pub(super) fn known_failure(tool: &str, lower: &str) -> Option<&'static str> {
    if let Some(detail) = lower.strip_prefix("error: ") {
        let detail = if tool == "run_checks" && detail.starts_with("commands[") {
            let (index, rest) = detail.strip_prefix("commands[")?.split_once("].")?;
            index.parse::<usize>().ok()?;
            rest
        } else {
            detail
        };
        return cwd_failure(detail);
    }
    if tool != "apply_edits" {
        return None;
    }
    if let Some(validation) = lower.strip_prefix("validation failed (0 files modified):") {
        let first = validation.trim_start().strip_prefix("- ")?;
        return cwd_failure(first);
    }
    if ![
        "atomic edit aborted (",
        "edit aborted (",
        "partial dry-run (",
        "partial edit applied (",
    ]
    .iter()
    .any(|header| lower.starts_with(header))
    {
        return None;
    }
    let failed = lower
        .split_once("\n\napplied")
        .map_or(lower, |(errors, _)| errors);
    if failed.contains(": expectedrev mismatch") {
        return Some("rev_mismatch");
    }
    let mut code = None;
    for line in failed.lines() {
        let Some((index, detail)) = line
            .rsplit_once(" hunk #")
            .and_then(|(_, rest)| rest.split_once(": "))
        else {
            continue;
        };
        if index.parse::<usize>().is_err() {
            continue;
        }
        if detail.starts_with("target matched ")
            || detail.starts_with("target has overlapping matches")
        {
            return Some("hunk_ambiguous");
        }
        code = Some("hunk_miss");
    }
    code
}

fn cwd_failure(detail: &str) -> Option<&'static str> {
    if detail.starts_with("cannot access cwd:") {
        return Some("cwd_inaccessible");
    }
    let (field, reason) = detail.split_once(' ')?;
    if !matches!(field, "cwd" | "'cwd'" | "'verify.cwd'") {
        return None;
    }
    match reason.split_once(':')?.0 {
        "does not exist" | "directory does not exist" | "directory not found" => {
            Some("cwd_not_found")
        }
        "is not a directory" => Some("cwd_not_directory"),
        "is inaccessible" => Some("cwd_inaccessible"),
        _ => None,
    }
}

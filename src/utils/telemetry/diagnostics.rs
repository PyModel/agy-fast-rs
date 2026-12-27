//! Producer-specific diagnostics shared by live classification and legacy reads.
//! Only trust complete headers and failure details. Paths can contain error keywords.

pub(super) fn known_failure(tool: &str, lower: &str) -> Option<&'static str> {
    if let Some(detail) = lower.strip_prefix("error: ") {
        // These rejections occur before any operation runs. Match the producer
        // and leading field only, so paths and command output cannot supply it.
        let rejected = match tool {
            "batch_search" => detail.starts_with("'queries' supports at most "),
            "run_checks" => detail.starts_with("'commands' supports at most "),
            "apply_edits" => detail.starts_with("'edits' supports at most "),
            "read_slices" => {
                detail.starts_with("provide at least one entry in ")
                    || detail.starts_with("limits exceeded (max ")
            }
            "quick_outline" => {
                detail.starts_with("provide at least one file path in ")
                    || detail.starts_with("limit exceeded (max ")
            }
            _ => false,
        };
        if rejected
            || detail
                .starts_with("'cwd' is required because this host did not report a workspace root")
        {
            return Some("protocol_error");
        }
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
        return validation
            .trim_start()
            .lines()
            .filter_map(|line| line.strip_prefix("- "))
            .find_map(|line| {
                if line.starts_with("'verify.cwd' escapes workspace cwd (") && line.contains("): ")
                    || line.contains(": refusing to write outside workspace cwd (")
                        && (line.ends_with(").")
                            || line.ends_with("if cross-workspace writes are intentional"))
                {
                    Some("outside_cwd")
                } else {
                    cwd_failure(line)
                }
            });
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
    let mut code = None;
    // Stored summaries have just the header and first bullet. Raw replies may
    // include retry instructions, multiple bullets and successful file names.
    for line in failed.lines().filter_map(|line| {
        line.strip_prefix("- ")
            .or_else(|| line.split_once("): - ").map(|(_, bullet)| bullet))
    }) {
        if line.ends_with(": expectedrev mismatch")
            || line.ends_with(": expectedrev mismatch; re-read the file before retrying")
        {
            return Some("rev_mismatch");
        }
        if line.ends_with(": refusing to follow symlink")
            || line
                .ends_with(": dangling symlink already exists (set overwrite: true to replace it)")
        {
            code.get_or_insert("symlink_blocked");
        } else if overlapping_hunks(line) {
            code.get_or_insert("hunk_miss");
        } else if let Some((index, detail)) = line
            .rsplit_once(" hunk #")
            .and_then(|(_, rest)| rest.split_once(' '))
            && index.trim_end_matches(':').parse::<usize>().is_ok()
        {
            if detail.starts_with("target matched ")
                || detail.starts_with("target has overlapping matches")
            {
                code = Some("hunk_ambiguous");
            } else if detail.starts_with("target text not found")
                || detail.starts_with("target not found")
                || detail.starts_with("startline ")
            {
                code.get_or_insert("hunk_miss");
            }
        }
    }
    code
}

fn overlapping_hunks(line: &str) -> bool {
    let Some((_, hunks)) = line.rsplit_once(": hunk #") else {
        return false;
    };
    let Some((first, rest)) = hunks.split_once(" and hunk #") else {
        return false;
    };
    let Some((second, location)) = rest.split_once(" overlap near line ") else {
        return false;
    };
    let Some((number, hint)) = location.split_once('.') else {
        return false;
    };
    [first, second, number]
        .iter()
        .all(|n| n.parse::<usize>().is_ok())
        && (hint.is_empty() || hint.starts_with(" combine them into one hunk"))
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

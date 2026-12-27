use super::{
    DEFAULT_MAX_FILE_BYTES, DecodeTextBufferOptions, ErrorKind, IndexMap, MergedFileEdit,
    NormalizedFileEdit, Path, PathBuf, PlannedWrite, apply_spans_preserving_mixed_eol,
    build_compact_diff_for_create, build_compact_diff_for_hunk_plans, canonicalize_target_path,
    count_lines, decode_text_buffer, format_did_you_mean_suffix_sync, format_io_stat_error, fs,
    has_utf8_bom, is_git_internal_path, is_path_within_dir, js_trim, metadata_mode,
    plan_hunks_for_content, read_overwrite_original, read_text_file_sync, rel_display_path,
    resolve_path,
};

fn changed_exports(before: &str, after: &str) -> bool {
    fn signatures(text: &str) -> impl Iterator<Item = &str> {
        text.lines()
            .map(str::trim_start)
            .filter(|line| {
                line.starts_with("pub ")
                    || line.starts_with("export ")
                    || line.starts_with("public ")
                    || line
                        .strip_prefix("func ")
                        .and_then(|s| s.chars().next())
                        .is_some_and(char::is_uppercase)
            })
            .map(|line| line.split_once('{').map_or(line, |(sig, _)| sig).trim_end())
    }
    signatures(before).ne(signatures(after))
}

fn check_rev(item: &MergedFileEdit, text: Option<&str>) -> Result<(), String> {
    if let Some(expected) = &item.expected_rev
        && text.map(crate::utils::revision::content_rev).as_ref() != Some(expected)
    {
        return Err(format!(
            "{}: expectedRev mismatch; re-read the file before retrying",
            item.rel_path
        ));
    }
    Ok(())
}

// Prefer the most actionable cause across files, independent of input order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum PlanFailure {
    Other,
    Symlink,
    HunkMiss,
    Ambiguous,
    InvalidHunk,
    Revision,
    InvalidBatch,
    OutsideCwd,
}

impl PlanFailure {
    pub(super) fn record(self) {
        crate::utils::telemetry::record_edit_failure(match self {
            Self::InvalidBatch | Self::InvalidHunk => "protocol_error",
            Self::OutsideCwd => "outside_cwd",
            Self::Revision => "rev_mismatch",
            Self::Ambiguous => "hunk_ambiguous",
            Self::HunkMiss => "hunk_miss",
            Self::Symlink => "symlink_blocked",
            Self::Other => "tool_error",
        });
    }
}

pub(super) fn plan_edits(
    normalized_edits: Vec<NormalizedFileEdit>,
    base_cwd_plan: &Path,
    canonical_base_cwd_plan: &Path,
    allow_outside_cwd: bool,
    include_diff: bool,
) -> (Vec<PlannedWrite>, Vec<String>, PlanFailure, usize) {
    let mut merged_by_path: IndexMap<PathBuf, MergedFileEdit> = IndexMap::new();
    let mut failure = PlanFailure::InvalidBatch;
    let mut validation_errors: Vec<String> = Vec::new();

    for (i, entry) in normalized_edits.into_iter().enumerate() {
        let Some(ref path_str) = entry.path else {
            validation_errors.push(format!("edits[{i}]: 'path' must be a non-empty string"));
            for msg in entry.entry_errors {
                validation_errors.push(format!("edits[{i}]: {msg}"));
            }
            for (h_idx, msg) in entry.hunk_alias_errors {
                validation_errors.push(format!("edits[{i}] hunk #{}: {msg}", h_idx + 1));
            }
            continue;
        };
        if js_trim(path_str).is_empty() {
            validation_errors.push(format!("edits[{i}]: 'path' must be a non-empty string"));
            for msg in entry.entry_errors {
                validation_errors.push(format!("edits[{i}]: {msg}"));
            }
            for (h_idx, msg) in entry.hunk_alias_errors {
                validation_errors.push(format!("edits[{i}] hunk #{}: {msg}", h_idx + 1));
            }
            continue;
        }

        let abs_path = resolve_path(path_str, Some(base_cwd_plan));
        let write_target_path = canonicalize_target_path(&abs_path);
        let rel_path = rel_display_path(base_cwd_plan, &abs_path);

        if !entry.entry_errors.is_empty() {
            for msg in entry.entry_errors {
                validation_errors.push(format!("{rel_path}: {msg}"));
            }
            continue;
        }
        if !entry.hunk_alias_errors.is_empty() {
            for (h_idx, msg) in entry.hunk_alias_errors {
                validation_errors.push(format!("{rel_path} hunk #{}: {msg}", h_idx + 1));
            }
            continue;
        }
        if !allow_outside_cwd
            && (!is_path_within_dir(&abs_path, base_cwd_plan)
                || !is_path_within_dir(&write_target_path, canonical_base_cwd_plan))
        {
            failure = PlanFailure::OutsideCwd;
            validation_errors.push(format!(
                    "{rel_path}: refusing to write outside workspace cwd ({}). Pass the target project's 'cwd' explicitly, or set AGY_FAST_ALLOW_OUTSIDE_CWD=1 if cross-workspace writes are intentional",
                    base_cwd_plan.display()
                ));
            continue;
        }
        if is_git_internal_path(&abs_path.to_string_lossy())
            || is_git_internal_path(&write_target_path.to_string_lossy())
        {
            validation_errors.push(format!(
                "{rel_path}: refusing to modify Git internal metadata path (.git)"
            ));
            continue;
        }

        let has_create = entry.create.is_some();
        let has_hunks = entry.hunks.as_ref().is_some_and(|h| !h.is_empty());
        if !has_create && !has_hunks {
            validation_errors.push(format!(
                "{rel_path}: must specify either non-empty 'hunks' or 'create'"
            ));
            continue;
        }
        if has_create && has_hunks {
            validation_errors.push(format!(
                "{rel_path}: cannot specify both 'create' and 'hunks' on the same entry"
            ));
            continue;
        }

        let merge_key = write_target_path.clone();

        if let Some(existing) = merged_by_path.get_mut(&merge_key) {
            if let Some(rev) = entry.expected_rev {
                if existing.expected_rev.as_ref().is_some_and(|r| r != &rev) {
                    validation_errors.push(format!("{rel_path}: conflicting expectedRev values"));
                    continue;
                }
                existing.expected_rev = Some(rev);
            }
            if has_create || existing.create.is_some() {
                validation_errors.push(format!(
                    "{rel_path}: duplicate entries cannot mix 'create' with other edits"
                ));
                continue;
            }
            if let Some(new_hunks) = entry.hunks {
                existing.hunks.extend(new_hunks);
            }
        } else {
            merged_by_path.insert(
                merge_key,
                MergedFileEdit {
                    expected_rev: entry.expected_rev,
                    abs_path,
                    write_target_path,
                    rel_path,
                    create: entry.create,
                    overwrite: entry.overwrite.unwrap_or(false),
                    hunks: entry.hunks.unwrap_or_default(),
                },
            );
        }
    }

    if !validation_errors.is_empty() {
        return (Vec::new(), validation_errors, failure, 0);
    }

    // Phase 1: validate and plan every file in memory
    let mut failure = PlanFailure::Other;
    let mut plans: Vec<PlannedWrite> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for item in merged_by_path.values() {
        if let Some(ref create_text) = item.create {
            let mut exists = false;
            let mut original_buffer: Option<Vec<u8>> = None;
            let mut original_mode: Option<u32> = None;
            let mut original_symlink_target: Option<PathBuf> = None;

            match fs::symlink_metadata(&item.write_target_path) {
                Ok(lst) if lst.file_type().is_symlink() => {
                    match fs::metadata(&item.write_target_path) {
                        Ok(st) => {
                            if st.is_dir() {
                                errors
                                    .push(format!("{}: target path is a directory", item.rel_path));
                                continue;
                            }
                            exists = true;
                            if !item.overwrite {
                                errors.push(format!(
                                    "{}: file already exists (set overwrite: true to replace it)",
                                    item.rel_path
                                ));
                                continue;
                            }
                            original_mode = Some(metadata_mode(&st));
                            match read_overwrite_original(
                                &item.write_target_path,
                                st.len(),
                                &item.rel_path,
                            ) {
                                Ok(buf) => original_buffer = Some(buf),
                                Err(err) => {
                                    errors.push(err);
                                    continue;
                                }
                            }
                        }
                        Err(stat_err) if stat_err.kind() == ErrorKind::NotFound => {
                            exists = true;
                            if !item.overwrite {
                                failure = failure.max(PlanFailure::Symlink);
                                errors.push(format!(
                                        "{}: dangling symlink already exists (set overwrite: true to replace it)",
                                        item.rel_path
                                    ));
                                continue;
                            }
                            match fs::read_link(&item.write_target_path) {
                                Ok(target) => original_symlink_target = Some(target),
                                Err(e) => {
                                    errors.push(format!("{}: {e}", item.rel_path));
                                    continue;
                                }
                            }
                        }
                        Err(stat_err) => {
                            errors.push(format!("{}: {stat_err}", item.rel_path));
                            continue;
                        }
                    }
                }
                Ok(_) => match fs::metadata(&item.write_target_path) {
                    Ok(st) => {
                        if st.is_dir() {
                            errors.push(format!("{}: target path is a directory", item.rel_path));
                            continue;
                        }
                        exists = true;
                        if !item.overwrite {
                            errors.push(format!(
                                "{}: file already exists (set overwrite: true to replace it)",
                                item.rel_path
                            ));
                            continue;
                        }
                        original_mode = Some(metadata_mode(&st));
                        match read_overwrite_original(
                            &item.write_target_path,
                            st.len(),
                            &item.rel_path,
                        ) {
                            Ok(buf) => original_buffer = Some(buf),
                            Err(err) => {
                                errors.push(err);
                                continue;
                            }
                        }
                    }
                    Err(e) => {
                        errors.push(format!("{}: {e}", item.rel_path));
                        continue;
                    }
                },
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => {
                    errors.push(format!("{}: {e}", item.rel_path));
                    continue;
                }
            }

            let original_had_bom = original_buffer.as_deref().is_some_and(has_utf8_bom);
            let decoded = original_buffer.as_deref().and_then(|buf| {
                decode_text_buffer(
                    buf,
                    &DecodeTextBufferOptions {
                        decode_utf16: false,
                        allow_legacy_encoding: true,
                        file_path: Some(&item.rel_path),
                    },
                )
                .ok()
            });
            let original_text = decoded.as_ref().map(|text| text.content.as_str());
            if let Err(error) = check_rev(item, original_text) {
                failure = PlanFailure::Revision;
                errors.push(error);
                continue;
            }
            let old_lines = original_text.map_or_else(
                || {
                    original_buffer
                        .as_deref()
                        .map_or(0, |buf| count_lines(&String::from_utf8_lossy(buf)))
                },
                count_lines,
            );
            let new_content = if original_had_bom && !create_text.starts_with('\u{feff}') {
                format!("\u{feff}{create_text}")
            } else {
                create_text.clone()
            };
            let is_no_op = exists
                && original_symlink_target.is_none()
                && original_buffer.as_deref() == Some(new_content.as_bytes());
            let create_body = create_text.strip_prefix('\u{feff}').unwrap_or(create_text);
            let new_lines = count_lines(create_body);
            let diff_text = if include_diff && !is_no_op {
                let norm_body = create_body.replace("\r\n", "\n");
                build_compact_diff_for_create(
                    &item.rel_path,
                    original_buffer.as_deref(),
                    &norm_body,
                )
            } else {
                None
            };
            let line_delta = if is_no_op {
                0
            } else {
                isize::try_from(new_lines).unwrap_or(0) - isize::try_from(old_lines).unwrap_or(0)
            };
            plans.push(PlannedWrite {
                api_impact: original_text.is_some_and(|s| changed_exports(s, create_body)),
                abs_path: item.abs_path.clone(),
                write_target_path: item.write_target_path.clone(),
                rel_path: item.rel_path.clone(),
                existed: exists,
                original_buffer,
                original_mode,
                original_symlink_target,
                new_content,
                hunk_count: 1,
                line_delta,
                created: !exists,
                is_no_op,
                shifted_hunks: Vec::new(),
                diff_text,
            });
            continue;
        }

        // Existing file hunks
        if let Err(err) = fs::metadata(&item.write_target_path) {
            let (msg, is_enoent) = format_io_stat_error(&err, &item.write_target_path);
            let hint = if is_enoent {
                format_did_you_mean_suffix_sync(&item.abs_path, base_cwd_plan, false)
            } else {
                String::new()
            };
            errors.push(format!("{}: {msg}{hint}", item.rel_path));
            continue;
        }
        let file_data = match read_text_file_sync(
            &item.write_target_path,
            DEFAULT_MAX_FILE_BYTES,
            false,
            false,
        ) {
            Ok(d) => d,
            Err(msg) => {
                if msg.starts_with("File is not valid UTF-8 (detected gb18030") {
                    errors.push(format!(
                            "{}: File is not valid UTF-8 (detected gb18030 / legacy encoding); refusing to modify to prevent silent encoding corruption (convert to UTF-8 first or rewrite the whole file with create + overwrite: true)",
                            item.rel_path
                        ));
                } else if msg.starts_with("File is not valid UTF-8") {
                    errors.push(format!(
                            "{}: file is not valid UTF-8 (hunk edits would corrupt non-UTF-8 bytes; convert to UTF-8 first or rewrite the whole file with create + overwrite: true)",
                            item.rel_path
                        ));
                } else {
                    errors.push(format!("{}: {msg}", item.rel_path));
                }
                continue;
            }
        };
        if std::str::from_utf8(&file_data.raw_buffer).is_err() {
            errors.push(format!(
                    "{}: file is not valid UTF-8 (hunk edits would corrupt non-UTF-8 bytes; convert to UTF-8 first or rewrite the whole file with create + overwrite: true)",
                    item.rel_path
                ));
            continue;
        }

        let normalized_original = file_data.content.replace("\r\n", "\n");
        if let Err(error) = check_rev(item, Some(&file_data.content)) {
            failure = PlanFailure::Revision;
            errors.push(error);
            continue;
        }
        let planned =
            match plan_hunks_for_content(&normalized_original, &item.hunks, &item.rel_path) {
                Ok(planned) => planned,
                Err((cause, details)) => {
                    failure = failure.max(cause);
                    errors.extend(details);
                    continue;
                }
            };

        let normalized_unchanged = planned.new_normalized == normalized_original;
        let mut new_content = String::new();
        let mut is_no_op = normalized_unchanged;
        if !normalized_unchanged {
            let final_content = if file_data.mixed_eol {
                apply_spans_preserving_mixed_eol(
                    &file_data.content,
                    &planned.spans,
                    &normalized_original,
                )
            } else if file_data.eol == "\r\n" {
                planned.new_normalized.replace('\n', "\r\n")
            } else if planned.new_normalized.contains("\r\n") {
                // Keep literal CRs distinct from adjacent LF newlines on the next normalized read.
                planned.new_normalized.replace("\r\n", "\r\r\n")
            } else {
                planned.new_normalized.clone()
            };
            new_content = if file_data.has_bom && !final_content.starts_with('\u{feff}') {
                format!("\u{feff}{final_content}")
            } else {
                final_content
            };
            is_no_op = new_content.as_bytes() == file_data.raw_buffer.as_slice();
        }

        let line_delta = if normalized_unchanged {
            0
        } else {
            isize::try_from(count_lines(&planned.new_normalized)).unwrap_or(0)
                - isize::try_from(count_lines(&normalized_original)).unwrap_or(0)
        };
        let diff_text = if include_diff && !is_no_op {
            let d = build_compact_diff_for_hunk_plans(
                &item.rel_path,
                &normalized_original,
                &planned.spans,
            );
            (!d.is_empty()).then_some(super::diff::Preview::Full(d))
        } else {
            None
        };

        plans.push(PlannedWrite {
            api_impact: !is_no_op && changed_exports(&normalized_original, &planned.new_normalized),
            abs_path: item.abs_path.clone(),
            write_target_path: item.write_target_path.clone(),
            rel_path: item.rel_path.clone(),
            existed: true,
            original_buffer: Some(file_data.raw_buffer),
            original_mode: Some(file_data.mode),
            original_symlink_target: None,
            new_content,
            hunk_count: planned.applied_matches,
            line_delta,
            created: false,
            is_no_op,
            shifted_hunks: planned.shifted_hunks,
            diff_text,
        });
    }
    (plans, errors, failure, merged_by_path.len())
}

use crate::utils::output_filter::{
    TruncateMode, compute_water_fill_budgets, fit_sections_to_byte_budget,
    render_prepared_compact_command_output, truncate_with_byte_notice, truncate_with_notice,
};
use crate::utils::utf16::{slice_safe_chars, slice_utf8_bytes, utf16_len};

use super::helpers::{
    floor_ratio, format_cmd_header_prefix, format_not_run_block, shrink_pass_blocks,
    truncate_head_tail_bytes, truncate_head_tail_chars,
};
use super::prepare::PreparedCheckRender;
use super::{CheckRunOutcome, FullPreparedEntry, HydrateState, RenderedCheckOutput};

const FULL_MODE_TIP: &str = "\nTip: omit outputMode (defaults to \"compact\") for pass/fail checks to preserve failure logs.";

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper splitting full-mode rendering from compact-mode rendering"
)]
fn render_full_blocks(
    fp_entries: &[FullPreparedEntry],
    avail_chars: usize,
    avail_bytes: usize,
    body_budget: usize,
    body_byte_budget: usize,
    failed_count: usize,
    not_run_count: usize,
    has_passing_output_in_full_mode: bool,
) -> (Vec<String>, bool, bool) {
    enum RawEntry {
        NotRun {
            block: String,
            char_size: usize,
            byte_size: usize,
        },
        Stop {
            header_line: String,
            full_block: String,
            char_size: usize,
            byte_size: usize,
        },
        Done {
            passed: bool,
            is_collapsed_pass: bool,
            echo_cmd: String,
            header_line: String,
            raw_body: String,
            full_block: String,
            char_size: usize,
            byte_size: usize,
        },
    }

    let full_mode_tip_chars = utf16_len(FULL_MODE_TIP);
    let full_mode_tip_bytes = FULL_MODE_TIP.len();
    let mut truncated = false;
    let mut full_mode_truncated = false;

    let initial_raw: Vec<RawEntry> = fp_entries
        .iter()
        .map(|entry| match entry {
            FullPreparedEntry::NotRun { spec } => {
                let block = format_not_run_block(spec, avail_chars, failed_count, not_run_count);
                RawEntry::NotRun {
                    char_size: utf16_len(&block),
                    byte_size: block.len(),
                    block,
                }
            }
            FullPreparedEntry::FailFastStop {
                header_line,
                full_block,
                char_size,
                byte_size,
                ..
            } => RawEntry::Stop {
                header_line: header_line.clone(),
                full_block: full_block.clone(),
                char_size: *char_size,
                byte_size: *byte_size,
            },
            FullPreparedEntry::Completed {
                passed,
                is_collapsed_pass,
                echo_cmd,
                header_line,
                raw_body,
                full_block,
                char_size,
                byte_size,
            } => RawEntry::Done {
                passed: *passed,
                is_collapsed_pass: *is_collapsed_pass,
                echo_cmd: echo_cmd.clone(),
                header_line: header_line.clone(),
                raw_body: raw_body.clone(),
                full_block: full_block.clone(),
                char_size: *char_size,
                byte_size: *byte_size,
            },
        })
        .collect();

    let entry_sizes = |e: &RawEntry| -> (usize, usize) {
        match e {
            RawEntry::NotRun {
                char_size,
                byte_size,
                ..
            }
            | RawEntry::Stop {
                char_size,
                byte_size,
                ..
            }
            | RawEntry::Done {
                char_size,
                byte_size,
                ..
            } => (*char_size, *byte_size),
        }
    };
    let initial_raw_chars: usize = initial_raw.iter().map(|e| entry_sizes(e).0).sum();
    let initial_raw_bytes: usize = initial_raw.iter().map(|e| entry_sizes(e).1).sum();
    let overflow_chars = initial_raw_chars > avail_chars;
    let overflow_bytes = initial_raw_bytes > avail_bytes;
    let needs_collapse = overflow_chars || overflow_bytes;
    let failures: Vec<bool> = initial_raw
        .iter()
        .map(|e| matches!(e, RawEntry::Done { passed: false, .. }))
        .collect();
    let has_full_failure = failures.iter().any(|&f| f);

    let raw_entries: Vec<RawEntry> = if needs_collapse {
        initial_raw
            .into_iter()
            .enumerate()
            .map(|(idx, e)| match e {
                RawEntry::Stop {
                    header_line,
                    full_block,
                    ..
                } => {
                    let raw_body = match fp_entries.get(idx) {
                        Some(FullPreparedEntry::FailFastStop { raw_body, .. }) => raw_body.as_str(),
                        _ => "",
                    };
                    let compact_line = format!("{header_line}: {raw_body}");
                    if compact_line != full_block {
                        truncated = true;
                    }
                    RawEntry::Stop {
                        char_size: utf16_len(&compact_line),
                        byte_size: compact_line.len(),
                        header_line,
                        full_block: compact_line,
                    }
                }
                RawEntry::Done {
                    passed: true,
                    echo_cmd,
                    header_line,
                    raw_body,
                    full_block,
                    char_size,
                    byte_size,
                    is_collapsed_pass,
                } if has_full_failure => {
                    let has_output = raw_body != "(no output)";
                    let compact_body = if has_output {
                        format!("passed ({} B output collapsed)", raw_body.len())
                    } else {
                        "passed (no output)".to_string()
                    };
                    let compact_pass = format!("{header_line}: {compact_body}");
                    let cp_chars = utf16_len(&compact_pass);
                    let cp_bytes = compact_pass.len();
                    if cp_chars < char_size
                        || (overflow_bytes && !overflow_chars && cp_bytes < byte_size)
                    {
                        truncated = true;
                        if has_output {
                            full_mode_truncated = true;
                        }
                        RawEntry::Done {
                            passed: true,
                            is_collapsed_pass: true,
                            echo_cmd,
                            header_line,
                            raw_body: compact_body,
                            full_block: compact_pass,
                            char_size: cp_chars,
                            byte_size: cp_bytes,
                        }
                    } else {
                        RawEntry::Done {
                            passed: true,
                            is_collapsed_pass,
                            echo_cmd,
                            header_line,
                            raw_body,
                            full_block,
                            char_size,
                            byte_size,
                        }
                    }
                }
                other => other,
            })
            .collect()
    } else {
        initial_raw
    };

    let total_raw_chars: usize = raw_entries.iter().map(|e| entry_sizes(e).0).sum();
    let total_raw_bytes: usize = raw_entries.iter().map(|e| entry_sizes(e).1).sum();
    let will_truncate_full =
        full_mode_truncated || total_raw_chars > avail_chars || total_raw_bytes > avail_bytes;
    let can_reserve_full_tip = will_truncate_full
        && has_passing_output_in_full_mode
        && body_budget >= 400 + full_mode_tip_chars
        && body_byte_budget >= 400 + full_mode_tip_bytes;
    let reserve_tip_chars = if can_reserve_full_tip {
        full_mode_tip_chars
    } else {
        0
    };
    let reserve_tip_bytes = if can_reserve_full_tip {
        full_mode_tip_bytes
    } else {
        0
    };

    let allocate_full_budget = |sizes: &[usize], budget: usize| -> Vec<usize> {
        if !has_full_failure || !needs_collapse {
            return compute_water_fill_budgets(sizes, budget);
        }
        let demand: usize = sizes
            .iter()
            .enumerate()
            .filter(|&(i, _)| failures.get(i).copied().unwrap_or(false))
            .map(|(_, &s)| s)
            .sum();
        let reserve = demand.min(floor_ratio(budget, 0.6));
        let other_sizes: Vec<usize> = sizes
            .iter()
            .enumerate()
            .map(|(i, &s)| {
                if failures.get(i).copied().unwrap_or(false) {
                    0
                } else {
                    s
                }
            })
            .collect();
        let other_caps = compute_water_fill_budgets(&other_sizes, budget.saturating_sub(reserve));
        let capped: Vec<usize> = sizes
            .iter()
            .enumerate()
            .map(|(i, &s)| {
                if failures.get(i).copied().unwrap_or(false) {
                    s
                } else {
                    other_caps.get(i).copied().unwrap_or(0)
                }
            })
            .collect();
        compute_water_fill_budgets(&capped, budget)
    };

    let sizes_c: Vec<usize> = raw_entries.iter().map(|e| entry_sizes(e).0).collect();
    let sizes_b: Vec<usize> = raw_entries.iter().map(|e| entry_sizes(e).1).collect();
    let full_char_budgets =
        allocate_full_budget(&sizes_c, avail_chars.saturating_sub(reserve_tip_chars));
    let full_byte_budgets =
        allocate_full_budget(&sizes_b, avail_bytes.saturating_sub(reserve_tip_bytes));

    let blocks = raw_entries
        .into_iter()
        .enumerate()
        .map(|(idx, entry)| {
            let char_share = full_char_budgets.get(idx).copied().unwrap_or(0);
            let byte_share = full_byte_budgets.get(idx).copied().unwrap_or(0);
            let fit = |text: &str| {
                slice_utf8_bytes(slice_safe_chars(text, char_share), byte_share).to_string()
            };
            match entry {
                RawEntry::NotRun { block, .. } => {
                    if has_full_failure {
                        fit(&block)
                    } else {
                        block
                    }
                }
                RawEntry::Stop {
                    header_line,
                    full_block,
                    char_size,
                    byte_size,
                } => {
                    if char_size <= char_share && byte_size <= byte_share {
                        full_block
                    } else {
                        truncated = true;
                        full_mode_truncated = true;
                        fit(&header_line)
                    }
                }
                RawEntry::Done {
                    passed,
                    is_collapsed_pass,
                    echo_cmd,
                    header_line,
                    raw_body,
                    full_block,
                    char_size,
                    byte_size,
                } => {
                    if char_size <= char_share && byte_size <= byte_share {
                        return full_block;
                    }
                    truncated = true;
                    full_mode_truncated = true;
                    if is_collapsed_pass || (has_full_failure && passed) {
                        return fit(&header_line);
                    }
                    let mut prefix =
                        format_cmd_header_prefix(&header_line, &echo_cmd, char_share, byte_share);
                    if failures.get(idx).copied().unwrap_or(false) {
                        let header_chars = char_share
                            .saturating_sub(utf16_len(&raw_body).min(char_share / 2).min(120));
                        let header_bytes =
                            byte_share.saturating_sub(raw_body.len().min(byte_share / 2).min(120));
                        if utf16_len(&prefix) > header_chars || prefix.len() > header_bytes {
                            prefix = format!(
                                "{}\n",
                                slice_utf8_bytes(
                                    slice_safe_chars(&header_line, header_chars.saturating_sub(1)),
                                    header_bytes.saturating_sub(1),
                                )
                            );
                        }
                    }
                    let allowed_chars = char_share.saturating_sub(utf16_len(&prefix));
                    let allowed_bytes = byte_share.saturating_sub(prefix.len());
                    let mut body = raw_body;
                    if body.len() > allowed_bytes {
                        body = truncate_head_tail_bytes(&body, allowed_bytes);
                    }
                    if utf16_len(&body) > allowed_chars {
                        body = truncate_head_tail_chars(&body, allowed_chars);
                    }
                    format!("{prefix}{body}")
                }
            }
        })
        .collect();

    (blocks, truncated, full_mode_truncated)
}

fn render_compact_blocks(
    prep: &PreparedCheckRender,
    outcomes: &[CheckRunOutcome],
    avail_chars: usize,
    avail_bytes: usize,
) -> (Vec<String>, Vec<(usize, String)>, bool) {
    let mut blocks: Vec<String> = vec![String::new(); outcomes.len()];
    let mut fail_rendered: Vec<(usize, String)> = Vec::new();
    let mut truncated = false;

    let mut not_run_chars = 0usize;
    let mut not_run_bytes = 0usize;
    let mut pass_chars = 0usize;
    let mut pass_bytes = 0usize;

    for (i, o) in outcomes.iter().enumerate() {
        if o.result.is_none() && !o.skipped_by_fail_fast {
            let block =
                format_not_run_block(&o.spec, avail_chars, prep.failed_count, prep.not_run_count);
            not_run_chars += utf16_len(&block);
            not_run_bytes += block.len();
            if let Some(slot) = blocks.get_mut(i) {
                *slot = block;
            }
        }
    }

    for p in &prep.compact_pass_prepared {
        if p.truncated {
            truncated = true;
        }
        pass_chars += utf16_len(&p.full_block);
        pass_bytes += p.full_block.len();
        if let Some(slot) = blocks.get_mut(p.index) {
            slot.clone_from(&p.full_block);
        }
    }

    let avail_after_nr_chars = avail_chars.saturating_sub(not_run_chars);
    let avail_after_nr_bytes = avail_bytes.saturating_sub(not_run_bytes);

    if !prep.compact_fail_prepared.is_empty() {
        let raw_fail_pool_chars = avail_after_nr_chars.saturating_sub(pass_chars);
        let raw_fail_pool_bytes = avail_after_nr_bytes.saturating_sub(pass_bytes);

        if !prep.compact_pass_prepared.is_empty() {
            let total_fail_demand_chars: usize = prep
                .compact_fail_prepared
                .iter()
                .map(|f| utf16_len(&f.pass1_block))
                .sum();
            let total_fail_demand_bytes: usize = prep
                .compact_fail_prepared
                .iter()
                .map(|f| f.pass1_block.len())
                .sum();
            let max_fail_ceil_c = floor_ratio(avail_after_nr_chars, 0.85);
            let max_fail_ceil_b = floor_ratio(avail_after_nr_bytes, 0.85);
            let min_each_c: usize = prep
                .compact_fail_prepared
                .iter()
                .map(|f| utf16_len(&f.header).min(120) + utf16_len(&f.pass1_body).min(160))
                .sum();
            let min_each_b: usize = prep
                .compact_fail_prepared
                .iter()
                .map(|f| f.header.len().min(120) + f.pass1_body.len().min(160))
                .sum();
            let fail_floor_c =
                max_fail_ceil_c.min(min_each_c.max(floor_ratio(avail_after_nr_chars, 0.6)));
            let fail_floor_b =
                max_fail_ceil_b.min(min_each_b.max(floor_ratio(avail_after_nr_bytes, 0.6)));
            let desired_fail_c = total_fail_demand_chars.min(fail_floor_c);
            let desired_fail_b = total_fail_demand_bytes.min(fail_floor_b);

            if raw_fail_pool_chars < desired_fail_c || raw_fail_pool_bytes < desired_fail_b {
                let pass_pool_c =
                    avail_after_nr_chars.saturating_sub(raw_fail_pool_chars.max(desired_fail_c));
                let pass_pool_b =
                    avail_after_nr_bytes.saturating_sub(raw_fail_pool_bytes.max(desired_fail_b));
                let (pc, pb, pt) = shrink_pass_blocks(
                    &prep.compact_pass_prepared,
                    pass_pool_c,
                    pass_pool_b,
                    &mut blocks,
                );
                pass_chars = pc;
                pass_bytes = pb;
                if pt {
                    truncated = true;
                }
            }
        }

        let fail_pool_chars = avail_after_nr_chars.saturating_sub(pass_chars);
        let fail_pool_bytes = avail_after_nr_bytes.saturating_sub(pass_bytes);
        let fail_sizes_c: Vec<usize> = prep
            .compact_fail_prepared
            .iter()
            .map(|e| utf16_len(&e.pass1_block))
            .collect();
        let fail_sizes_b: Vec<usize> = prep
            .compact_fail_prepared
            .iter()
            .map(|e| e.pass1_block.len())
            .collect();
        let char_block_budgets = compute_water_fill_budgets(&fail_sizes_c, fail_pool_chars);
        let byte_block_budgets = compute_water_fill_budgets(&fail_sizes_b, fail_pool_bytes);

        for (j, entry) in prep.compact_fail_prepared.iter().enumerate() {
            if entry.pass1_truncated {
                truncated = true;
            }
            let block_char_budget = char_block_budgets.get(j).copied().unwrap_or(0);
            let block_byte_budget = byte_block_budgets.get(j).copied().unwrap_or(0);
            if utf16_len(&entry.pass1_block) <= block_char_budget
                && entry.pass1_block.len() <= block_byte_budget
            {
                if let Some(slot) = blocks.get_mut(entry.index) {
                    slot.clone_from(&entry.pass1_block);
                }
                fail_rendered.push((j, entry.pass1_body.clone()));
                continue;
            }

            let effective_header = format_cmd_header_prefix(
                &entry.badge_line,
                &entry.echo_cmd,
                block_char_budget,
                block_byte_budget,
            );
            let allowed_body_chars = block_char_budget.saturating_sub(utf16_len(&effective_header));
            let allowed_body_bytes = block_byte_budget.saturating_sub(effective_header.len());
            let pass1_body_chars = utf16_len(&entry.pass1_body);
            let pass1_body_bytes = entry.pass1_body.len();
            if pass1_body_chars <= allowed_body_chars && pass1_body_bytes <= allowed_body_bytes {
                if let Some(slot) = blocks.get_mut(entry.index) {
                    *slot = format!("{effective_header}{}", entry.pass1_body);
                }
                fail_rendered.push((j, entry.pass1_body.clone()));
                continue;
            }

            truncated = true;
            #[expect(
                clippy::cast_precision_loss,
                reason = "bytes-per-char density estimate"
            )]
            let bytes_per_char =
                (pass1_body_bytes as f64 / pass1_body_chars.max(1) as f64).max(1.0);
            let mut target_chars =
                allowed_body_chars.min(floor_ratio(allowed_body_bytes, 1.0 / bytes_per_char));
            let mut compacted_body = if target_chars > 0 {
                render_prepared_compact_command_output(&entry.prepared, target_chars).text
            } else {
                String::new()
            };

            for _ in 0..4 {
                if target_chars <= 1 {
                    break;
                }
                let cur_bytes = compacted_body.len();
                if cur_bytes <= allowed_body_bytes {
                    break;
                }
                let basis_chars = target_chars.min(utf16_len(&compacted_body));
                if basis_chars <= 1 {
                    compacted_body =
                        render_prepared_compact_command_output(&entry.prepared, 1).text;
                    break;
                }
                #[expect(clippy::cast_precision_loss, reason = "byte-budget convergence ratio")]
                let factor = (allowed_body_bytes as f64 / cur_bytes as f64) * 0.98;
                target_chars = floor_ratio(basis_chars, factor).min(basis_chars - 1).max(1);
                compacted_body =
                    render_prepared_compact_command_output(&entry.prepared, target_chars).text;
            }

            if compacted_body.len() > allowed_body_bytes {
                compacted_body = truncate_head_tail_bytes(&compacted_body, allowed_body_bytes);
            }
            if utf16_len(&compacted_body) > allowed_body_chars {
                compacted_body = truncate_head_tail_chars(&compacted_body, allowed_body_chars);
            }

            if let Some(slot) = blocks.get_mut(entry.index) {
                *slot = format!("{effective_header}{compacted_body}");
            }
            fail_rendered.push((j, compacted_body));
        }
    } else if !prep.compact_pass_prepared.is_empty()
        && (pass_chars > avail_after_nr_chars || pass_bytes > avail_after_nr_bytes)
    {
        let (_, _, pt) = shrink_pass_blocks(
            &prep.compact_pass_prepared,
            avail_after_nr_chars,
            avail_after_nr_bytes,
            &mut blocks,
        );
        if pt {
            truncated = true;
        }
    }

    (blocks, fail_rendered, truncated)
}

pub(super) fn render_check_output(
    prep: &PreparedCheckRender,
    outcomes: &[CheckRunOutcome],
    separator: &str,
    target_max_chars: usize,
    target_max_bytes: usize,
) -> RenderedCheckOutput {
    let summary_hdr_chars = utf16_len(&prep.summary_header);
    let summary_hdr_bytes = prep.summary_header.len();
    let total_sep_chars = separator.len() * outcomes.len().saturating_sub(1);
    let total_sep_bytes = total_sep_chars;
    let full_mode_tip_chars = utf16_len(FULL_MODE_TIP);
    let full_mode_tip_bytes = FULL_MODE_TIP.len();

    let body_budget = target_max_chars.saturating_sub(summary_hdr_chars + separator.len());
    let body_byte_budget = target_max_bytes.saturating_sub(summary_hdr_bytes + separator.len());
    let avail_chars = body_budget.saturating_sub(total_sep_chars);
    let avail_bytes = body_byte_budget.saturating_sub(total_sep_bytes);

    let (blocks, fail_rendered, mut truncated, full_mode_truncated) =
        if let Some(ref fp_entries) = prep.full_prepared {
            let (blocks, trunc, full_trunc) = render_full_blocks(
                fp_entries,
                avail_chars,
                avail_bytes,
                body_budget,
                body_byte_budget,
                prep.failed_count,
                prep.not_run_count,
                prep.has_passing_output_in_full_mode,
            );
            (blocks, Vec::new(), trunc, full_trunc)
        } else {
            let (blocks, fails, trunc) =
                render_compact_blocks(prep, outcomes, avail_chars, avail_bytes);
            (blocks, fails, trunc, false)
        };

    let append_full_tip = prep.is_full_mode
        && full_mode_truncated
        && prep.has_passing_output_in_full_mode
        && body_budget >= 400 + full_mode_tip_chars
        && body_byte_budget >= 400 + full_mode_tip_bytes;
    let non_empty_blocks: Vec<String> = blocks.iter().filter(|b| !b.is_empty()).cloned().collect();
    let raw_joined = non_empty_blocks.join(separator);
    let fitted_blocks = fit_sections_to_byte_budget(
        &non_empty_blocks,
        if append_full_tip {
            body_budget.saturating_sub(full_mode_tip_chars)
        } else {
            body_budget
        },
        Some(if append_full_tip {
            body_byte_budget.saturating_sub(full_mode_tip_bytes)
        } else {
            body_byte_budget
        }),
        separator,
        TruncateMode::HeadTail,
    );
    if fitted_blocks != raw_joined {
        truncated = true;
    }
    let mut assembled = format!("{}{separator}{fitted_blocks}", prep.summary_header);
    if append_full_tip
        && utf16_len(&assembled) + full_mode_tip_chars <= target_max_chars
        && assembled.len() + full_mode_tip_bytes <= target_max_bytes
    {
        assembled.push_str(FULL_MODE_TIP);
    } else if let Some(tip) = prep.clean_usage_tip
        && !truncated
        && body_budget >= 400 + utf16_len(tip)
        && body_byte_budget >= 400 + tip.len()
        && utf16_len(&assembled) + utf16_len(tip) <= target_max_chars
        && assembled.len() + tip.len() <= target_max_bytes
    {
        assembled.push_str(tip);
    }

    let mut text = truncate_with_notice(&assembled, target_max_chars);
    if text != assembled {
        truncated = true;
    }
    let byte_capped = truncate_with_byte_notice(&text, target_max_bytes);
    if byte_capped != text {
        truncated = true;
    }
    text = byte_capped;
    if utf16_len(&text) > target_max_chars {
        let char_clamped = truncate_with_notice(&text, target_max_chars);
        if char_clamped != text {
            truncated = true;
        }
        text = char_clamped;
    }
    if text.len() > target_max_bytes {
        let hard = slice_utf8_bytes(&text, target_max_bytes).to_string();
        if hard != text {
            truncated = true;
        }
        text = hard;
    }

    let hydrate_state = (!prep.is_full_mode
        && !fail_rendered.is_empty()
        && fitted_blocks == raw_joined
        && text == assembled)
        .then_some(HydrateState {
            blocks,
            fail_rendered,
            target_max_chars,
            target_max_bytes,
        });

    RenderedCheckOutput {
        text,
        truncated,
        body_budget,
        body_byte_budget,
        hydrate_state,
    }
}

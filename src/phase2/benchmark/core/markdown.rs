use super::analyze_helpers::{
    evaluate_benchmark_diagnostics, format_commas_u64, format_diagnostics_markdown, pct,
};
use super::types::{
    BenchmarkMetrics, CacheMissAttribution, CompareLabels, UsageSplitMetrics, u64_to_f64,
};

fn format_run_checks_hygiene_cell(m: &BenchmarkMetrics) -> String {
    let rc = tool_cnt(m, "run_checks");
    if rc == 0 {
        return "-".to_string();
    }
    let has_full_split = m.run_checks_full_mode_calls > 0
        && (m.run_checks_full_mode_build_test_calls > 0
            || m.run_checks_full_mode_readonly_calls > 0);
    let full_pct = pct(u64_to_f64(m.run_checks_full_mode_calls) / u64_to_f64(rc));
    let full_detail = if has_full_split {
        format!(
            "{full_pct}; check:{}, info:{}",
            m.run_checks_full_mode_build_test_calls, m.run_checks_full_mode_readonly_calls
        )
    } else {
        full_pct
    };
    let single_pct = pct(u64_to_f64(m.run_checks_single_command_calls) / u64_to_f64(rc));
    format!(
        "{}/{rc} ({full_detail}) / {}/{rc} ({single_pct})",
        m.run_checks_full_mode_calls, m.run_checks_single_command_calls
    )
}

fn format_logical_ops_cell(m: &BenchmarkMetrics) -> String {
    if fast_total(m) > 0 {
        format!(
            "{} (agy-fast: {}, {:.2}x avg)",
            m.total_logical_ops, m.agy_fast_logical_ops, m.avg_agy_fast_packing
        )
    } else {
        m.total_logical_ops.to_string()
    }
}

fn format_cache_miss_rows(a: &CacheMissAttribution) -> Vec<String> {
    let mut rows = Vec::new();
    if a.total > 0 || a.compaction_resets > 0 || a.context_dilution_turns > 0 {
        let mut extras = Vec::new();
        if a.model_switch > 0 {
            extras.push(format!("model:{}", a.model_switch));
        }
        if a.compaction_resets > 0 {
            extras.push(format!("compact:{}", a.compaction_resets));
        }
        if a.context_dilution_turns > 0 {
            extras.push(format!("dilute:{}", a.context_dilution_turns));
        }
        let extra_suffix = if extras.is_empty() {
            String::new()
        } else {
            format!("; {}", extras.join(", "))
        };
        rows.push(format!(
            "| Prompt Cache misses (active>=60s / idle>=60s / plan / err / async<60s / fast-other) | {} ({} / {} / {} / {} / {} / {}{extra_suffix}) |",
            a.total,
            a.active_slow_gap,
            a.idle_or_wait_gap,
            a.plan_mode_switch,
            a.error_retry,
            a.async_wakeup_fast,
            a.fast_replica_or_prefix_miss,
        ));
    }
    if a.sustained_collapse_runs > 0 {
        rows.push(format!(
            "| Sustained cache collapse (>=3 consecutive misses) | {} runs ({} turns, max streak: {}) |",
            a.sustained_collapse_runs, a.sustained_collapse_turns, a.max_consecutive_misses
        ));
    }
    rows
}

pub(super) fn format_delta(before: f64, after: f64) -> String {
    if !before.is_finite() || !after.is_finite() {
        return "n/a".to_string();
    }
    if before == 0.0 {
        return if after == 0.0 {
            "0.0%".to_string()
        } else {
            "n/a".to_string()
        };
    }
    let d = ((after - before) / before) * 100.0;
    if !d.is_finite() {
        return "n/a".to_string();
    }
    let sign = if d >= 0.0 { "+" } else { "" };
    format!("{sign}{d:.1}%")
}

fn tool_cnt(m: &BenchmarkMetrics, name: &str) -> u64 {
    m.agy_fast_tool_calls.get(name).copied().unwrap_or(0)
}

fn fast_total(m: &BenchmarkMetrics) -> u64 {
    m.agy_fast_tool_calls.values().copied().sum()
}

fn ratio_of(num: u64, den: u64) -> f64 {
    if den > 0 {
        u64_to_f64(num) / u64_to_f64(den)
    } else {
        0.0
    }
}

fn cli_suffix(m: &BenchmarkMetrics) -> String {
    if m.agy_cli_calls > 0 {
        format!(", cli:{}", m.agy_cli_calls)
    } else {
        String::new()
    }
}

fn format_health_cell(m: &BenchmarkMetrics) -> String {
    let spill_str = if m.agy_spill_calls > 0 {
        format!("{} (agy:{})", m.mcp_spill_calls, m.agy_spill_calls)
    } else {
        m.mcp_spill_calls.to_string()
    };
    format!(
        "{spill_str} / {} / {} / {} / {}",
        m.agy_truncated_calls,
        m.agy_max_results_capped_calls,
        m.agy_error_calls,
        m.agy_verify_failed_calls
    )
}

fn format_parallel_leaks_cell(m: &BenchmarkMetrics) -> String {
    format!(
        "{} ({}) / {}",
        m.multi_same_mcp_turns, m.multi_diff_mcp_turns, m.multi_run_command_turns
    )
}

fn format_multimodal_compact(m: &BenchmarkMetrics, include_zero_media_paren: bool) -> String {
    if m.media_loaded_count > 0 {
        format!(
            "{} (tool:{}, user:{}; u{}/t{})",
            m.multimodal_high_ctx_turns,
            m.multimodal_high_ctx_tool_turns,
            m.multimodal_high_ctx_user_only_turns,
            m.user_media_count,
            m.tool_media_count
        )
    } else if include_zero_media_paren {
        format!("{} ({})", m.multimodal_high_ctx_turns, m.media_loaded_count)
    } else {
        m.multimodal_high_ctx_turns.to_string()
    }
}

fn cmp_u64_row(label: &str, before: u64, after: u64) -> String {
    format!(
        "| {label} | {before} | {after} | {} |",
        format_delta(u64_to_f64(before), u64_to_f64(after))
    )
}

fn cmp_f64_row(label: &str, before: f64, after: f64, decimals: usize) -> String {
    format!(
        "| {label} | {before:.decimals$} | {after:.decimals$} | {} |",
        format_delta(before, after)
    )
}

fn cmp_pct_row(label: &str, before: f64, after: f64) -> String {
    format!(
        "| {label} | {} | {} | {} |",
        pct(before),
        pct(after),
        format_delta(before, after)
    )
}

fn split_delta(without_count: u64, with_count: u64, before: f64, after: f64) -> String {
    if without_count > 0 && with_count > 0 {
        format_delta(before, after)
    } else {
        "-".to_string()
    }
}

fn split_pct_row(
    label: &str,
    overall: &BenchmarkMetrics,
    wo: &BenchmarkMetrics,
    wf: &BenchmarkMetrics,
    get: fn(&BenchmarkMetrics) -> f64,
) -> String {
    let b = get(wo);
    let a = get(wf);
    format!(
        "| {label} | {} | {} | {} | {} |",
        pct(get(overall)),
        pct(b),
        pct(a),
        split_delta(wo.sessions, wf.sessions, b, a)
    )
}

fn split_f64_row(
    label: &str,
    overall: &BenchmarkMetrics,
    wo: &BenchmarkMetrics,
    wf: &BenchmarkMetrics,
    decimals: usize,
    with_delta: bool,
    get: fn(&BenchmarkMetrics) -> f64,
) -> String {
    let ov = get(overall);
    let b = get(wo);
    let a = get(wf);
    let delta = if with_delta {
        split_delta(wo.sessions, wf.sessions, b, a)
    } else {
        "-".to_string()
    };
    format!("| {label} | {ov:.decimals$} | {b:.decimals$} | {a:.decimals$} | {delta} |")
}

#[must_use]
pub fn format_metrics_markdown(m: &BenchmarkMetrics) -> String {
    let fast_cnt = fast_total(m);
    let rc_total = tool_cnt(m, "run_checks");
    let edit_redundancy = pct(ratio_of(
        m.redundant_same_turn_edit_file_calls,
        m.edit_file_calls,
    ));
    let readonly_shell_ratio = pct(ratio_of(
        m.readonly_search_run_command_calls,
        m.run_command_calls,
    ));
    let multimodal_cell = if m.media_loaded_count > 0 {
        format!(
            "{} (tool:{}, user-only:{}; {} media: user:{}, tool:{})",
            m.multimodal_high_ctx_turns,
            m.multimodal_high_ctx_tool_turns,
            m.multimodal_high_ctx_user_only_turns,
            m.media_loaded_count,
            m.user_media_count,
            m.tool_media_count
        )
    } else {
        format!(
            "{} ({} media)",
            m.multimodal_high_ctx_turns, m.media_loaded_count
        )
    };
    let cli_suf = cli_suffix(m);

    let mut rows = vec![
        "# agy-fast Transcript Benchmark".to_string(),
        String::new(),
        "| Metric | Value |".to_string(),
        "| :--- | ---: |".to_string(),
        format!("| Sessions | {} |", m.sessions),
    ];
    if m.subagent_sessions > 0 || m.swarm_worker_sessions > 0 {
        rows.push(format!(
            "| Session types (main / subagent / swarm) | {} / {} / {} |",
            m.main_sessions, m.subagent_sessions, m.swarm_worker_sessions
        ));
    }
    rows.extend([
        format!(
            "| Sessions using agy-fast | {}/{} (snapshot: {}) |",
            m.sessions_with_agy_fast, m.sessions, m.sessions_with_snapshot
        ),
        format!("| LLM turns | {} |", m.llm_turns),
        format!("| Tool calls | {} |", m.total_tool_calls),
        format!(
            "| Logical ops (agy-fast avg packing) | {} |",
            format_logical_ops_cell(m)
        ),
        format!(
            "| LLM turns / 10 logical ops | {:.2} |",
            m.turns_per_10_logical_ops
        ),
        format!("| Active time (s) | {:.1} |", m.active_time_sec),
        format!("| LLM wait & decode (s) | {:.1} |", m.llm_time_sec),
        format!(
            "| Multi-tool stream buffer wait (s) | {:.1} |",
            m.stream_wait_sec
        ),
        format!("| Tool execution time (s) | {:.1} |", m.tool_exec_time_sec),
        format!("| Effective throughput (tok/s) | {:.1} |", m.effective_tps),
        format!(
            "| Single-tool turn ratio | {} |",
            pct(m.single_tool_turn_ratio)
        ),
        format!(
            "| Consecutive same-tool extra turns | {} |",
            m.consecutive_single_chains_extra_turns
        ),
        format!(
            "| Redundant same-turn edit_file ratio | {edit_redundancy} ({}/{}) |",
            m.redundant_same_turn_edit_file_calls, m.edit_file_calls
        ),
        format!(
            "| Read-only search shell ratio | {readonly_shell_ratio} ({}/{}) |",
            m.readonly_search_run_command_calls, m.run_command_calls
        ),
        format!(
            "| Average context size (tokens) | {} |",
            format_commas_u64(m.avg_context_tokens)
        ),
    ]);
    if m.first_turn_context_median_tokens > 0 {
        rows.push(format!(
            "| Turn-1 main baseline context (med / avg tokens) | {} / {} |",
            format_commas_u64(m.first_turn_context_median_tokens),
            format_commas_u64(m.first_turn_context_avg_tokens)
        ));
    }
    rows.push(format!(
        "| Turns >= 150k context | {} |",
        pct(m.over150k_context_ratio)
    ));
    if m.over300k_context_ratio > 0.0 {
        rows.push(format!(
            "| Turns >= 300k context | {} |",
            pct(m.over300k_context_ratio)
        ));
    }
    if m.estimated_thinking_mean_tokens > 0 {
        rows.push(format!(
            "| Thinking visibility vs. depth (empty-summary / est-hidden med/mean / empty>=200t) | {} / {}/{} tok / {} |",
            pct(m.empty_thinking_summary_ratio),
            m.estimated_thinking_median_tokens,
            m.estimated_thinking_mean_tokens,
            pct(m.empty_summary_with_hidden_thinking_ratio)
        ));
    }
    if m.solo_ui_progress_turns > 0 {
        rows.push(format!(
            "| Solo UI-progress turns (update_focus/update_steps) | {} |",
            m.solo_ui_progress_turns
        ));
    }
    rows.push(format!(
        "| Average Prompt Cache hit rate | {} |",
        pct(m.avg_cache_hit_rate)
    ));
    rows.push(format!(
        "| Turn gaps > 60s | {} |",
        pct(m.over60s_gap_ratio)
    ));
    if m.long_sse60s_turns > 0 {
        rows.push(format!(
            "| Long SSE turns (>=60s / >=120s) | {} / {} |",
            m.long_sse60s_turns, m.long_sse120s_turns
        ));
    }
    if m.network_error_count > 0 {
        rows.push(format!(
            "| Network/SSE disconnect errors | {} |",
            m.network_error_count
        ));
    }
    rows.extend(format_cache_miss_rows(&m.cache_miss_attribution));
    rows.push(format!(
        "| agy-fast tool calls | {fast_cnt} (search:{}, edit:{}, slice:{}, outline:{}, check:{rc_total}; eager:{}, lazy:{}{cli_suf}) |",
        tool_cnt(m, "batch_search"),
        tool_cnt(m, "apply_edits"),
        tool_cnt(m, "read_slices"),
        tool_cnt(m, "quick_outline"),
        m.agy_eager_calls,
        m.agy_lazy_calls,
    ));
    rows.push(format!(
        "| agy-fast health (spills / budget-truncs / max-results / errs / verify-fails) | {} |",
        format_health_cell(m)
    ));
    if rc_total > 0 {
        rows.push(format!(
            "| run_checks hygiene (full-mode / single-cmd) | {} |",
            format_run_checks_hygiene_cell(m)
        ));
    }
    if m.agy_unpaired_result_calls > 0 {
        rows.push(format!(
            "| agy-fast unpaired results | {} |",
            m.agy_unpaired_result_calls
        ));
    }
    if m.agy_corrupted_arg_calls > 0 {
        rows.push(format!(
            "| agy-fast corrupted-arg calls | {} (wasted {:.1}s, {} out tok) |",
            m.agy_corrupted_arg_calls,
            m.agy_corrupted_arg_wasted_sec,
            format_commas_u64(m.agy_corrupted_arg_wasted_out_tokens)
        ));
    }
    if m.swarm_worker_sessions > 0 {
        rows.push(format!(
            "| Swarm worker coverage | {}/{} using agy-fast |",
            m.swarm_worker_sessions_with_agy_fast, m.swarm_worker_sessions
        ));
    }
    rows.push(format!(
        "| Parallel batching leaks (same-MCP (diff-MCP) / multi-run_command) | {} |",
        format_parallel_leaks_cell(m)
    ));
    rows.push(format!(
        "| Multimodal >=180k turns (media loaded) | {multimodal_cell} |"
    ));

    let diag = format_diagnostics_markdown(&evaluate_benchmark_diagnostics(m, None));
    if !diag.is_empty() {
        rows.push(String::new());
        rows.push(diag);
    }
    rows.join("\n")
}

#[must_use]
pub fn format_compare_markdown(
    before: &BenchmarkMetrics,
    after: &BenchmarkMetrics,
    labels: &CompareLabels<'_>,
) -> String {
    let title = labels
        .title
        .filter(|s| !s.is_empty())
        .unwrap_or("# agy-fast A/B Comparison");
    let before_col = labels.before.filter(|s| !s.is_empty()).unwrap_or("Before");
    let after_col = labels.after.filter(|s| !s.is_empty()).unwrap_or("After");
    let show_rc = tool_cnt(before, "run_checks") > 0 || tool_cnt(after, "run_checks") > 0;

    let mut rows = vec![
        title.to_string(),
        String::new(),
        format!("| Metric | {before_col} | {after_col} | Change |"),
        "| :--- | ---: | ---: | ---: |".to_string(),
        format!(
            "| Sessions | {} | {} | - |",
            before.sessions, after.sessions
        ),
        cmp_u64_row("LLM turns", before.llm_turns, after.llm_turns),
        cmp_u64_row(
            "Tool calls",
            before.total_tool_calls,
            after.total_tool_calls,
        ),
        format!(
            "| Logical ops (agy-fast avg packing) | {} | {} | {} |",
            format_logical_ops_cell(before),
            format_logical_ops_cell(after),
            format_delta(
                u64_to_f64(before.total_logical_ops),
                u64_to_f64(after.total_logical_ops)
            )
        ),
        cmp_f64_row(
            "LLM turns / 10 logical ops",
            before.turns_per_10_logical_ops,
            after.turns_per_10_logical_ops,
            2,
        ),
        cmp_f64_row(
            "Active time (s)",
            before.active_time_sec,
            after.active_time_sec,
            1,
        ),
        cmp_f64_row(
            "Tool execution time (s)",
            before.tool_exec_time_sec,
            after.tool_exec_time_sec,
            1,
        ),
        cmp_f64_row(
            "Effective throughput (tok/s)",
            before.effective_tps,
            after.effective_tps,
            1,
        ),
        cmp_pct_row(
            "Single-tool turn ratio",
            before.single_tool_turn_ratio,
            after.single_tool_turn_ratio,
        ),
        cmp_u64_row(
            "Average context (tokens)",
            before.avg_context_tokens,
            after.avg_context_tokens,
        ),
    ];
    if before.first_turn_context_median_tokens > 0 || after.first_turn_context_median_tokens > 0 {
        rows.push(cmp_u64_row(
            "Turn-1 main baseline (med tokens)",
            before.first_turn_context_median_tokens,
            after.first_turn_context_median_tokens,
        ));
    }
    if before.over300k_context_ratio > 0.0 || after.over300k_context_ratio > 0.0 {
        rows.push(cmp_pct_row(
            "Turns >= 300k context",
            before.over300k_context_ratio,
            after.over300k_context_ratio,
        ));
    }
    if before.estimated_thinking_mean_tokens > 0 || after.estimated_thinking_mean_tokens > 0 {
        rows.push(cmp_pct_row(
            "Empty thinking summary %",
            before.empty_thinking_summary_ratio,
            after.empty_thinking_summary_ratio,
        ));
        rows.push(format!(
            "| Est. hidden thinking (med / mean tok) | {} / {} | {} / {} | {} |",
            before.estimated_thinking_median_tokens,
            before.estimated_thinking_mean_tokens,
            after.estimated_thinking_median_tokens,
            after.estimated_thinking_mean_tokens,
            format_delta(
                u64_to_f64(before.estimated_thinking_mean_tokens),
                u64_to_f64(after.estimated_thinking_mean_tokens)
            )
        ));
    }
    if before.solo_ui_progress_turns > 0 || after.solo_ui_progress_turns > 0 {
        rows.push(cmp_u64_row(
            "Solo UI-progress turns",
            before.solo_ui_progress_turns,
            after.solo_ui_progress_turns,
        ));
    }
    rows.push(cmp_pct_row(
        "Prompt Cache hit rate",
        before.avg_cache_hit_rate,
        after.avg_cache_hit_rate,
    ));
    rows.push(cmp_pct_row(
        "Turn gaps > 60s",
        before.over60s_gap_ratio,
        after.over60s_gap_ratio,
    ));
    if before.long_sse60s_turns > 0 || after.long_sse60s_turns > 0 {
        rows.push(format!(
            "| Long SSE turns (>=60s / >=120s) | {} / {} | {} / {} | {} / {} |",
            before.long_sse60s_turns,
            before.long_sse120s_turns,
            after.long_sse60s_turns,
            after.long_sse120s_turns,
            format_delta(
                u64_to_f64(before.long_sse60s_turns),
                u64_to_f64(after.long_sse60s_turns)
            ),
            format_delta(
                u64_to_f64(before.long_sse120s_turns),
                u64_to_f64(after.long_sse120s_turns)
            ),
        ));
    }
    if before.network_error_count > 0 || after.network_error_count > 0 {
        rows.push(cmp_u64_row(
            "Network/SSE disconnect errors",
            before.network_error_count,
            after.network_error_count,
        ));
    }
    if before.cache_miss_attribution.total > 0 || after.cache_miss_attribution.total > 0 {
        rows.push(cmp_u64_row(
            "Prompt Cache misses (non-compact)",
            before.cache_miss_attribution.total,
            after.cache_miss_attribution.total,
        ));
    }
    if before.cache_miss_attribution.sustained_collapse_runs > 0
        || after.cache_miss_attribution.sustained_collapse_runs > 0
    {
        rows.push(format!(
            "| Sustained cache collapse (>=3 misses) | {} runs ({}t) | {} runs ({}t) | - |",
            before.cache_miss_attribution.sustained_collapse_runs,
            before.cache_miss_attribution.sustained_collapse_turns,
            after.cache_miss_attribution.sustained_collapse_runs,
            after.cache_miss_attribution.sustained_collapse_turns
        ));
    }
    rows.push(cmp_u64_row(
        "agy-fast MCP spills (output.txt)",
        before.mcp_spill_calls,
        after.mcp_spill_calls,
    ));
    if before.agy_spill_calls > 0 || after.agy_spill_calls > 0 {
        rows.push(cmp_u64_row(
            "agy-fast private spills (Full output saved)",
            before.agy_spill_calls,
            after.agy_spill_calls,
        ));
    }
    rows.extend([
        cmp_u64_row(
            "agy-fast budget truncations",
            before.agy_truncated_calls,
            after.agy_truncated_calls,
        ),
        cmp_u64_row(
            "agy-fast maxResults caps",
            before.agy_max_results_capped_calls,
            after.agy_max_results_capped_calls,
        ),
        cmp_u64_row(
            "agy-fast tool errors",
            before.agy_error_calls,
            after.agy_error_calls,
        ),
        cmp_u64_row(
            "agy-fast verify failures",
            before.agy_verify_failed_calls,
            after.agy_verify_failed_calls,
        ),
    ]);
    if show_rc {
        rows.push(format!(
            "| run_checks hygiene (full-mode / single-cmd) | {} | {} | - |",
            format_run_checks_hygiene_cell(before),
            format_run_checks_hygiene_cell(after)
        ));
    }
    if before.agy_cli_calls > 0 || after.agy_cli_calls > 0 {
        rows.push(format!(
            "| agy-fast dispatch (eager / lazy / cli) | {} / {} / {} | {} / {} / {} | - |",
            before.agy_eager_calls,
            before.agy_lazy_calls,
            before.agy_cli_calls,
            after.agy_eager_calls,
            after.agy_lazy_calls,
            after.agy_cli_calls
        ));
    } else {
        rows.push(format!(
            "| agy-fast dispatch (eager / lazy) | {} / {} | {} / {} | - |",
            before.agy_eager_calls,
            before.agy_lazy_calls,
            after.agy_eager_calls,
            after.agy_lazy_calls
        ));
    }
    rows.push(format!(
        "| Parallel leaks (same-MCP (diff-MCP) / multi-run_command) | {} | {} | - |",
        format_parallel_leaks_cell(before),
        format_parallel_leaks_cell(after)
    ));
    rows.push(format!(
        "| Multimodal >=180k turns | {} | {} | {} |",
        format_multimodal_compact(before, false),
        format_multimodal_compact(after, false),
        format_delta(
            u64_to_f64(before.multimodal_high_ctx_turns),
            u64_to_f64(after.multimodal_high_ctx_turns)
        )
    ));
    rows.join("\n")
}

#[must_use]
pub fn format_usage_split_markdown(split: &UsageSplitMetrics) -> String {
    let overall = &split.overall;
    let wo = &split.without_agy_fast;
    let wf = &split.with_agy_fast;
    let has_mixed = overall.subagent_sessions > 0 || overall.swarm_worker_sessions > 0;
    let fmt_kinds = |m: &BenchmarkMetrics| -> String {
        format!(
            "{} / {} / {}",
            m.main_sessions, m.subagent_sessions, m.swarm_worker_sessions
        )
    };
    let top_delta = |before: f64, after: f64| -> String {
        split_delta(wo.sessions, wf.sessions, before, after)
    };

    let mut lines = vec![
        "# agy-fast Usage Split Benchmark".to_string(),
        String::new(),
        "| Metric | Overall | Without agy-fast | With agy-fast | With vs Without |".to_string(),
        "| :--- | ---: | ---: | ---: | ---: |".to_string(),
        format!(
            "| Sessions | {} | {} | {} | - |",
            overall.sessions, wo.sessions, wf.sessions
        ),
    ];
    if has_mixed {
        lines.push(format!(
            "| Session types (main / subagent / swarm) | {} | {} | {} | - |",
            fmt_kinds(overall),
            fmt_kinds(wo),
            fmt_kinds(wf)
        ));
    }
    lines.extend([
        format!(
            "| Sessions with snapshot | {} | {} | {} | - |",
            overall.sessions_with_snapshot, wo.sessions_with_snapshot, wf.sessions_with_snapshot
        ),
        format!(
            "| LLM turns | {} | {} | {} | - |",
            overall.llm_turns, wo.llm_turns, wf.llm_turns
        ),
        format!(
            "| Tool calls | {} | {} | {} | - |",
            overall.total_tool_calls, wo.total_tool_calls, wf.total_tool_calls
        ),
        format!(
            "| Logical ops (agy-fast avg packing) | {} | {} | {} | - |",
            format_logical_ops_cell(overall),
            wo.total_logical_ops,
            format_logical_ops_cell(wf)
        ),
        split_f64_row(
            "LLM turns / 10 logical ops",
            overall,
            wo,
            wf,
            2,
            true,
            |m| m.turns_per_10_logical_ops,
        ),
        split_f64_row("Active time (s)", overall, wo, wf, 1, false, |m| {
            m.active_time_sec
        }),
        split_f64_row(
            "Multi-tool stream wait (s)",
            overall,
            wo,
            wf,
            1,
            false,
            |m| m.stream_wait_sec,
        ),
        split_f64_row(
            "Effective throughput (tok/s)",
            overall,
            wo,
            wf,
            1,
            true,
            |m| m.effective_tps,
        ),
        split_pct_row("Single-tool turn ratio", overall, wo, wf, |m| {
            m.single_tool_turn_ratio
        }),
        split_pct_row(
            "Redundant same-turn edit_file ratio",
            overall,
            wo,
            wf,
            |m| ratio_of(m.redundant_same_turn_edit_file_calls, m.edit_file_calls),
        ),
        split_pct_row("Read-only search shell ratio", overall, wo, wf, |m| {
            ratio_of(m.readonly_search_run_command_calls, m.run_command_calls)
        }),
        format!(
            "| Average context (tokens) | {} | {} | {} | {} |",
            format_commas_u64(overall.avg_context_tokens),
            format_commas_u64(wo.avg_context_tokens),
            format_commas_u64(wf.avg_context_tokens),
            top_delta(
                u64_to_f64(wo.avg_context_tokens),
                u64_to_f64(wf.avg_context_tokens)
            )
        ),
    ]);
    if overall.over300k_context_ratio > 0.0 {
        lines.push(split_pct_row(
            "Turns >= 300k context",
            overall,
            wo,
            wf,
            |m| m.over300k_context_ratio,
        ));
    }
    lines.push(split_pct_row(
        "Prompt Cache hit rate",
        overall,
        wo,
        wf,
        |m| m.avg_cache_hit_rate,
    ));
    lines.push(split_pct_row("Turn gaps > 60s", overall, wo, wf, |m| {
        m.over60s_gap_ratio
    }));
    if overall.long_sse60s_turns > 0 {
        lines.push(format!(
            "| Long SSE turns (>=60s / >=120s) | {} / {} | {} / {} | {} / {} | - |",
            overall.long_sse60s_turns,
            overall.long_sse120s_turns,
            wo.long_sse60s_turns,
            wo.long_sse120s_turns,
            wf.long_sse60s_turns,
            wf.long_sse120s_turns
        ));
    }
    if overall.network_error_count > 0 {
        lines.push(format!(
            "| Network/SSE disconnect errors | {} | {} | {} | - |",
            overall.network_error_count, wo.network_error_count, wf.network_error_count
        ));
    }
    if overall.cache_miss_attribution.total > 0 {
        lines.push(format!(
            "| Prompt Cache misses (non-compact) | {} | {} | {} | {} |",
            overall.cache_miss_attribution.total,
            wo.cache_miss_attribution.total,
            wf.cache_miss_attribution.total,
            top_delta(
                u64_to_f64(wo.cache_miss_attribution.total),
                u64_to_f64(wf.cache_miss_attribution.total)
            )
        ));
    }
    if overall.cache_miss_attribution.sustained_collapse_runs > 0 {
        lines.push(format!(
            "| Sustained cache collapse (>=3 misses) | {} runs ({}t) | {} runs ({}t) | {} runs ({}t) | - |",
            overall.cache_miss_attribution.sustained_collapse_runs,
            overall.cache_miss_attribution.sustained_collapse_turns,
            wo.cache_miss_attribution.sustained_collapse_runs,
            wo.cache_miss_attribution.sustained_collapse_turns,
            wf.cache_miss_attribution.sustained_collapse_runs,
            wf.cache_miss_attribution.sustained_collapse_turns
        ));
    }
    let ov_cli = cli_suffix(overall);
    let wf_cli = cli_suffix(wf);
    lines.push(format!(
        "| agy-fast tool calls | {} (eager:{}, lazy:{}{ov_cli}) | 0 | {} (search:{}, edit:{}, slice:{}, outline:{}, check:{}; eager:{}, lazy:{}{wf_cli}) | - |",
        fast_total(overall),
        overall.agy_eager_calls,
        overall.agy_lazy_calls,
        fast_total(wf),
        tool_cnt(wf, "batch_search"),
        tool_cnt(wf, "apply_edits"),
        tool_cnt(wf, "read_slices"),
        tool_cnt(wf, "quick_outline"),
        tool_cnt(wf, "run_checks"),
        wf.agy_eager_calls,
        wf.agy_lazy_calls,
    ));
    lines.push(format!(
        "| agy-fast health (spills / budget-truncs / max-results / errs / verify-fails) | {} | 0 / 0 / 0 / 0 / 0 | {} | - |",
        format_health_cell(overall),
        format_health_cell(wf)
    ));
    if tool_cnt(overall, "run_checks") > 0 {
        lines.push(format!(
            "| run_checks hygiene (full-mode / single-cmd) | {} | - | {} | - |",
            format_run_checks_hygiene_cell(overall),
            format_run_checks_hygiene_cell(wf)
        ));
    }
    if overall.agy_unpaired_result_calls > 0 {
        lines.push(format!(
            "| agy-fast unpaired results | {} | 0 | {} | - |",
            overall.agy_unpaired_result_calls, wf.agy_unpaired_result_calls
        ));
    }
    if overall.agy_corrupted_arg_calls > 0 {
        lines.push(format!(
            "| agy-fast corrupted-arg calls | {} ({:.1}s) | 0 | {} ({:.1}s) | - |",
            overall.agy_corrupted_arg_calls,
            overall.agy_corrupted_arg_wasted_sec,
            wf.agy_corrupted_arg_calls,
            wf.agy_corrupted_arg_wasted_sec
        ));
    }
    if overall.swarm_worker_sessions > 0 {
        lines.push(format!(
            "| Swarm worker sessions | {} | {} | {} | - |",
            overall.swarm_worker_sessions, wo.swarm_worker_sessions, wf.swarm_worker_sessions
        ));
    }
    lines.push(format!(
        "| Parallel leaks (same-MCP (diff-MCP) / multi-run_command) | {} | {} | {} | - |",
        format_parallel_leaks_cell(overall),
        format_parallel_leaks_cell(wo),
        format_parallel_leaks_cell(wf)
    ));
    lines.push(format!(
        "| Multimodal >=180k turns (media) | {} | {} | {} | - |",
        format_multimodal_compact(overall, true),
        format_multimodal_compact(wo, true),
        format_multimodal_compact(wf, true)
    ));

    if has_mixed && let Some(by_kind) = &split.by_session_kind {
        for (heading, bucket) in [
            ("## Main Sessions Only (Apples-to-Apples)", &by_kind.main),
            ("## Subagent Sessions Only", &by_kind.subagent),
            ("## Swarm Worker Sessions Only", &by_kind.swarm),
        ] {
            if bucket.overall.sessions == 0 {
                continue;
            }
            let ko = &bucket.overall;
            let kwo = &bucket.without_agy_fast;
            let kwf = &bucket.with_agy_fast;
            lines.extend([
                String::new(),
                heading.to_string(),
                String::new(),
                "| Metric | Overall | Without agy-fast | With agy-fast | With vs Without |"
                    .to_string(),
                "| :--- | ---: | ---: | ---: | ---: |".to_string(),
                format!(
                    "| Sessions | {} | {} | {} | - |",
                    ko.sessions, kwo.sessions, kwf.sessions
                ),
                format!(
                    "| LLM turns | {} | {} | {} | - |",
                    ko.llm_turns, kwo.llm_turns, kwf.llm_turns
                ),
                format!(
                    "| Logical ops (agy-fast avg packing) | {} | {} | {} | - |",
                    format_logical_ops_cell(ko),
                    kwo.total_logical_ops,
                    format_logical_ops_cell(kwf)
                ),
                split_f64_row("LLM turns / 10 logical ops", ko, kwo, kwf, 2, true, |m| {
                    m.turns_per_10_logical_ops
                }),
                split_f64_row("Effective throughput (tok/s)", ko, kwo, kwf, 1, true, |m| {
                    m.effective_tps
                }),
                format!(
                    "| Average context (tokens) | {} | {} | {} | {} |",
                    format_commas_u64(ko.avg_context_tokens),
                    format_commas_u64(kwo.avg_context_tokens),
                    format_commas_u64(kwf.avg_context_tokens),
                    split_delta(
                        kwo.sessions,
                        kwf.sessions,
                        u64_to_f64(kwo.avg_context_tokens),
                        u64_to_f64(kwf.avg_context_tokens)
                    )
                ),
                split_pct_row("Prompt Cache hit rate", ko, kwo, kwf, |m| {
                    m.avg_cache_hit_rate
                }),
                split_pct_row("Turn gaps > 60s", ko, kwo, kwf, |m| m.over60s_gap_ratio),
            ]);
        }
    }

    if wf.sessions > 0 {
        let wf_diag =
            format_diagnostics_markdown(&evaluate_benchmark_diagnostics(wf, Some(overall)));
        if !wf_diag.is_empty() {
            lines.push(String::new());
            lines.push(wf_diag);
        }
    }

    lines.join("\n")
}

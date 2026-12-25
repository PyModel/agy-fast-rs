//! Prompt-cache miss rows of the benchmark tables.

use super::types::{BenchmarkMetrics, CacheMissAttribution, u64_to_f64};

/// Compared groups hold different numbers of turns, so their misses are compared as a rate.
pub(super) const MISSES_LABEL: &str = "Prompt Cache misses / 100 turns (non-compact)";
/// A switch of the model or of Plan Mode replaces the cached prefix, whatever tools a session uses.
pub(super) const OWN_MISSES_LABEL: &str =
    "Cache misses / 100 turns without plan and model switches";

pub(super) fn misses_per_100_turns(m: &BenchmarkMetrics) -> f64 {
    per_100_turns(m, m.cache_miss_attribution.total)
}

pub(super) fn own_misses_per_100_turns(m: &BenchmarkMetrics) -> f64 {
    let misses = &m.cache_miss_attribution;
    per_100_turns(m, misses.total.saturating_sub(switch_misses(misses)))
}

pub(super) fn has_switch_misses(m: &BenchmarkMetrics) -> bool {
    switch_misses(&m.cache_miss_attribution) > 0
}

fn switch_misses(misses: &CacheMissAttribution) -> u64 {
    misses.plan_mode_switch.saturating_add(misses.model_switch)
}

fn per_100_turns(m: &BenchmarkMetrics, misses: u64) -> f64 {
    if m.llm_turns == 0 {
        return 0.0;
    }
    u64_to_f64(misses) * 100.0 / u64_to_f64(m.llm_turns)
}

pub(super) fn format_cache_miss_rows(a: &CacheMissAttribution) -> Vec<String> {
    let mut rows = Vec::new();
    if a.total > 0 || a.compaction_resets > 0 || a.context_dilution_turns > 0 {
        let mut extras = Vec::new();
        if a.model_switch > 0 {
            if a.orchestrator_handoff > 0 || a.manual_model_switch > 0 {
                extras.push(format!(
                    "model:{} (orch:{}, manual:{})",
                    a.model_switch, a.orchestrator_handoff, a.manual_model_switch
                ));
            } else {
                extras.push(format!("model:{}", a.model_switch));
            }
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

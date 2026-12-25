//! Model-family, reasoning-effort, Orchestrator-handoff, and subagent-inheritance
//! aggregation and conservation verification for the unified dashboard ledger.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};

use crate::phase2::benchmark::{
    AGY_FAST_TOOL_ORDER, AnalyzedSession, BenchmarkMetrics, SessionBenchAccum, TurnTokenRecord,
};
use crate::phase2::telemetry::TelemetrySummary;
use crate::utils::telemetry::parse_model_id;

use super::ledger_types::{
    EffortTokenStats, InheritancePatternRow, ModelTokenStats, ModelTransitionRow,
    OrchestratorSummary, SubagentInheritanceSummary, TokenTotals,
};

#[derive(Default)]
struct AttributionAccum {
    sessions: u64,
    llm_turns: u64,
    input_tokens: u64,
    cache_read_tokens: u64,
    output_tokens: u64,
    estimated_thinking_tokens: u64,
    agy_fast_calls: u64,
    agy_fast_tool_calls: [u64; 5],
}

impl AttributionAccum {
    fn add_turn(&mut self, t: &TurnTokenRecord) {
        self.llm_turns = self.llm_turns.saturating_add(1);
        self.input_tokens = self.input_tokens.saturating_add(t.input_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(t.cache_read_tokens);
        self.output_tokens = self.output_tokens.saturating_add(t.output_tokens);
        self.estimated_thinking_tokens = self
            .estimated_thinking_tokens
            .saturating_add(t.estimated_thinking_tokens);
        self.agy_fast_calls = self
            .agy_fast_calls
            .saturating_add(u64::from(t.agy_fast_calls));
        for (dst, &src) in self
            .agy_fast_tool_calls
            .iter_mut()
            .zip(&t.agy_fast_tool_calls)
        {
            *dst = dst.saturating_add(u64::from(src));
        }
    }

    fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.output_tokens)
    }

    fn cache_hit_rate(&self) -> f64 {
        let ctx = self.input_tokens.saturating_add(self.cache_read_tokens);
        if ctx == 0 {
            return 0.0;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "display ratio tolerates f64 precision for counts > 2^53"
        )]
        {
            (self.cache_read_tokens as f64) / (ctx as f64)
        }
    }

    fn tool_map(&self) -> BTreeMap<String, u64> {
        let mut out = BTreeMap::new();
        for (name, &count) in AGY_FAST_TOOL_ORDER.iter().zip(&self.agy_fast_tool_calls) {
            if count > 0 {
                out.insert((*name).to_owned(), count);
            }
        }
        out
    }
}

fn effort_rank_str(effort: &str) -> u8 {
    match effort {
        "max" => 5,
        "xhigh" => 4,
        "high" => 3,
        "medium" => 2,
        "low" => 1,
        _ => 0,
    }
}

fn insert_unique<'a>(list: &mut Vec<&'a str>, val: &'a str) -> bool {
    match list.binary_search(&val) {
        Ok(_) => false,
        Err(pos) => {
            list.insert(pos, val);
            true
        }
    }
}

/// Build exact per-model (with parsed family/effort and per-tool `agy-fast` counts)
/// and per-effort token breakdowns across `filtered_sessions`.
pub(super) fn build_model_and_effort_breakdowns(
    filtered_sessions: &[&AnalyzedSession],
    model_filter: Option<&str>,
) -> (Vec<ModelTokenStats>, Vec<EffortTokenStats>) {
    let mut by_model_map: BTreeMap<String, AttributionAccum> = BTreeMap::new();
    let mut by_effort_map: BTreeMap<&'static str, AttributionAccum> = BTreeMap::new();

    for s in filtered_sessions {
        let mut seen_models: Vec<&str> = Vec::new();
        let mut seen_efforts: Vec<&'static str> = Vec::new();

        for t in s
            .turns
            .iter()
            .filter(|t| model_filter.is_none_or(|m| t.model.eq_ignore_ascii_case(m)))
        {
            let parsed = parse_model_id(&t.model);
            let effort_label = parsed.effort.as_str();

            let first_model = insert_unique(&mut seen_models, t.model.as_str());
            let m_acc = by_model_map.entry(t.model.clone()).or_default();
            m_acc.add_turn(t);
            if first_model {
                m_acc.sessions = m_acc.sessions.saturating_add(1);
            }

            let first_effort = insert_unique(&mut seen_efforts, effort_label);
            let e_acc = by_effort_map.entry(effort_label).or_default();
            e_acc.add_turn(t);
            if first_effort {
                e_acc.sessions = e_acc.sessions.saturating_add(1);
            }
        }
    }

    let mut by_model: Vec<ModelTokenStats> = by_model_map
        .into_iter()
        .map(|(model, acc)| {
            let parsed = parse_model_id(&model);
            ModelTokenStats {
                family: parsed.family,
                effort: parsed.effort.as_str().to_owned(),
                model,
                sessions: acc.sessions,
                llm_turns: acc.llm_turns,
                input_tokens: acc.input_tokens,
                cache_read_tokens: acc.cache_read_tokens,
                output_tokens: acc.output_tokens,
                total_tokens: acc.total_tokens(),
                estimated_thinking_tokens: acc.estimated_thinking_tokens,
                cache_hit_rate: acc.cache_hit_rate(),
                agy_fast_calls: acc.agy_fast_calls,
                agy_fast_by_tool: acc.tool_map(),
            }
        })
        .collect();
    by_model.sort_unstable_by(|a, b| {
        b.total_tokens
            .cmp(&a.total_tokens)
            .then_with(|| a.model.cmp(&b.model))
    });

    let mut by_effort: Vec<EffortTokenStats> = by_effort_map
        .into_iter()
        .map(|(effort, acc)| EffortTokenStats {
            effort: effort.to_owned(),
            sessions: acc.sessions,
            llm_turns: acc.llm_turns,
            input_tokens: acc.input_tokens,
            cache_read_tokens: acc.cache_read_tokens,
            output_tokens: acc.output_tokens,
            total_tokens: acc.total_tokens(),
            estimated_thinking_tokens: acc.estimated_thinking_tokens,
            cache_hit_rate: acc.cache_hit_rate(),
            agy_fast_calls: acc.agy_fast_calls,
            agy_fast_by_tool: acc.tool_map(),
        })
        .collect();
    by_effort.sort_unstable_by(|a, b| {
        b.total_tokens
            .cmp(&a.total_tokens)
            .then_with(|| effort_rank_str(&b.effort).cmp(&effort_rank_str(&a.effort)))
            .then_with(|| a.effort.cmp(&b.effort))
    });

    (by_model, by_effort)
}

/// Summarize mid-turn Orchestrator handoffs, cache-miss attribution, and top directed model transitions.
pub(super) fn build_orchestrator_summary(
    filtered_sessions: &[&AnalyzedSession],
    bench_accs: &[&SessionBenchAccum],
    metrics: &BenchmarkMetrics,
    model_filter: Option<&str>,
) -> OrchestratorSummary {
    let mut sessions = 0u64;
    let mut cross_family_sessions = 0u64;
    let mut mid_turn_switches = 0u64;
    let mut cross_family_switches = 0u64;
    let mut agy_fast_turns = 0u64;
    let mut agy_fast_calls = 0u64;
    let mut total_tokens = 0u64;
    let mut transitions: BTreeMap<(String, String), (u64, u64, bool)> = BTreeMap::new();

    for (s, bench) in filtered_sessions.iter().zip(bench_accs) {
        if bench.mid_turn_model_switches > 0 {
            sessions = sessions.saturating_add(1);
            if bench.cross_family_mid_turn_switches > 0 {
                cross_family_sessions = cross_family_sessions.saturating_add(1);
            }
            mid_turn_switches = mid_turn_switches.saturating_add(bench.mid_turn_model_switches);
            cross_family_switches =
                cross_family_switches.saturating_add(bench.cross_family_mid_turn_switches);

            for t in s
                .turns
                .iter()
                .filter(|t| model_filter.is_none_or(|m| t.model.eq_ignore_ascii_case(m)))
            {
                let turn_tot = t
                    .input_tokens
                    .saturating_add(t.cache_read_tokens)
                    .saturating_add(t.output_tokens);
                total_tokens = total_tokens.saturating_add(turn_tot);
                if t.agy_fast_calls > 0 {
                    agy_fast_turns = agy_fast_turns.saturating_add(1);
                    agy_fast_calls = agy_fast_calls.saturating_add(u64::from(t.agy_fast_calls));
                }
            }
        }

        for tr in &s.model_transitions {
            if model_filter.is_some_and(|m| !tr.to_model.eq_ignore_ascii_case(m)) {
                continue;
            }
            let entry = transitions
                .entry((tr.from_model.clone(), tr.to_model.clone()))
                .or_insert((0, 0, tr.cross_family));
            entry.0 = entry.0.saturating_add(tr.mid_turn_count);
            entry.1 = entry.1.saturating_add(tr.manual_count);
        }
    }

    let mut top_transitions: Vec<ModelTransitionRow> = transitions
        .into_iter()
        .map(
            |((from_model, to_model), (mid_turn_count, manual_count, cross_family))| {
                ModelTransitionRow {
                    from_model,
                    to_model,
                    mid_turn_count,
                    manual_count,
                    cross_family,
                }
            },
        )
        .collect();
    top_transitions.sort_unstable_by(|a, b| {
        b.mid_turn_count
            .cmp(&a.mid_turn_count)
            .then_with(|| b.manual_count.cmp(&a.manual_count))
            .then_with(|| a.from_model.cmp(&b.from_model))
            .then_with(|| a.to_model.cmp(&b.to_model))
    });
    top_transitions.truncate(20);

    OrchestratorSummary {
        sessions,
        cross_family_sessions,
        mid_turn_switches,
        cross_family_switches,
        handoff_cache_misses: metrics.cache_miss_attribution.orchestrator_handoff,
        manual_switch_cache_misses: metrics.cache_miss_attribution.manual_model_switch,
        agy_fast_turns,
        agy_fast_calls,
        total_tokens,
        top_transitions,
    }
}

fn classify_requested_mode(requested: Option<&str>) -> &'static str {
    let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return "inherit";
    };
    if raw.eq_ignore_ascii_case("inherit") {
        return "inherit";
    }
    if raw.eq_ignore_ascii_case("pro")
        || raw.eq_ignore_ascii_case("flash")
        || raw.eq_ignore_ascii_case("flash_lite")
        || raw.eq_ignore_ascii_case("flash-lite")
    {
        return "tier_alias";
    }
    "explicit"
}

fn primary_model_of(session: &AnalyzedSession) -> String {
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    for t in &session.turns {
        let entry = counts.entry(t.model.as_str()).or_insert(0);
        *entry = entry.saturating_add(1);
    }
    counts
        .into_iter()
        .max_by(|(m_a, c_a), (m_b, c_b)| c_a.cmp(c_b).then_with(|| m_b.cmp(m_a)))
        .map_or_else(|| "(unknown)".to_owned(), |(m, _)| m.to_owned())
}

/// Join parent `invoke_subagent`/`swarm(add)` edges against child sessions in the window
/// to verify actual model/effort inheritance and Orchestrator executor-step downgrades.
pub(super) fn build_subagent_inheritance_summary(
    all_sessions: &[AnalyzedSession],
    filtered_sessions: &[&AnalyzedSession],
    model_filter: Option<&str>,
) -> SubagentInheritanceSummary {
    // Reject ambiguous duplicate display IDs (`None`) instead of letting a later transcript
    // silently overwrite an earlier one and alter reported lineage on refresh.
    let mut child_by_id: HashMap<&str, Option<&AnalyzedSession>> =
        HashMap::with_capacity(all_sessions.len());
    for s in all_sessions {
        child_by_id
            .entry(s.session_id.as_str())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(s));
    }

    let mut total_spawns = 0u64;
    let mut linked_spawns = 0u64;
    let mut unlinked_spawns = 0u64;
    let mut inherit_spawns = 0u64;
    let mut tier_alias_spawns = 0u64;
    let mut explicit_override_spawns = 0u64;
    let mut orchestrator_parent_spawns = 0u64;
    let mut executor_step_inherited_spawns = 0u64;
    let mut effort_downgraded_spawns = 0u64;
    let mut child_orchestrator_spawns = 0u64;
    let mut pattern_counts: BTreeMap<(String, &'static str, String, String, bool, bool), u64> =
        BTreeMap::new();

    for parent in filtered_sessions {
        if parent.spawns.is_empty() {
            continue;
        }
        let parent_is_orch = parent.bench.mid_turn_model_switches > 0;

        for sp in &parent.spawns {
            if model_filter.is_some_and(|m| !sp.parent_active_model.eq_ignore_ascii_case(m)) {
                continue;
            }
            total_spawns = total_spawns.saturating_add(1);
            let Some(Some(child)) = child_by_id.get(sp.child_session_id.as_str()).copied() else {
                unlinked_spawns = unlinked_spawns.saturating_add(1);
                continue;
            };
            if child.session_id == parent.session_id {
                unlinked_spawns = unlinked_spawns.saturating_add(1);
                continue;
            }
            linked_spawns = linked_spawns.saturating_add(1);
            let mode = classify_requested_mode(sp.requested_model.as_deref());
            match mode {
                "inherit" => inherit_spawns = inherit_spawns.saturating_add(1),
                "tier_alias" => tier_alias_spawns = tier_alias_spawns.saturating_add(1),
                _ => explicit_override_spawns = explicit_override_spawns.saturating_add(1),
            }
            if parent_is_orch {
                orchestrator_parent_spawns = orchestrator_parent_spawns.saturating_add(1);
            }
            if child.bench.mid_turn_model_switches > 0 {
                child_orchestrator_spawns = child_orchestrator_spawns.saturating_add(1);
            }

            let child_primary = primary_model_of(child);
            let exact_match = sp.parent_active_model.eq_ignore_ascii_case(&child_primary);
            let active_rank = parse_model_id(&sp.parent_active_model).effort.rank();
            let child_rank = parse_model_id(&child_primary).effort.rank();

            if mode == "inherit" && sp.from_mid_turn_handoff {
                executor_step_inherited_spawns = executor_step_inherited_spawns.saturating_add(1);
            }

            let effort_downgraded = mode == "inherit"
                && child_rank.is_some_and(|child_r| {
                    active_rank.is_some_and(|act_r| child_r < act_r)
                        || (sp.from_mid_turn_handoff
                            && sp
                                .parent_max_effort_rank_at_spawn
                                .is_some_and(|max_r| child_r < max_r))
                });
            if effort_downgraded {
                effort_downgraded_spawns = effort_downgraded_spawns.saturating_add(1);
            }

            let key = (
                sp.tool.clone(),
                mode,
                sp.parent_active_model.clone(),
                child_primary,
                exact_match,
                effort_downgraded,
            );
            let cnt = pattern_counts.entry(key).or_insert(0);
            *cnt = cnt.saturating_add(1);
        }
    }

    let mut patterns: Vec<InheritancePatternRow> = pattern_counts
        .into_iter()
        .map(
            |(
                (
                    tool,
                    mode,
                    parent_active_model,
                    child_primary_model,
                    exact_match,
                    effort_downgraded,
                ),
                count,
            )| {
                InheritancePatternRow {
                    tool,
                    requested_mode: mode.to_owned(),
                    parent_active_model,
                    child_primary_model,
                    count,
                    exact_match,
                    effort_downgraded,
                }
            },
        )
        .collect();
    patterns.sort_unstable_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.tool.cmp(&b.tool))
            .then_with(|| a.requested_mode.cmp(&b.requested_mode))
            .then_with(|| a.parent_active_model.cmp(&b.parent_active_model))
            .then_with(|| a.child_primary_model.cmp(&b.child_primary_model))
    });

    SubagentInheritanceSummary {
        total_spawns,
        linked_spawns,
        unlinked_spawns,
        inherit_spawns,
        tier_alias_spawns,
        explicit_override_spawns,
        orchestrator_parent_spawns,
        executor_step_inherited_spawns,
        effort_downgraded_spawns,
        child_orchestrator_spawns,
        patterns,
    }
}

pub(super) struct AttributionConservationInputs<'a> {
    pub totals: &'a TokenTotals,
    pub metrics: &'a BenchmarkMetrics,
    pub telem: &'a TelemetrySummary,
    pub by_model: &'a [ModelTokenStats],
    pub by_effort: &'a [EffortTokenStats],
    pub subagent_inheritance: &'a SubagentInheritanceSummary,
}

/// Append the 14 model/effort/Orchestrator/inheritance/telemetry-attribution conservation checks.
pub(super) fn append_attribution_conservation_checks(
    checks: &mut Vec<String>,
    drift_count: &mut usize,
    inp: &AttributionConservationInputs<'_>,
) {
    let mut push = |name: &str, lhs: u64, rhs: u64| {
        if lhs == rhs {
            checks.push(format!("ok:{name}"));
        } else {
            *drift_count += 1;
            checks.push(format!("DRIFT:{name}:{lhs}!={rhs}"));
        }
    };

    let (mut e_tok, mut e_turns, mut e_fast, mut e_fast_tools) = (0u64, 0u64, 0u64, 0u64);
    for e in inp.by_effort {
        e_tok = e_tok.saturating_add(e.total_tokens);
        e_turns = e_turns.saturating_add(e.llm_turns);
        e_fast = e_fast.saturating_add(e.agy_fast_calls);
        for &v in e.agy_fast_by_tool.values() {
            e_fast_tools = e_fast_tools.saturating_add(v);
        }
    }
    let (mut m_fast, mut m_fast_tools) = (0u64, 0u64);
    for m in inp.by_model {
        m_fast = m_fast.saturating_add(m.agy_fast_calls);
        for &v in m.agy_fast_by_tool.values() {
            m_fast_tools = m_fast_tools.saturating_add(v);
        }
    }
    let cm = &inp.metrics.cache_miss_attribution;
    let si = inp.subagent_inheritance;
    let patterns_sum: u64 = si.patterns.iter().map(|p| p.count).sum();
    let attr = &inp.telem.attribution;
    let attr_model_sum: u64 = attr.by_model.iter().map(|m| m.calls).sum();
    let attr_effort_sum: u64 = attr.by_effort.iter().map(|e| e.calls).sum();
    let attr_hook_sum: u64 = attr.by_hook_tool.iter().map(|h| h.calls).sum();

    push("by_effort.total_tokens", e_tok, inp.totals.total_tokens);
    push("by_effort.llm_turns", e_turns, inp.totals.llm_turns);
    push(
        "by_effort.agy_fast_calls",
        e_fast,
        inp.totals.agy_fast_calls,
    );
    push(
        "by_effort.agy_fast_by_tool",
        e_fast_tools,
        inp.totals.agy_fast_calls,
    );
    push("by_model.agy_fast_calls", m_fast, inp.totals.agy_fast_calls);
    push(
        "by_model.agy_fast_by_tool",
        m_fast_tools,
        inp.totals.agy_fast_calls,
    );
    push(
        "cache_miss.model_switch_split",
        cm.orchestrator_handoff
            .saturating_add(cm.manual_model_switch),
        cm.model_switch,
    );
    push(
        "subagent_inheritance.spawns_total",
        si.linked_spawns.saturating_add(si.unlinked_spawns),
        si.total_spawns,
    );
    push(
        "subagent_inheritance.linked_modes",
        si.inherit_spawns
            .saturating_add(si.tier_alias_spawns)
            .saturating_add(si.explicit_override_spawns),
        si.linked_spawns,
    );
    push(
        "subagent_inheritance.patterns_count",
        patterns_sum,
        si.linked_spawns,
    );
    push(
        "telemetry.attribution_calls",
        attr.attributed_calls
            .saturating_add(attr.unattributed_calls),
        inp.telem.calls,
    );
    push(
        "telemetry.attribution_by_model",
        attr_model_sum,
        attr.attributed_calls,
    );
    push(
        "telemetry.attribution_by_effort",
        attr_effort_sum,
        attr.attributed_calls,
    );
    push(
        "telemetry.attribution_by_hook_tool",
        attr_hook_sum,
        attr.hook_attributed_calls,
    );
}

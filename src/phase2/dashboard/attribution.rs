//! Model-family, reasoning-effort, Orchestrator-handoff, and subagent-inheritance
//! aggregation and conservation verification for the unified dashboard ledger.

#![forbid(unsafe_code)]

use std::borrow::{Borrow, Cow};
use std::collections::{BTreeMap, HashMap};

use crate::phase2::benchmark::{
    AGY_FAST_TOOL_ORDER, AnalyzedSession, BenchmarkMetrics, SessionBenchAccum, TurnTokenRecord,
};
use crate::phase2::telemetry::TelemetrySummary;
use crate::utils::telemetry::attribution::model_matches_canonical;
use crate::utils::telemetry::{ReasoningEffort, canonical_model_label, parse_model_id};

use super::ledger::{TokenAccum, insert_unique_str};

use super::ledger_types::{
    ConservationCheck, EffortTokenStats, InheritancePatternRow, ModelTokenStats,
    ModelTransitionRow, OrchestratorSummary, SessionKindTokenStats, SessionLedgerRow,
    SubagentInheritanceSummary, SurfaceTokenStats, TimeBucketStats, TokenSavingsLedger,
    TokenTotals,
};

#[derive(Default)]
struct AttributionAccum {
    tokens: TokenAccum,
    agy_fast_tool_calls: [u64; AGY_FAST_TOOL_ORDER.len()],
}

impl AttributionAccum {
    fn add_turn(&mut self, t: &TurnTokenRecord, first_in_session: bool) {
        self.tokens.add_turn(t);
        if first_in_session {
            self.tokens.sessions = self.tokens.sessions.saturating_add(1);
        }
        for (dst, &src) in self
            .agy_fast_tool_calls
            .iter_mut()
            .zip(&t.agy_fast_tool_calls)
        {
            *dst = dst.saturating_add(u64::from(src));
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

pub(super) fn insert_unique_cow<'a>(list: &mut Vec<Cow<'a, str>>, val: Cow<'a, str>) -> bool {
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
/// `canonical_model_filter` must already be normalized via [`canonical_model_label`].
pub(super) fn build_model_and_effort_breakdowns(
    filtered_sessions: &[&AnalyzedSession],
    canonical_model_filter: Option<&str>,
) -> (Vec<ModelTokenStats>, Vec<EffortTokenStats>) {
    let mut by_model_map: BTreeMap<Cow<'_, str>, AttributionAccum> = BTreeMap::new();
    let mut by_effort_map: BTreeMap<ReasoningEffort, AttributionAccum> = BTreeMap::new();

    for s in filtered_sessions {
        let mut seen_models: Vec<Cow<'_, str>> = Vec::new();
        let mut seen_efforts: Vec<&'static str> = Vec::new();

        for t in &s.turns {
            let canon = canonical_model_label(&t.model);
            if canonical_model_filter.is_some_and(|m| canon != m) {
                continue;
            }
            let effort = parse_model_id(&canon).effort;
            let first_model = insert_unique_cow(&mut seen_models, canon.clone());
            by_model_map
                .entry(canon)
                .or_default()
                .add_turn(t, first_model);
            by_effort_map
                .entry(effort)
                .or_default()
                .add_turn(t, insert_unique_str(&mut seen_efforts, effort.as_str()));
        }
    }

    let mut by_model: Vec<ModelTokenStats> = by_model_map
        .into_iter()
        .map(|(model, acc)| {
            let parsed = parse_model_id(&model);
            ModelTokenStats {
                family: parsed.family,
                effort: parsed.effort.as_str().to_owned(),
                model: model.into_owned(),
                sessions: acc.tokens.sessions,
                llm_turns: acc.tokens.llm_turns,
                input_tokens: acc.tokens.input_tokens,
                cache_read_tokens: acc.tokens.cache_read_tokens,
                output_tokens: acc.tokens.output_tokens,
                total_tokens: acc.tokens.total_tokens(),
                estimated_thinking_tokens: acc.tokens.estimated_thinking_tokens,
                cache_hit_rate: acc.tokens.cache_hit_rate(),
                agy_fast_calls: acc.tokens.agy_fast_calls,
                agy_fast_by_tool: acc.tool_map(),
            }
        })
        .collect();
    by_model.sort_unstable_by(|a, b| {
        b.total_tokens
            .cmp(&a.total_tokens)
            .then_with(|| a.model.cmp(&b.model))
    });

    let mut efforts: Vec<_> = by_effort_map.into_iter().collect();
    efforts.sort_unstable_by(|(a, a_acc), (b, b_acc)| {
        b_acc
            .tokens
            .total_tokens()
            .cmp(&a_acc.tokens.total_tokens())
            .then_with(|| b.rank().cmp(&a.rank()))
            .then_with(|| a.as_str().cmp(b.as_str()))
    });
    let by_effort = efforts
        .into_iter()
        .map(|(effort, acc)| EffortTokenStats {
            effort: effort.as_str().to_owned(),
            sessions: acc.tokens.sessions,
            llm_turns: acc.tokens.llm_turns,
            input_tokens: acc.tokens.input_tokens,
            cache_read_tokens: acc.tokens.cache_read_tokens,
            output_tokens: acc.tokens.output_tokens,
            total_tokens: acc.tokens.total_tokens(),
            estimated_thinking_tokens: acc.tokens.estimated_thinking_tokens,
            cache_hit_rate: acc.tokens.cache_hit_rate(),
            agy_fast_calls: acc.tokens.agy_fast_calls,
            agy_fast_by_tool: acc.tool_map(),
        })
        .collect();
    (by_model, by_effort)
}

/// Summarize mid-turn Orchestrator handoffs, cache-miss attribution, and top directed model transitions.
/// `canonical_model_filter` must already be normalized via [`canonical_model_label`].
pub(super) fn build_orchestrator_summary(
    filtered_sessions: &[&AnalyzedSession],
    bench_accs: &[&SessionBenchAccum],
    metrics: &BenchmarkMetrics,
    canonical_model_filter: Option<&str>,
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

            for t in s.turns.iter().filter(|t| {
                canonical_model_filter.is_none_or(|m| model_matches_canonical(&t.model, m))
            }) {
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
            let to_canon = canonical_model_label(&tr.to_model);
            if canonical_model_filter.is_some_and(|m| to_canon != m) {
                continue;
            }
            let entry = transitions
                .entry((
                    canonical_model_label(&tr.from_model).into_owned(),
                    to_canon.into_owned(),
                ))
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

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct InheritancePattern<'a> {
    tool: &'a str,
    requested_mode: &'static str,
    parent_active_model: Cow<'a, str>,
    child_primary_model: Cow<'a, str>,
    child_start_model: Option<Cow<'a, str>>,
    exact_match: Option<bool>,
    effort_downgraded: Option<bool>,
}

fn primary_model_of(session: &AnalyzedSession) -> Cow<'_, str> {
    let mut counts: BTreeMap<Cow<'_, str>, u64> = BTreeMap::new();
    for t in &session.turns {
        let canon = canonical_model_label(&t.model);
        if canon == "(unknown)" {
            continue;
        }
        *counts.entry(canon).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .max_by(|(k_a, c_a), (k_b, c_b)| c_a.cmp(c_b).then_with(|| k_b.cmp(k_a)))
        .map_or(Cow::Borrowed("(unknown)"), |(k, _)| k)
}

/// Join parent `invoke_subagent`/`swarm(add)` edges against child sessions in the window
/// to verify actual model/effort inheritance and Orchestrator executor-step downgrades.
/// `canonical_model_filter` must already be normalized via [`canonical_model_label`].
pub(super) fn build_subagent_inheritance_summary<S: Borrow<AnalyzedSession>>(
    all_sessions: &[S],
    filtered_sessions: &[&AnalyzedSession],
    canonical_model_filter: Option<&str>,
) -> SubagentInheritanceSummary {
    // Reject ambiguous duplicate display IDs (`None`) instead of letting a later transcript
    // silently overwrite an earlier one and alter reported lineage on refresh.
    let mut child_by_id: HashMap<&str, Option<&AnalyzedSession>> =
        HashMap::with_capacity(all_sessions.len());
    for raw in all_sessions {
        let s = raw.borrow();
        child_by_id
            .entry(s.session_id.as_str())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(s));
    }
    let mut primary_model_cache: HashMap<&str, Cow<'_, str>> = HashMap::new();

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
    let mut pattern_counts: BTreeMap<InheritancePattern<'_>, u64> = BTreeMap::new();

    for parent in filtered_sessions {
        for sp in &parent.spawns {
            let parent_active_canon = canonical_model_label(&sp.parent_active_model);
            if canonical_model_filter.is_some_and(|m| parent_active_canon != m) {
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
            if sp.parent_had_handoff_at_spawn {
                orchestrator_parent_spawns = orchestrator_parent_spawns.saturating_add(1);
            }
            if child.bench.mid_turn_model_switches > 0 {
                child_orchestrator_spawns = child_orchestrator_spawns.saturating_add(1);
            }

            let child_primary_canon = primary_model_cache
                .entry(child.session_id.as_str())
                .or_insert_with(|| primary_model_of(child))
                .clone();
            let active_effort = parse_model_id(&parent_active_canon).effort;
            let child_effort = parse_model_id(&child_primary_canon).effort;
            let models_known = active_effort != ReasoningEffort::Unknown
                && child_effort != ReasoningEffort::Unknown;
            let exact_match = models_known.then(|| parent_active_canon == child_primary_canon);

            if mode == "inherit" && sp.from_mid_turn_handoff {
                executor_step_inherited_spawns = executor_step_inherited_spawns.saturating_add(1);
            }

            // Later switches or time-window truncation can change retained turns, never startup.
            let child_start_canon = child
                .startup_model
                .as_deref()
                .map(canonical_model_label)
                .filter(|model| model != "(unknown)");
            let parent_rank = if sp.from_mid_turn_handoff {
                active_effort.rank().max(sp.parent_max_effort_rank_at_spawn)
            } else {
                active_effort.rank()
            };
            let effort_downgraded = child_start_canon
                .as_deref()
                .filter(|_| mode == "inherit" && active_effort != ReasoningEffort::Unknown)
                .and_then(|model| parse_model_id(model).effort.rank())
                .zip(parent_rank)
                .map(|(start, parent)| start < parent);
            if effort_downgraded == Some(true) {
                effort_downgraded_spawns = effort_downgraded_spawns.saturating_add(1);
            }

            let key = InheritancePattern {
                tool: &sp.tool,
                requested_mode: mode,
                parent_active_model: parent_active_canon,
                child_primary_model: child_primary_canon,
                child_start_model: child_start_canon,
                exact_match,
                effort_downgraded,
            };
            *pattern_counts.entry(key).or_insert(0) += 1;
        }
    }

    let mut patterns: Vec<InheritancePatternRow> = pattern_counts
        .into_iter()
        .map(|(pattern, count)| InheritancePatternRow {
            tool: pattern.tool.to_owned(),
            requested_mode: pattern.requested_mode.to_owned(),
            parent_active_model: pattern.parent_active_model.into_owned(),
            child_primary_model: pattern.child_primary_model.into_owned(),
            child_start_model: pattern.child_start_model.map(Cow::into_owned),
            count,
            exact_match: pattern.exact_match,
            effort_downgraded: pattern.effort_downgraded,
        })
        .collect();
    patterns.sort_unstable_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.tool.cmp(&b.tool))
            .then_with(|| a.requested_mode.cmp(&b.requested_mode))
            .then_with(|| a.parent_active_model.cmp(&b.parent_active_model))
            .then_with(|| a.child_primary_model.cmp(&b.child_primary_model))
            .then_with(|| a.child_start_model.cmp(&b.child_start_model))
            .then_with(|| a.effort_downgraded.cmp(&b.effort_downgraded))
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

pub(super) struct ConservationInputs<'a> {
    pub totals: &'a TokenTotals,
    pub metrics: &'a BenchmarkMetrics,
    pub telem: &'a TelemetrySummary,
    pub by_model: &'a [ModelTokenStats],
    pub by_effort: &'a [EffortTokenStats],
    pub by_surface: &'a [SurfaceTokenStats],
    pub by_kind: &'a [SessionKindTokenStats],
    pub subagent_inheritance: &'a SubagentInheritanceSummary,
    pub sessions: &'a [SessionLedgerRow],
    pub series: &'a [TimeBucketStats],
    pub savings: &'a TokenSavingsLedger,
}

#[inline(never)]
fn push_check(checks: &mut Vec<String>, drift_count: &mut usize, name: &str, lhs: u64, rhs: u64) {
    if lhs == rhs {
        checks.push(format!("ok:{name}"));
    } else {
        *drift_count += 1;
        checks.push(format!("DRIFT:{name}:{lhs}!={rhs}"));
    }
}

/// Run all 30 exact-conservation checks across token totals, breakdowns, time series, savings,
/// and attribution tables.
pub(super) fn verify_conservation(inp: &ConservationInputs<'_>) -> ConservationCheck {
    let totals = inp.totals;
    let telem = inp.telem;
    let mut drift_count = 0usize;
    let mut checks = Vec::with_capacity(30);

    let (mut m_tok, mut m_turns) = (0u64, 0u64);
    for m in inp.by_model {
        m_tok = m_tok.saturating_add(m.total_tokens);
        m_turns = m_turns.saturating_add(m.llm_turns);
    }
    let (mut sf_sess, mut sf_tok) = (0u64, 0u64);
    for s in inp.by_surface {
        sf_sess = sf_sess.saturating_add(s.sessions);
        sf_tok = sf_tok.saturating_add(s.total_tokens);
    }
    let (mut k_sess, mut k_tok) = (0u64, 0u64);
    for k in inp.by_kind {
        k_sess = k_sess.saturating_add(k.sessions);
        k_tok = k_tok.saturating_add(k.total_tokens);
    }
    let (mut row_tok, mut row_turns) = (0u64, 0u64);
    for s in inp.sessions {
        row_tok = row_tok.saturating_add(s.total_tokens);
        row_turns = row_turns.saturating_add(s.llm_turns);
    }
    let (mut ts_tok, mut ts_calls, mut ts_saved, mut ts_rt, mut ts_surf, mut ts_tool) =
        (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    for b in inp.series {
        ts_tok = ts_tok.saturating_add(b.total_tokens);
        ts_calls = ts_calls.saturating_add(b.telemetry_calls);
        ts_saved = ts_saved.saturating_add(b.telemetry_tokens_saved);
        ts_rt = ts_rt.saturating_add(b.telemetry_round_trips_saved);
        for &v in b.by_surface.values() {
            ts_surf = ts_surf.saturating_add(v);
        }
        for &v in b.by_tool_saved.values() {
            ts_tool = ts_tool.saturating_add(v);
        }
    }

    let pairs = [
        (
            "totals.total_tokens",
            totals.total_tokens,
            totals
                .input_tokens
                .saturating_add(totals.cache_read_tokens)
                .saturating_add(totals.output_tokens),
        ),
        (
            "measured_direct.tokens_saved",
            inp.savings.measured_direct.tokens_saved,
            telem.tokens_saved,
        ),
        ("by_model.total_tokens", m_tok, totals.total_tokens),
        ("by_model.llm_turns", m_turns, totals.llm_turns),
        ("by_surface.sessions", sf_sess, totals.sessions),
        ("by_surface.total_tokens", sf_tok, totals.total_tokens),
        ("by_kind.sessions", k_sess, totals.sessions),
        ("by_kind.total_tokens", k_tok, totals.total_tokens),
        ("sessions.total_tokens", row_tok, totals.total_tokens),
        ("sessions.llm_turns", row_turns, totals.llm_turns),
        ("time_series.total_tokens", ts_tok, totals.total_tokens),
        ("time_series.telemetry_calls", ts_calls, telem.calls),
        (
            "time_series.telemetry_tokens_saved",
            ts_saved,
            telem.tokens_saved,
        ),
        (
            "time_series.telemetry_round_trips_saved",
            ts_rt,
            telem.round_trips_saved,
        ),
        ("time_series.by_surface", ts_surf, totals.total_tokens),
        ("time_series.by_tool_saved", ts_tool, telem.tokens_saved),
    ];
    for (name, lhs, rhs) in pairs {
        push_check(&mut checks, &mut drift_count, name, lhs, rhs);
    }
    append_attribution_conservation_checks(
        &mut checks,
        &mut drift_count,
        &AttributionConservationInputs {
            totals,
            metrics: inp.metrics,
            telem,
            by_model: inp.by_model,
            by_effort: inp.by_effort,
            subagent_inheritance: inp.subagent_inheritance,
        },
    );

    ConservationCheck {
        ok: drift_count == 0,
        drift_count,
        checks,
    }
}

struct AttributionConservationInputs<'a> {
    totals: &'a TokenTotals,
    metrics: &'a BenchmarkMetrics,
    telem: &'a TelemetrySummary,
    by_model: &'a [ModelTokenStats],
    by_effort: &'a [EffortTokenStats],
    subagent_inheritance: &'a SubagentInheritanceSummary,
}

/// Append the 14 model/effort/Orchestrator/inheritance/telemetry-attribution conservation checks.
fn append_attribution_conservation_checks(
    checks: &mut Vec<String>,
    drift_count: &mut usize,
    inp: &AttributionConservationInputs<'_>,
) {
    let mut push = |name: &str, lhs: u64, rhs: u64| push_check(checks, drift_count, name, lhs, rhs);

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

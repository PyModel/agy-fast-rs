//! Low-allocation slim JSONL step parser and planner-context tracker.
//!
//! Decodes non-`agy-fast` `GENERIC` tool-result steps without retaining large result bodies while
//! preserving full JSON validation and multi-window timestamp monotonicity invariants.

#![forbid(unsafe_code)]

use std::borrow::Cow;

use memchr::memmem;
use serde::Deserialize;

use super::cli_parse::extract_agy_fast_tool_name;
use super::types::{TranscriptMedia, TranscriptStep, parse_time_ms};

pub(super) enum ParsedStepLine {
    Empty,
    Full(Box<TranscriptStep>),
    SlimGeneric(Box<TranscriptStep>),
    Malformed,
}

pub(super) enum ParsedJsonlLine {
    Empty,
    Step(Box<TranscriptStep>),
    Malformed,
}

/// The two fields that decide whether a line matters to a bounded window.
#[derive(Deserialize)]
pub(super) struct StepHeader<'a> {
    #[serde(rename = "type", borrow, default)]
    pub(super) step_type: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    pub(super) created_at: Option<Cow<'a, str>>,
}

/// Minimal fields needed for non-`agy-fast` `GENERIC` steps so `serde_json` skips large tool
/// result bodies without heap allocations while still validating JSON syntax.
#[derive(Deserialize)]
#[serde(default)]
#[derive(Default)]
struct SlimGenericStep {
    step_index: Option<serde_json::Value>,
    id: Option<serde_json::Value>,
    call_id: Option<serde_json::Value>,
    tool_call_id: Option<serde_json::Value>,
    #[serde(rename = "type")]
    step_type: Option<String>,
    status: Option<String>,
    created_at: Option<String>,
    media: Option<Vec<TranscriptMedia>>,
}

impl SlimGenericStep {
    fn into_transcript_step(self) -> TranscriptStep {
        TranscriptStep {
            step_index: self.step_index,
            id: self.id,
            call_id: self.call_id,
            tool_call_id: self.tool_call_id,
            step_type: self.step_type,
            status: self.status,
            created_at: self.created_at,
            media: self.media,
            ..TranscriptStep::default()
        }
    }
}

/// Tracks whether the most recent `PLANNER_RESPONSE` invoked `agy-fast` or spawned a subagent,
/// deciding when subsequent `GENERIC` tool-result lines can take the low-allocation slim parser.
///
/// When constructed via [`Self::for_multi_window`] (for incremental states reused across arbitrary
/// future `[since_ms, until_ms]` windows), clearing active flags on a `USER_INPUT` or subsequent
/// `PLANNER_RESPONSE` is permitted only while timestamps stay monotonic (`t_planner <= t_sep <= t_generic`).
/// Because time windows are convex intervals, monotonic timestamps guarantee every window containing
/// both a planner call and a following `GENERIC` step also contains any timestamped boundary between
/// them. Any missing boundary timestamp or out-of-order timestamp fails closed to full parsing.
#[derive(Debug, Clone)]
pub(super) struct PlannerSlimTracker {
    multi_window: bool,
    last_planner_had_agy_fast: bool,
    last_planner_had_spawn: bool,
    last_planner_had_calls: bool,
    ever_had_special_planner: bool,
    max_seen_ts_ms: Option<i64>,
    monotonic_timestamps: bool,
}

impl PlannerSlimTracker {
    pub(super) const fn for_single_window() -> Self {
        Self {
            multi_window: false,
            last_planner_had_agy_fast: false,
            last_planner_had_spawn: false,
            last_planner_had_calls: false,
            ever_had_special_planner: false,
            max_seen_ts_ms: None,
            monotonic_timestamps: true,
        }
    }

    pub(super) const fn for_multi_window() -> Self {
        Self {
            multi_window: true,
            last_planner_had_agy_fast: false,
            last_planner_had_spawn: false,
            last_planner_had_calls: false,
            ever_had_special_planner: false,
            max_seen_ts_ms: None,
            monotonic_timestamps: true,
        }
    }

    pub(super) const fn can_attempt_slim_generic(&self) -> bool {
        if self.last_planner_had_agy_fast || self.last_planner_had_spawn {
            return false;
        }
        if self.multi_window && self.ever_had_special_planner && !self.monotonic_timestamps {
            return false;
        }
        true
    }

    fn record_timestamp(&mut self, ts: Option<i64>) -> bool {
        if let Some(t) = ts {
            if self.max_seen_ts_ms.is_some_and(|max_t| t < max_t) {
                self.monotonic_timestamps = false;
                return false;
            }
            self.max_seen_ts_ms = Some(self.max_seen_ts_ms.map_or(t, |m| m.max(t)));
        }
        true
    }

    fn accept_slim_generic(&mut self, slim: &SlimGenericStep) -> bool {
        if !self.multi_window {
            return true;
        }
        let ts = parse_time_ms(slim.created_at.as_deref());
        let ordered = self.record_timestamp(ts);
        ordered || !self.ever_had_special_planner
    }

    /// Update tracker state for a parsed step.
    pub(super) fn observe(&mut self, step: &TranscriptStep) {
        let ts = parse_time_ms(step.created_at.as_deref());
        if self.multi_window {
            let _ = self.record_timestamp(ts);
        }
        let can_clear = !self.multi_window || (ts.is_some() && self.monotonic_timestamps);
        match step.step_type.as_deref() {
            Some("USER_INPUT") => {
                if can_clear {
                    self.last_planner_had_agy_fast = false;
                    self.last_planner_had_spawn = false;
                    self.last_planner_had_calls = false;
                }
            }
            Some("SYSTEM_MESSAGE") if !self.last_planner_had_calls => {
                if can_clear {
                    self.last_planner_had_agy_fast = false;
                    self.last_planner_had_spawn = false;
                }
            }
            Some("PLANNER_RESPONSE") => {
                let calls = step.tool_calls.as_deref().unwrap_or(&[]);
                let has_calls = !calls.is_empty();
                let has_agy_fast = calls
                    .iter()
                    .any(|c| extract_agy_fast_tool_name(c).is_some());
                let has_spawn = calls
                    .iter()
                    .any(|c| matches!(c.name.as_deref(), Some("invoke_subagent" | "swarm")));
                if has_agy_fast || has_spawn {
                    self.ever_had_special_planner = true;
                }
                if can_clear {
                    self.last_planner_had_calls = has_calls;
                    self.last_planner_had_agy_fast = has_agy_fast;
                    self.last_planner_had_spawn = has_spawn;
                } else {
                    self.last_planner_had_calls |= has_calls;
                    self.last_planner_had_agy_fast |= has_agy_fast;
                    self.last_planner_had_spawn |= has_spawn;
                }
            }
            _ => {}
        }
    }
}

pub(super) fn parse_transcript_jsonl_line(raw_line: &str) -> ParsedJsonlLine {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return ParsedJsonlLine::Empty;
    }
    if !trimmed.starts_with('{') {
        return ParsedJsonlLine::Malformed;
    }
    match serde_json::from_str::<TranscriptStep>(trimmed) {
        Ok(step) => ParsedJsonlLine::Step(Box::new(step)),
        Err(_) => ParsedJsonlLine::Malformed,
    }
}

pub(super) fn parse_transcript_line_with_slim(
    raw_line: &str,
    has_valid_step: bool,
    tracker: &mut PlannerSlimTracker,
) -> ParsedStepLine {
    if has_valid_step
        && tracker.can_attempt_slim_generic()
        && memmem::find(raw_line.as_bytes(), b"\"GENERIC\"").is_some()
        && let Ok(slim) = serde_json::from_str::<SlimGenericStep>(raw_line)
        && slim.step_type.as_deref() == Some("GENERIC")
        && tracker.accept_slim_generic(&slim)
    {
        return ParsedStepLine::SlimGeneric(Box::new(slim.into_transcript_step()));
    }
    match parse_transcript_jsonl_line(raw_line) {
        ParsedJsonlLine::Empty => ParsedStepLine::Empty,
        ParsedJsonlLine::Step(step) => ParsedStepLine::Full(step),
        ParsedJsonlLine::Malformed => ParsedStepLine::Malformed,
    }
}

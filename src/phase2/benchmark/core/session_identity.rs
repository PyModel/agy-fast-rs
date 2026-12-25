//! Whole-session identity scanning and inclusive time-window filtering.

use serde_json::Value;

use super::cli_parse::extract_agy_fast_tool_name;
use super::types::{
    LoadedSession, SUBAGENT_MESSAGE_SENDER_RE, SessionIdentity, SessionKind, TranscriptStep,
    parse_time_ms,
};

const STARTUP_SNAPSHOT_MARKER: &str = "[agy-fast startup snapshot]";

/// Accumulates the facts that identify a session, one step at a time.
#[derive(Debug, Default, Clone)]
pub(super) struct IdentityScan {
    has_user_request: bool,
    has_swarm_worker_tool: bool,
    has_subagent_signal: bool,
    has_startup_snapshot: bool,
    seen_first_planner: bool,
    startup_model: Option<String>,
}

impl IdentityScan {
    /// Whether steps of this type can change the identity.
    pub(super) fn is_relevant(step_type: Option<&str>) -> bool {
        matches!(
            step_type,
            Some("USER_INPUT" | "SYSTEM_MESSAGE" | "PLANNER_RESPONSE")
        )
    }

    /// Record an unreadable, oversized, or malformed transcript line.
    ///
    /// If no `PLANNER_RESPONSE` has been seen yet, the dropped line might have been the first
    /// planner turn, so startup model evidence remains unestablished (`None`).
    pub(super) fn observe_unparsed_line(&mut self) {
        if !self.seen_first_planner {
            self.seen_first_planner = true;
        }
    }

    pub(super) fn observe(&mut self, step: &TranscriptStep) {
        let content = step.content.as_ref().and_then(Value::as_str);
        match step.step_type.as_deref() {
            Some("USER_INPUT") => {
                let text = content.unwrap_or("");
                let has_media = step.media.as_ref().is_some_and(|m| !m.is_empty());
                self.has_user_request |= has_media || !text.trim().is_empty();
                self.has_startup_snapshot |=
                    text.contains(STARTUP_SNAPSHOT_MARKER) && text.contains("SessionStart");
            }
            Some("SYSTEM_MESSAGE") => {
                let Some(text) = content else { return };
                self.has_startup_snapshot |= text.contains(STARTUP_SNAPSHOT_MARKER);
                self.has_subagent_signal |= SUBAGENT_MESSAGE_SENDER_RE
                    .as_ref()
                    .and_then(|re| re.captures(text))
                    .and_then(|caps| caps.get(1))
                    .is_some_and(|sender| !sender.as_str().contains("/task-"));
            }
            Some("PLANNER_RESPONSE") => {
                if !self.seen_first_planner {
                    self.seen_first_planner = true;
                    let canon = crate::utils::telemetry::canonical_model_label(
                        step.model.as_deref().unwrap_or(""),
                    );
                    if canon != "(unknown)" {
                        self.startup_model = Some(canon.into_owned());
                    }
                }
                for call in step.tool_calls.iter().flatten() {
                    match call.name.as_deref() {
                        Some("read_board" | "post_message" | "swarm_wait") => {
                            self.has_swarm_worker_tool = true;
                        }
                        Some("send_message") => self.has_subagent_signal = true,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn estimated_bytes(&self) -> usize {
        self.startup_model.as_ref().map_or(0, String::len)
    }

    pub(super) fn finish(&self) -> SessionIdentity {
        let kind = if self.has_user_request {
            SessionKind::Main
        } else if self.has_swarm_worker_tool {
            SessionKind::Swarm
        } else if self.has_subagent_signal {
            SessionKind::Subagent
        } else {
            SessionKind::Main
        };
        SessionIdentity {
            kind,
            has_startup_snapshot: self.has_startup_snapshot,
            startup_model: self.startup_model.clone(),
        }
    }
}

#[must_use]
pub fn classify_session_kind(steps: &[TranscriptStep]) -> SessionKind {
    let mut scan = IdentityScan::default();
    for step in steps {
        scan.observe(step);
    }
    scan.finish().kind
}

#[must_use]
pub fn session_uses_agy_fast(steps: &[TranscriptStep]) -> bool {
    for step in steps {
        if step.step_type.as_deref() != Some("PLANNER_RESPONSE") {
            continue;
        }
        if let Some(calls) = &step.tool_calls
            && calls
                .iter()
                .any(|c| extract_agy_fast_tool_name(c).is_some())
        {
            return true;
        }
    }
    false
}

impl LoadedSession {
    /// Filter steps to the inclusive `[since_ms, until_ms]` window while preserving the
    /// whole-session [`SessionIdentity`] computed when loading the transcript.
    #[must_use]
    pub fn filter_by_time(&self, since_ms: Option<i64>, until_ms: Option<i64>) -> Self {
        let window = TimeWindow { since_ms, until_ms };
        let steps = self
            .steps
            .iter()
            .filter(|step| window.contains(step.created_at.as_deref()))
            .cloned()
            .collect();
        Self {
            steps,
            identity: self.identity.clone(),
        }
    }
}

#[must_use]
pub fn filter_steps_by_time(
    steps: &[TranscriptStep],
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> LoadedSession {
    LoadedSession::new(steps.to_vec()).filter_by_time(since_ms, until_ms)
}

/// Inclusive step filter. An unbounded window also keeps steps without a timestamp.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct TimeWindow {
    pub(super) since_ms: Option<i64>,
    pub(super) until_ms: Option<i64>,
}

impl TimeWindow {
    pub(super) fn is_unbounded(self) -> bool {
        self.since_ms.is_none() && self.until_ms.is_none()
    }

    pub(super) fn contains(self, created_at: Option<&str>) -> bool {
        self.is_unbounded()
            || parse_time_ms(created_at).is_some_and(|ms| {
                self.since_ms.is_none_or(|since| ms >= since)
                    && self.until_ms.is_none_or(|until| ms <= until)
            })
    }
}

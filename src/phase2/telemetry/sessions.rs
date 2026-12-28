//! Measured session and request coverage. A connection need not serve exactly one conversation.
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{TelemetryEvent, TelemetrySurface};
use crate::utils::telemetry::HookOutcome;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHealth {
    pub tool_calls: u64,
    pub calls_with_session: u64,
    pub calls_with_root: u64,
    pub sessions: usize,
    pub roots: usize,
    pub children: usize,
    pub roots_with_start: usize,
    pub failed_checks: u64,
    pub check_failure_calls: u64,
    pub other_tool_errors: u64,
    pub hook_success: u64,
    pub hook_failed: u64,
    pub hook_unknown: u64,
    pub matched_requests: u64,
    pub unmatched_calls: u64,
    pub unmatched_observations: u64,
}

type Session<'a> = (usize, &'a str);

#[derive(Default)]
pub(super) struct SessionCounts<'a> {
    health: SessionHealth,
    sessions: HashSet<Session<'a>>,
    roots: HashSet<Session<'a>>,
    children: HashSet<Session<'a>>,
    starts: HashSet<Session<'a>>,
    requests: HashMap<(Session<'a>, &'a str), Request<'a>>,
}

#[derive(Default)]
struct Request<'a> {
    direct: Option<&'a TelemetryEvent>,
    observation: Option<&'a TelemetryEvent>,
    invalid: bool,
}

fn session_key(key: Option<&str>) -> Option<&str> {
    key.filter(|s| s.len() == 16 && s.bytes().all(|c| c.is_ascii_hexdigit()))
}

pub(super) fn observed_tool(ev: &TelemetryEvent) -> Option<&'static str> {
    ev.observed_tool
        .as_deref()
        .and_then(|raw| crate::runtime::resolve_cli_tool_alias(Some(raw)))
        .map(crate::runtime::CliCanonicalTool::as_str)
}

impl Request<'_> {
    fn matched(&self) -> bool {
        let (Some(direct), Some(hook)) = (self.direct, self.observation) else {
            return false;
        };
        !self.invalid
            && hook.observed_surface == Some(direct.surface)
            && observed_tool(hook) == Some(direct.tool_name())
            && !matches!((&direct.root_session_key, &hook.root_session_key), (Some(a), Some(b)) if a != b)
    }
}

impl<'a> SessionCounts<'a> {
    // Reject collisions even if a filter would otherwise hide a duplicate.
    fn request(&mut self, ev: &'a TelemetryEvent, selected: bool, hook: bool) {
        let Some(key) = ev.request_key.as_deref() else {
            return;
        };
        let Some(session) = session_key(ev.session_key.as_deref()) else {
            return;
        };
        let pair = self
            .requests
            .entry(((ev.source_index, session), key))
            .or_default();
        let side = if hook {
            &mut pair.observation
        } else {
            &mut pair.direct
        };
        pair.invalid |= !selected || side.replace(ev).is_some();
    }

    pub(super) fn direct(&mut self, ev: &'a TelemetryEvent, selected: bool, until: Option<u64>) {
        if ev.surface == TelemetrySurface::Hook {
            // A surface or tool filter must not hide a known startup in this store.
            if ev.tool_name() == "session_start"
                && until.is_none_or(|t| ev.ts_ms <= t)
                && ev.ok
                && let Some(key) = session_key(ev.session_key.as_deref())
            {
                self.starts.insert((ev.source_index, key));
            }
            return;
        }
        self.request(ev, selected, false);
        if !selected {
            return;
        }
        self.health.tool_calls += 1;
        self.health.failed_checks += u64::from(ev.checks_failed);
        if ev.checks_failed > 0 {
            self.health.check_failure_calls += 1;
        } else if !ev.ok {
            self.health.other_tool_errors += 1;
        }
        let session = session_key(ev.session_key.as_deref());
        if let Some(key) = session {
            self.health.calls_with_session += 1;
            self.sessions.insert((ev.source_index, key));
        }
        if let Some(root) = session_key(ev.root_session_key.as_deref()) {
            self.health.calls_with_root += 1;
            self.roots.insert((ev.source_index, root));
            if let Some(child) = session.filter(|&key| key != root) {
                self.children.insert((ev.source_index, child));
            }
        }
    }

    pub(super) fn observe(&mut self, ev: &'a TelemetryEvent, selected: bool) {
        self.request(ev, selected, true);
        if selected {
            match ev.observed_outcome.unwrap_or(HookOutcome::Unknown) {
                HookOutcome::Success => self.health.hook_success += 1,
                HookOutcome::Failed => self.health.hook_failed += 1,
                HookOutcome::Unknown => self.health.hook_unknown += 1,
            }
        }
    }

    pub(super) fn finish(mut self) -> SessionHealth {
        let h = &mut self.health;
        h.sessions = self.sessions.len();
        h.roots = self.roots.len();
        h.children = self.children.len();
        h.roots_with_start = self.roots.intersection(&self.starts).count();
        h.matched_requests = self.requests.values().filter(|p| p.matched()).count() as u64;
        h.unmatched_calls = h.tool_calls - h.matched_requests;
        h.unmatched_observations =
            h.hook_success + h.hook_failed + h.hook_unknown - h.matched_requests;
        self.health
    }
}

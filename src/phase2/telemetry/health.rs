//! Coverage is independent of the number of matching calls. A rejected row has no reliable
//! timestamp or tool, and a dropped call need not share the identity of the next successful write.
use serde::{Deserialize, Serialize};

use super::{ReadEventsResult, TelemetryFilter};
use crate::utils::telemetry::dropped_event_count;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Coverage {
    #[default]
    Complete,
    Partial,
    Unavailable,
}

impl Coverage {
    #[must_use]
    pub const fn is_complete(self) -> bool {
        matches!(self, Self::Complete)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ReadHealth {
    pub coverage: Coverage,
    pub dropped_events: u64,
}

impl ReadHealth {
    #[must_use]
    pub fn new(read: &ReadEventsResult, filter: &TelemetryFilter) -> Self {
        let dropped_events =
            dropped_event_count(read.events.iter().chain(&read.gap_markers).filter(|ev| {
                ev.dropped > 0
                    && filter.since_ms.is_none_or(|t| ev.ts_ms >= t)
                    && filter.until_ms.is_none_or(|t| ev.ts_ms <= t)
            }));
        let coverage = if (read.read_errors > 0 || read.unsupported_lines > 0)
            && read.events.is_empty()
            && read.hook_attributions.is_empty()
            && read.gap_markers.is_empty()
        {
            Coverage::Unavailable
        } else if read.read_errors > 0
            || read.corrupt_lines > 0
            || read.unsupported_lines > 0
            || dropped_events > 0
        {
            Coverage::Partial
        } else {
            Coverage::Complete
        };
        Self {
            coverage,
            dropped_events,
        }
    }

    /// What to do about unsupported records, with a leading space, when they are the only fault.
    ///
    /// `legacy_count` is the number of them that an older version wrote.
    #[must_use]
    pub fn schema_advice(&self, read: &ReadEventsResult, legacy_count: usize) -> String {
        let mut advice = String::new();
        if read.corrupt_lines > 0 || read.read_errors > 0 || self.dropped_events > 0 {
            return advice;
        }
        if read.unsupported_lines > legacy_count {
            advice.push_str(" Upgrade agy-fast to read newer schema records.");
        }
        if legacy_count > 0 {
            advice.push_str(" Reload older MCP sessions, then run `agy-fast telemetry prune --legacy` to remove older schema records (newer schema records are preserved).");
        }
        advice
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_advice_names_the_action_that_helps() {
        let advice = |unsupported_lines, corrupt_lines, legacy_count| {
            let read = ReadEventsResult {
                corrupt_lines,
                unsupported_lines,
                ..ReadEventsResult::default()
            };
            let health = ReadHealth::new(&read, &TelemetryFilter::default());
            let text = health.schema_advice(&read, legacy_count);
            (text.contains("prune --legacy"), text.contains("Upgrade"))
        };
        assert_eq!(advice(3, 0, 3), (true, false), "only older records");
        assert_eq!(advice(3, 0, 0), (false, true), "only newer records");
        assert_eq!(advice(3, 0, 1), (true, true), "both");
        assert_eq!(advice(3, 1, 3), (false, false), "another fault");
        assert_eq!(advice(0, 0, 0), (false, false), "no fault");
    }
}

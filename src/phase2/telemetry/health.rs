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
}

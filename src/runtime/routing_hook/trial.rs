//! A randomized trial of the reminders after a compaction, for local builds only.
//!
//! Build with `AGY_FAST_REMINDER_TRIAL=1`. Such a build gives these reminders, withholds a random
//! half of them and appends every decision to `reminder-trial.jsonl` in the cache directory, which
//! `scripts/reminder_trial.py` compares. Release builds never give them and never write the file.

use std::io::Write;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::anchor::TranscriptAnchor;
use super::streak::transcript_path;
use crate::utils::fs_utils::{open_append_nofollow, random_hex_bytes};

pub(super) const ENABLED: bool = option_env!("AGY_FAST_REMINDER_TRIAL").is_some();
/// A reminder that was due and not shown. It counts like a shown one, so that both groups reach
/// their next reminder by the same rule.
pub(super) const WITHHELD: u8 = b'w';

const LOG_FILE: &str = "reminder-trial.jsonl";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Arm {
    Sent,
    Withheld,
}

impl Arm {
    pub(super) fn draw() -> Self {
        // The hex digits are uniform, and half of them sort before `8`.
        if random_hex_bytes(1).as_str() < "8" {
            Self::Sent
        } else {
            Self::Withheld
        }
    }
}

/// Appends one decision. `position` is the end of the transcript at the decision, with
/// the hashes that show whether the transcript was replaced later.
pub(super) fn log(
    routing_dir: &Path,
    conversation: &str,
    payload: &Value,
    arm: Arm,
    searches: usize,
    position: Option<TranscriptAnchor>,
    started: Instant,
) {
    // Beside the routing directory, whose files are deleted after a week.
    let Some(cache_dir) = routing_dir.parent() else {
        return;
    };
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let entry = json!({
        "v": 1,
        "tsMs": u64::try_from(ts_ms).unwrap_or(u64::MAX),
        "conversationId": conversation,
        "arm": match arm { Arm::Sent => "sent", Arm::Withheld => "withheld" },
        "searches": searches,
        "transcriptPath": transcript_path(payload),
        "offset": position.map(|p| p.offset),
        "headHash": position.map(|p| format!("{:016x}", p.head_hash)),
        "tailHash": position.map(|p| format!("{:016x}", p.tail_hash)),
        "hookUs": u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
    });
    // One write, so that lines of parallel sessions do not mix.
    let _ = open_append_nofollow(&cache_dir.join(LOG_FILE))
        .and_then(|mut file| file.write_all(format!("{entry}\n").as_bytes()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_arms_are_drawn_about_equally() {
        let sent = (0..2_000).filter(|_| Arm::draw() == Arm::Sent).count();
        // Ten standard deviations around 1,000.
        assert!((776..=1_224).contains(&sent), "{sent}");
    }

    #[test]
    fn a_decision_is_one_line_beside_the_routing_directory()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let routing = tmp.path().join("routing");
        let payload = json!({"transcriptPath": "/t.jsonl"});
        let position = TranscriptAnchor {
            offset: 7,
            head_hash: 0xa,
            tail_hash: u64::MAX,
            dev: 1,
            ino: 2,
        };
        for arm in [Arm::Sent, Arm::Withheld] {
            log(
                &routing,
                "conv",
                &payload,
                arm,
                12,
                Some(position),
                Instant::now(),
            );
        }
        let text = std::fs::read_to_string(tmp.path().join(LOG_FILE))?;
        let rows = text
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        let arms: Vec<_> = rows.iter().filter_map(|r| r["arm"].as_str()).collect();
        assert_eq!(arms, ["sent", "withheld"]);
        for row in &rows {
            assert_eq!(row["conversationId"], "conv");
            assert_eq!(row["transcriptPath"], "/t.jsonl");
            assert_eq!((&row["searches"], &row["offset"]), (&json!(12), &json!(7)));
            assert_eq!(row["headHash"], "000000000000000a");
            assert_eq!(row["tailHash"], "ffffffffffffffff");
        }
        Ok(())
    }
}

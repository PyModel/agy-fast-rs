//! `routing-hook` of a trial build gives one more reminder after each compaction once the first
//! three are used. A release build stops after three.
//!
//! The tests of the trial need such a build:
//! `AGY_FAST_REMINDER_TRIAL=1 cargo nextest run --run-ignored all --test routing_hook_rearm`

#![forbid(unsafe_code)]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");
const CONV: &str = "c0ffee00-0000-4000-8000-0000000000c1";
/// A trial build shows only a random half of the reminders after a compaction.
const TRIAL: bool = option_env!("AGY_FAST_REMINDER_TRIAL").is_some();

struct Session {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    transcript: PathBuf,
}

impl Session {
    fn new() -> TestResult<Self> {
        let tmp = tempfile::tempdir()?;
        // The strict cache checks require a home without symlinks. On Windows, `canonicalize`
        // gives a verbatim path, which no real home has.
        let home = if cfg!(windows) {
            tmp.path().to_path_buf()
        } else {
            fs::canonicalize(tmp.path())?
        };
        let transcript = home.join("transcript.jsonl");
        fs::write(
            &transcript,
            "{\"type\":\"USER_INPUT\",\"content\":\"hi\"}\n",
        )?;
        Ok(Self {
            _tmp: tmp,
            home,
            transcript,
        })
    }

    fn cache(&self) -> PathBuf {
        self.home.join(".gemini").join("cache").join("agy-fast")
    }

    fn append(&self, step: &Value) -> TestResult {
        let mut file = OpenOptions::new().append(true).open(&self.transcript)?;
        writeln!(file, "{step}")?;
        Ok(())
    }

    fn compact(&self) -> TestResult {
        self.append(&json!({"type": "CHECKPOINT", "content": "# Resuming from a compaction"}))
    }

    fn hook(&self, event: &str, extra: &Value) -> TestResult<Value> {
        let mut payload = json!({
            "hookEventName": event,
            "conversationId": CONV,
            "cwd": self.home,
            "transcriptPath": self.transcript,
        });
        if let (Some(all), Some(extra)) = (payload.as_object_mut(), extra.as_object()) {
            all.extend(extra.clone());
        }
        let mut cmd = Command::new(BIN);
        cmd.arg("routing-hook")
            .current_dir(&self.home)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("AGY_FAST_AUTO_UPDATE", "off")
            .env("AGY_FAST_TELEMETRY", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for key in [
            "GEMINI_HOME",
            "AGY_FAST_CACHE_DIR",
            "AGY_FAST_TELEMETRY_DIR",
            "AGY_FAST_ROUTING_REMINDERS",
            "AGY_FAST_INVOKED_AS",
            "ANTIGRAVITY_LS_VERSION",
        ] {
            cmd.env_remove(key);
        }
        let mut child = cmd.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload.to_string().as_bytes())?;
        }
        let out = child.wait_with_output()?;
        assert!(out.status.success(), "routing-hook exited {:?}", out.status);
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    /// One turn: a shell search, then the hook before the next model call. Whether it reminded.
    fn search(&self) -> TestResult<bool> {
        let call = json!({"id": "1", "name": "run_command", "args": {"CommandLine": "rg foo src"}});
        self.hook("PostToolUse", &json!({"toolCall": call}))?;
        self.append(&json!({"type": "PLANNER_RESPONSE", "tool_calls": [{"name": "run_command"}]}))?;
        self.reminded()
    }

    fn reminded(&self) -> TestResult<bool> {
        let out = self.hook("PreInvocation", &json!({}))?;
        let text = out.pointer("/injectSteps/0/systemMessage/systemMessage");
        assert_eq!(text.is_none(), out == json!({}), "{out}");
        Ok(text
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains("shell searches")))
    }

    /// The searches at which `count` turns got a reminder, starting from 1.
    fn search_times(&self, count: usize) -> TestResult<Vec<usize>> {
        let mut reminded = Vec::new();
        for n in 1..=count {
            if self.search()? {
                reminded.push(n);
            }
        }
        Ok(reminded)
    }

    /// The marker of the last reminder decision: `r` for shown and `w` for withheld.
    fn markers(&self) -> TestResult<String> {
        Ok(fs::read_to_string(self.cache().join("routing").join(CONV))?)
    }
}

fn log_of(cache: &Path) -> TestResult<Vec<Value>> {
    let path = cache.join("reminder-trial.jsonl");
    if !path.exists() {
        return Ok(Vec::new());
    }
    Ok(fs::read_to_string(path)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

#[test]
fn a_release_build_stops_after_three_reminders() -> TestResult {
    if TRIAL {
        return Ok(());
    }
    let session = Session::new()?;
    assert_eq!(session.search_times(21)?, [3, 9, 21]);
    for _ in 0..2 {
        session.compact()?;
        assert_eq!(session.search_times(50)?, [0_usize; 0]);
    }
    // The marker of an unused compaction, which an earlier trial build recorded.
    let markers = session.cache().join("routing").join(CONV);
    fs::write(
        &markers,
        format!("{}p{}", session.markers()?, "s".repeat(50)),
    )?;
    assert!(!session.reminded()?);
    assert_eq!(session.markers()?.matches(['r', 'w']).count(), 3);
    assert_eq!(log_of(&session.cache())?, Vec::<Value>::new());
    let baseline = session
        .cache()
        .join("routing")
        .join(format!("{CONV}.compact"));
    assert!(!baseline.exists(), "a release build does no trial work");
    Ok(())
}

#[test]
#[ignore = "needs a build with AGY_FAST_REMINDER_TRIAL=1"]
fn each_compaction_allows_one_more_reminder() -> TestResult {
    let session = Session::new()?;
    // This compaction is older than the last of the first three reminders, so it allows nothing.
    session.compact()?;
    assert_eq!(session.search_times(21)?, [3, 9, 21]);
    assert_eq!(session.search_times(14)?, [0_usize; 0], "the limit holds");

    session.compact()?;
    let shown = session.reminded()?;
    assert_eq!(
        session.search_times(24)?,
        [0_usize; 0],
        "one per compaction"
    );

    let markers = session.markers()?;
    assert_eq!(markers.matches('p').count(), 1, "{markers}");
    assert_eq!(markers.matches('w').count(), usize::from(!shown));
    let log = log_of(&session.cache())?;
    let row = log.first().ok_or("a trial build logs the decision")?;
    assert_eq!(log.len(), 1);
    assert_eq!(row["arm"], if shown { "sent" } else { "withheld" });
    assert_eq!(row["searches"], 14);
    assert_eq!(row["conversationId"], CONV);
    let offset = row["offset"].as_u64().ok_or("the decision has an offset")?;
    assert!(offset < fs::metadata(&session.transcript)?.len());

    // The last one was ignored, so the gap is 24 now, and 24 searches have passed.
    session.compact()?;
    session.reminded()?;
    assert_eq!(session.markers()?.matches(['r', 'w']).count(), 5);
    Ok(())
}

#[test]
fn a_replaced_transcript_allows_no_reminder() -> TestResult {
    let session = Session::new()?;
    assert_eq!(session.search_times(33)?, [3, 9, 21]);
    fs::write(
        &session.transcript,
        "{\"type\":\"CHECKPOINT\",\"content\":\"other\"}\n",
    )?;
    assert!(!session.reminded()?);
    assert!(!session.reminded()?);
    fs::remove_file(&session.transcript)?;
    assert!(!session.reminded()?);
    assert!(!session.markers()?.contains(['p', 'w']));
    Ok(())
}

#[test]
#[ignore = "needs a build with AGY_FAST_REMINDER_TRIAL=1"]
fn an_unused_compaction_ends_with_its_transcript() -> TestResult {
    for delete in [false, true] {
        let session = Session::new()?;
        assert_eq!(session.search_times(21)?, [3, 9, 21]);
        session.compact()?;
        assert!(!session.search()?);
        assert!(session.markers()?.ends_with('p'));

        if delete {
            fs::remove_file(&session.transcript)?;
            assert!(!session.reminded()?);
        }
        fs::write(&session.transcript, "{\"type\":\"USER_INPUT\"}\n")?;
        assert_eq!(session.search_times(15)?, [0_usize; 0]);
        let markers = session.markers()?;
        assert_eq!(markers.matches('q').count(), 1, "{markers}");

        session.compact()?;
        session.reminded()?;
        assert!(
            session.markers()?.ends_with(['r', 'w']),
            "a new compaction counts"
        );
    }
    Ok(())
}

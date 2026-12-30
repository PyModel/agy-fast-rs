use std::fs;
use std::path::Path;

use agy_fast::phase2::benchmark::{
    AnalyzeOptions, LoadedSession, analyze_paths_by_usage, analyze_transcript_sessions,
    collect_transcript_files, format_usage_split_markdown, load_transcript_jsonl,
};
use serde_json::json;

use super::{TestResult, real_home};

fn set_mtime(path: &Path, epoch_ms: u64) -> TestResult {
    fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(epoch_ms))?;
    Ok(())
}

/// Out-of-window data may be skipped for speed, but never when that changes a metric.
#[test]
fn d8_windowed_analysis_matches_a_full_parse() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let brain = tmp.path().join("brain");
    let planner = |at: &str, query: &str| {
        json!({
            "type": "PLANNER_RESPONSE", "created_at": at, "input_tokens": 20_000, "output_tokens": 50,
            "tool_calls": [{"id": "c", "name": "call_mcp_tool", "args": {
                "ServerName": "agy-fast_fast", "ToolName": "batch_search",
                "Arguments": {"queries": [{"type": "text", "pattern": query, "created_at": "2026-01-01T00:00:00Z"}]}
            }}]
        })
        .to_string()
    };
    let generic = |at: &str, body: &str| {
        json!({"type": "GENERIC", "tool_call_id": "c", "created_at": at, "content": body})
            .to_string()
    };
    let request =
        json!({"type": "USER_INPUT", "created_at": "2026-12-01T00:00:00Z", "content": "go"})
            .to_string();
    let (old, new) = ("2026-12-01T00:00:01Z", "2026-12-19T00:00:01Z");
    let old_ms = 1_796_083_300_000;
    let sessions: [(&str, Vec<String>, Option<u64>); 6] = [
        // The opening request lies before the window but still makes this a main session.
        (
            "spans",
            vec![
                request.clone(),
                planner(old, "a"),
                generic(old, "x"),
                planner(new, "b"),
                generic(new, "... [truncated: y"),
            ],
            None,
        ),
        // An old file clock must not hide a step inside the window, in any order.
        (
            "old-clock",
            vec![planner(new, "c"), generic(new, "ok")],
            Some(old_ms),
        ),
        (
            "out-of-order",
            vec![planner(new, "d"), generic(old, "late")],
            None,
        ),
        // A last line larger than the tail has no readable timestamp there.
        (
            "long-tail",
            vec![planner(new, "e"), generic(new, &"z".repeat(200_000))],
            Some(old_ms),
        ),
        (
            "only-old",
            vec![request, planner(old, "f"), generic(old, "x")],
            Some(old_ms),
        ),
        (
            "corrupt",
            vec!["{broken".to_owned(), "nope".to_owned()],
            Some(old_ms),
        ),
    ];
    for (name, lines, mtime) in &sessions {
        let logs = brain.join(name).join(".system_generated/logs");
        fs::create_dir_all(&logs)?;
        let file = logs.join("transcript_full.jsonl");
        fs::write(&file, lines.join("\n"))?;
        if let Some(ms) = mtime {
            set_mtime(&file, *ms)?;
        }
    }

    let since = agy_fast::phase2::benchmark::parse_time_ms(Some("2026-12-18T00:00:00Z"));
    let mut opts = AnalyzeOptions {
        since_ms: since,
        ..AnalyzeOptions::default()
    };
    let split = analyze_paths_by_usage(&[brain.to_string_lossy().into_owned()], &mut opts)?;

    let mut names: Vec<_> = sessions.iter().collect();
    names.sort_by_key(|(name, ..)| *name);
    let reference: Vec<LoadedSession> = names
        .iter()
        .map(|(_, lines, _)| load_transcript_jsonl(&lines.join("\n")).filter_by_time(since, None))
        .collect();
    assert_eq!(split.overall, analyze_transcript_sessions(&reference));
    assert_eq!(split.overall.sessions, 4);
    assert_eq!(split.overall.agy_truncated_calls, 1);
    assert_eq!(
        opts.skipped_files.len(),
        1,
        "corruption must stay visible: {:?}",
        opts.skipped_files
    );
    Ok(())
}

#[test]
fn d8_parallel_discovery_finds_every_session_once() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let brain = real_home(&tmp)?.join("brain");
    let mut expected = Vec::new();
    for i in 0..150 {
        let logs = brain
            .join(format!("s{i:03}"))
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs)?;
        let name = if i % 2 == 0 {
            "transcript_full.jsonl"
        } else {
            "transcript.jsonl"
        };
        fs::write(logs.join(name), "{}\n")?;
        expected.push(logs.join(name).to_string_lossy().into_owned());
    }
    let input = [brain.to_string_lossy().into_owned()];
    let twice = [input[0].clone(), input[0].clone()];
    assert_eq!(collect_transcript_files(&twice, &mut Vec::new()), expected);

    // A linked session aliases files that another worker also finds; each counts once.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(brain.join("s149"), brain.join("alias"))?;
        let found = collect_transcript_files(&input, &mut Vec::new());
        assert_eq!(found.len(), expected.len());
    }
    Ok(())
}

/// A session of model turns 10 s apart. The first `misses` follow-up turns read nothing from the
/// prompt cache. When `model` is not `"base"`, the next turn switches to it and misses as well.
fn session_with_misses(turns: usize, misses: usize, tool: &str, model: &str) -> String {
    (0..turns)
        .map(|turn| {
            let uncached = (1..=misses).contains(&turn) || (turn == misses + 1 && model != "base");
            let (input, cached) = if uncached {
                (50_000, 0)
            } else {
                (1_000, 49_000)
            };
            json!({
                "step_index": turn,
                "type": "PLANNER_RESPONSE",
                "created_at": format!("2026-12-20T01:{:02}:{:02}.000Z", turn / 6, turn % 6 * 10),
                "model": if turn <= misses { "base" } else { model },
                "input_tokens": input,
                "cache_read_tokens": cached,
                "output_tokens": 10,
                "tool_calls": [{"id": format!("c{turn}"), "name": tool, "args": {}}],
            })
            .to_string()
                + "\n"
        })
        .collect()
}

#[test]
fn d13_usage_split_compares_cache_misses_by_rate() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let with = tmp.path().join("with.jsonl");
    let without = tmp.path().join("without.jsonl");
    let fast_tool = "mcp_agy-fast_fast_batch_search";
    fs::write(&with, session_with_misses(200, 4, fast_tool, "base"))?;
    fs::write(&without, session_with_misses(50, 1, "view_file", "base"))?;
    let split = || -> Result<String, String> {
        let paths = [&with, &without].map(|p| p.to_string_lossy().into_owned());
        analyze_paths_by_usage(&paths, &mut AnalyzeOptions::default())
            .map(|split| format_usage_split_markdown(&split))
    };
    let row = |table: &str, label: &str| -> Option<String> {
        table
            .lines()
            .find(|line| line.contains(label))
            .map(ToString::to_string)
    };

    let equal_rates = split()?;
    assert_eq!(
        row(&equal_rates, "Prompt Cache misses").as_deref(),
        Some("| Prompt Cache misses / 100 turns (non-compact) | 2.00 | 2.00 | 2.00 | +0.0% |"),
        "{equal_rates}"
    );
    assert_eq!(row(&equal_rates, "without plan and model switches"), None);

    fs::write(&with, session_with_misses(200, 4, fast_tool, "other"))?;
    let switched = split()?;
    assert_eq!(
        row(&switched, "Prompt Cache misses").as_deref(),
        Some("| Prompt Cache misses / 100 turns (non-compact) | 2.40 | 2.00 | 2.50 | +25.0% |"),
        "{switched}"
    );
    assert_eq!(
        row(&switched, "without plan and model switches").as_deref(),
        Some(
            "| Cache misses / 100 turns without plan and model switches | 2.00 | 2.00 | 2.00 | +0.0% |"
        ),
        "{switched}"
    );
    Ok(())
}

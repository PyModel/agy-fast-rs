use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agy_fast::phase2::benchmark::{analyze_transcript_sessions, load_transcript_jsonl};
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::tools::run_checks::run_checks;
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use agy_fast::utils::telemetry::{CallStats, TelemetrySurface, build_event, scope_call_stats};
use serde_json::{Map, json};

use super::{TestResult, agy, call_step, command_of, real_home, run_json, write_json};

#[test]
fn d2_telemetry_summary_and_doctor_cover_every_gemini_home() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    fs::write(home.join("demo.rs"), "pub fn demo() {}\n")?;
    let acp = home.join(".t3/userdata/providers/antigravity/abcd1234-0000");
    fs::create_dir_all(acp.join("config"))?;

    let outline = ["--cli", "outline", "demo.rs"];
    assert!(
        agy(&home)
            .args(outline)
            .output_busy_retry()?
            .status
            .success()
    );
    for _ in 0..2 {
        let mut cmd = agy(&home);
        cmd.env("GEMINI_HOME", &acp).args(outline);
        assert!(cmd.output_busy_retry()?.status.success());
    }

    let rep = run_json(agy(&home).args(["telemetry", "summary", "--json"]))?;
    assert_eq!(
        rep["summary"]["calls"],
        json!(3),
        "calls recorded under an isolated GEMINI_HOME must be visible: {rep}"
    );
    let sources = rep["sources"].as_array().ok_or("missing sources")?;
    let calls: Vec<u64> = sources.iter().filter_map(|s| s["calls"].as_u64()).collect();
    assert_eq!(calls, vec![1, 2], "{rep}");

    // The view must not depend on which home the CLI happens to run under.
    let mut from_acp = agy(&home);
    from_acp
        .env("GEMINI_HOME", &acp)
        .args(["telemetry", "summary", "--json"]);
    assert_eq!(run_json(&mut from_acp)?["summary"]["calls"], json!(3));

    let doc = run_json(agy(&home).args(["doctor", "--json"]))?;
    assert_eq!(doc["telemetry"]["calls"], json!(3), "{doc}");

    // An explicit directory override stays authoritative.
    let mut pinned = agy(&home);
    pinned
        .env("AGY_FAST_TELEMETRY_DIR", home.join("empty-telemetry"))
        .args(["telemetry", "summary", "--json"]);
    assert_eq!(run_json(&mut pinned)?["summary"]["calls"], json!(0));
    Ok(())
}

#[tokio::test]
async fn d3_collapsed_empty_arrays_are_classified_as_corrupted_host_args() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let cwd = tmp.path().to_path_buf();
    for (tool, key) in [("batch_search", "queries"), ("run_checks", "commands")] {
        let mut args = Map::new();
        args.insert(key.to_owned(), json!([]));
        let stats = Arc::new(CallStats::default());
        let res = scope_call_stats(Arc::clone(&stats), async {
            if tool == "batch_search" {
                run_batch_search(&args, &cwd).await
            } else {
                run_checks(&args, &cwd).await
            }
        })
        .await;
        assert!(res.is_error);
        assert!(
            res.text.contains("must be a non-empty array") && res.text.contains("Do NOT retry"),
            "{tool}: {}",
            res.text
        );
        let ev = build_event(
            TelemetrySurface::Mcp,
            tool,
            &cwd,
            10,
            0,
            2,
            2,
            &res.text,
            true,
            &stats,
        );
        assert_eq!(
            ev.error_code.as_deref(),
            Some("corrupted_host_args"),
            "{tool}: {ev:?}"
        );
    }
    Ok(())
}

#[test]
fn d3_analyzer_counts_empty_queries_as_corrupted_like_empty_edits() {
    let raw = [
        call_step(0, "c1", "batch_search", &json!({"queries": []})),
        call_step(1, "c2", "apply_edits", &json!({"edits": []})),
        call_step(2, "c3", "run_checks", &json!({"commands": []})),
        call_step(
            3,
            "c4",
            "batch_search",
            &json!({"queries": [{"type": "text", "pattern": "x"}]}),
        ),
    ]
    .join("\n");
    let metrics = analyze_transcript_sessions(&[load_transcript_jsonl(&raw)]);
    assert_eq!(metrics.agy_corrupted_arg_calls, 3);
}

/// Seeds two host-corrupted calls and a transcript that shows the same corruption.
fn seed_corrupted_home(home: &Path, with_acp: bool) -> Result<PathBuf, Box<dyn std::error::Error>> {
    write_json(
        &home.join(".gemini/cache/agy-fast/config.json"),
        &json!({"toolLoading": "lazy"}),
    )?;
    if with_acp {
        fs::create_dir_all(
            home.join(".t3/userdata/providers/antigravity/abcd1234-0000/antigravity-acp"),
        )?;
    }
    for _ in 0..2 {
        let out = agy(home)
            .args(["--cli", "batch_search", "--json", r#"{"queries":[true]}"#])
            .output_busy_retry()?;
        assert!(!out.status.success());
    }
    let transcript = home.join("transcript.jsonl");
    let raw: Vec<String> = (0..4)
        .map(|i| {
            call_step(
                i,
                &format!("c{i}"),
                "apply_edits",
                &json!({"edits": [true]}),
            )
        })
        .collect();
    fs::write(&transcript, raw.join("\n"))?;
    Ok(transcript)
}

#[test]
fn d4_every_advisor_surface_gives_the_same_corrupted_args_command() -> TestResult {
    for with_acp in [false, true] {
        let tmp = tempfile::tempdir()?;
        let home = real_home(&tmp)?;
        let transcript = seed_corrupted_home(&home, with_acp)?;

        let telemetry = run_json(agy(&home).args(["telemetry", "summary", "--json"]))?;
        let from_telemetry = command_of(
            &telemetry["recommendations"],
            "telemetry-corrupted-host-args",
        )
        .ok_or_else(|| format!("no telemetry recommendation: {telemetry}"))?
        .to_owned();

        let suggest = run_json(
            agy(&home)
                .args(["benchmark", "suggest", "--json"])
                .arg(&transcript),
        )?;
        let recs = suggest.get("recommendations").unwrap_or(&suggest);
        let from_suggest = command_of(recs, "corrupted-host-args")
            .ok_or_else(|| format!("no suggest recommendation: {suggest}"))?
            .to_owned();

        assert_eq!(
            from_telemetry, from_suggest,
            "advisors disagree (acp={with_acp})"
        );
        assert_eq!(
            from_suggest.contains("--tool-loading eager"),
            !with_acp,
            "eager loading is only safe without an ACP host (acp={with_acp}): {from_suggest}"
        );
    }
    Ok(())
}

#[test]
fn d5_advisor_does_not_suggest_spill_when_the_default_already_enables_it() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let transcript = home.join("transcript.jsonl");
    let raw: Vec<String> = (0..4)
        .map(|i| {
            call_step(
                i,
                &format!("c{i}"),
                "run_checks",
                &json!({"commands": ["cargo test", "cargo build"], "outputMode": "full"}),
            )
        })
        .collect();
    fs::write(&transcript, raw.join("\n"))?;

    let suggest = |off: bool| {
        let mut cmd = agy(&home);
        if off {
            cmd.env("AGY_FAST_SPILL", "off");
        }
        run_json(
            cmd.args(["benchmark", "suggest", "--json"])
                .arg(&transcript),
        )
    };
    let on = suggest(false)?;
    assert!(
        !on.to_string().contains("--spill on"),
        "spill is on by default, so `--spill on` is a no-op: {on}"
    );
    let off = suggest(true)?;
    assert!(
        off.to_string().contains("--spill on"),
        "the advice must stay when spill is really off: {off}"
    );
    Ok(())
}

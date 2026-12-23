//! Regression tests for defects found in live v0.7.x Antigravity telemetry: `doctor` version
//! drift, split multi-home telemetry, corrupted-argument classification, and advisor conflicts.

#![forbid(unsafe_code)]

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use agy_fast::phase2::benchmark::{
    AnalyzeOptions, LoadedSession, analyze_paths_by_usage, analyze_transcript_sessions,
    collect_transcript_files, filter_steps_by_time, format_usage_split_markdown,
    parse_transcript_jsonl,
};
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::tools::run_checks::run_checks;
use agy_fast::utils::telemetry::{CallStats, TelemetrySurface, build_event, scope_call_stats};
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");
#[cfg(unix)]
const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

/// A temporary home whose path has no symlink, as the strict cache checks require. On Windows,
/// `canonicalize` gives a verbatim `\\?\` path, which no real home has, and the plain path has no
/// symlink.
fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

/// `agy-fast-mcp` confined to a synthetic home so no test reads or writes the real one.
fn agy(home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", if cfg!(windows) { "" } else { "/usr/bin:/bin" })
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY", "1");
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_CACHE_DIR",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_SPILL",
        "AGY_FAST_SPILL_DIR",
        "AGY_FAST_TOOL_LOADING",
        "AGY_FAST_EDITS_FORMAT",
        "AGY_FAST_HOST",
        "ANTIGRAVITY_APP_DATA_DIR",
        "ANTIGRAVITY_LS_VERSION",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn run_json(cmd: &mut Command) -> Result<Value, Box<dyn std::error::Error>> {
    let out = cmd.output_busy_retry()?;
    serde_json::from_slice(&out.stdout).map_err(|e| {
        format!(
            "invalid JSON ({e}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .into()
    })
}

#[cfg(unix)]
fn global_plugin_dir(home: &Path) -> PathBuf {
    home.join(".gemini/config/plugins/agy-fast")
}

fn write_json(path: &Path, value: &Value) -> TestResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, value.to_string())?;
    Ok(())
}

fn command_of<'a>(recs: &'a Value, id: &str) -> Option<&'a str> {
    recs.as_array()?
        .iter()
        .find(|r| r.get("id").and_then(Value::as_str) == Some(id))?
        .get("command")?
        .as_str()
}

#[cfg(unix)]
mod doctor_versions {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn set_exec(path: &Path) -> TestResult {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    /// Shell stand-in for an installed `agy-fast-mcp` that reports an arbitrary version.
    fn fake_server(version: &str) -> String {
        let tools: Vec<Value> = [
            "batch_search",
            "apply_edits",
            "read_slices",
            "quick_outline",
            "run_checks",
        ]
        .iter()
        .map(|name| {
            json!({"name": name, "description": "t", "inputSchema": {
                "type": "object", "properties": {"edits": {"type": "array"}}
            }})
        })
        .collect();
        let init = json!({"jsonrpc": "2.0", "id": 1, "result": {
            "protocolVersion": "2025-03-26", "capabilities": {"tools": {}},
            "serverInfo": {"name": "agy-fast", "version": version}
        }});
        let list = json!({"jsonrpc": "2.0", "id": 2, "result": {"tools": tools}});
        let call = json!({"jsonrpc": "2.0", "id": 3, "result": {
            "content": [{"type": "text", "text": "ok"}]
        }});
        format!(
            "#!/bin/sh\nif [ \"$1\" = session-start ]; then cat >/dev/null; echo '{{\"ok\":1}}'; exit 0; fi\n\
             while IFS= read -r line; do\n  case \"$line\" in\n\
             *'\"id\":1'*) printf '%s\\n' '{init}';;\n\
             *'\"id\":2'*) printf '%s\\n' '{list}';;\n\
             *'\"id\":3'*) printf '%s\\n' '{call}';;\n  esac\ndone\n"
        )
    }

    fn install_plugin(dir: &Path, manifest: &str, server: Option<&str>) -> TestResult {
        fs::create_dir_all(dir.join("bin"))?;
        fs::create_dir_all(dir.join("rules"))?;
        let bin = dir.join("bin/agy-fast-mcp");
        match server {
            Some(version) => fs::write(&bin, fake_server(version))?,
            None => {
                fs::copy(BIN, &bin)?;
            }
        }
        set_exec(&bin)?;
        write_json(
            &dir.join("plugin.json"),
            &json!({"name": "agy-fast", "version": manifest}),
        )?;
        write_json(
            &dir.join("mcp_config.json"),
            &json!({"mcpServers": {"fast": {"command": bin.to_string_lossy(), "args": []}}}),
        )?;
        write_json(
            &dir.join("hooks.json"),
            &json!({"agy-fast-snapshot": {"SessionStart": [{
                "type": "command",
                "command": format!("\"{}\" session-start", bin.to_string_lossy()),
                "timeout": 5
            }]}}),
        )?;
        fs::write(dir.join("rules/AGENTS.md"), "# rules\n")?;
        Ok(())
    }

    fn doctor(home: &Path) -> Result<Value, Box<dyn std::error::Error>> {
        run_json(agy(home).args(["doctor", "--json"]))
    }

    #[test]
    fn d1_doctor_fails_when_the_configured_mcp_binary_is_older_than_the_cli() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let home = real_home(&tmp)?;
        install_plugin(&global_plugin_dir(&home), "0.0.1", Some("0.0.1"))?;

        let rep = doctor(&home)?;
        assert_eq!(rep["mcpError"], Value::Null, "probe must run: {rep}");
        assert_eq!(rep["ok"], json!(false), "stale binary reported ok: {rep}");
        assert_eq!(
            rep["runtime"],
            json!("rust-0.0.1"),
            "runtime must name the probed mcpCommand binary, not the CLI"
        );
        assert_eq!(rep["versions"]["binary"], json!("0.0.1"));
        assert_eq!(rep["versions"]["cli"], json!(CLI_VERSION));
        assert_eq!(rep["versions"]["status"], json!("stale-binary"));

        let text = agy(&home).arg("doctor").output_busy_retry()?;
        let text = String::from_utf8_lossy(&text.stdout).into_owned();
        assert!(
            text.contains("rust v0.0.1") && text.contains("install --force"),
            "text report must show the drift and its remedy:\n{text}"
        );
        Ok(())
    }

    #[test]
    fn d1_doctor_detects_a_stale_binary_behind_a_fresh_manifest() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let home = real_home(&tmp)?;
        install_plugin(&global_plugin_dir(&home), CLI_VERSION, Some("0.0.1"))?;
        let rep = doctor(&home)?;
        assert_eq!(rep["ok"], json!(false), "{rep}");
        assert_eq!(rep["versions"]["status"], json!("stale-binary"));
        assert_eq!(rep["versions"]["manifest"], json!(CLI_VERSION));
        Ok(())
    }

    #[test]
    fn d1_doctor_accepts_matching_and_newer_binaries() -> TestResult {
        for (server, expect) in [(None, "in-sync"), (Some("999.0.0"), "newer-binary")] {
            let tmp = tempfile::tempdir()?;
            let home = real_home(&tmp)?;
            let manifest = server.unwrap_or(CLI_VERSION);
            install_plugin(&global_plugin_dir(&home), manifest, server)?;
            let rep = doctor(&home)?;
            assert_eq!(rep["ok"], json!(true), "{rep}");
            assert_eq!(rep["versions"]["status"], json!(expect), "{rep}");
        }
        Ok(())
    }

    #[test]
    fn d1_doctor_probes_copied_acp_profile_binaries() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let home = real_home(&tmp)?;
        install_plugin(&global_plugin_dir(&home), CLI_VERSION, None)?;
        let acp = home.join(".t3/userdata/providers/antigravity/abcd1234-0000");
        install_plugin(
            &acp.join("config/plugins/agy-fast"),
            CLI_VERSION,
            Some("0.0.1"),
        )?;

        let rep = doctor(&home)?;
        let iso = &rep["isolatedProfiles"][0];
        assert_eq!(iso["status"], json!("stale"), "{rep}");
        assert_eq!(iso["binaryVersion"], json!("0.0.1"), "{rep}");
        assert_eq!(rep["ok"], json!(false), "stale ACP target reported ok");
        Ok(())
    }

    #[test]
    fn d1_doctor_reports_an_acp_profile_whose_command_cannot_run() -> TestResult {
        for command in [
            "/opt/missing/agy-fast-mcp",
            "${PLUGIN_ROOT}/bin/agy-fast-mcp",
        ] {
            let tmp = tempfile::tempdir()?;
            let home = real_home(&tmp)?;
            install_plugin(&global_plugin_dir(&home), CLI_VERSION, None)?;
            let profile = home
                .join(".t3/userdata/providers/antigravity/abcd1234-0000/config/plugins/agy-fast");
            install_plugin(&profile, CLI_VERSION, None)?;
            write_json(
                &profile.join("mcp_config.json"),
                &json!({"mcpServers": {"fast": {"command": command, "args": []}}}),
            )?;

            let rep = doctor(&home)?;
            let iso = &rep["isolatedProfiles"][0];
            assert_eq!(iso["status"], json!("broken"), "{command}: {rep}");
            assert_eq!(iso["binaryVersion"], Value::Null, "{command}: {rep}");
            assert_eq!(rep["ok"], json!(false), "{command}: {rep}");
        }
        Ok(())
    }

    #[test]
    fn d1_doctor_stops_every_process_of_a_probe_that_hangs() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let home = real_home(&tmp)?;
        install_plugin(&global_plugin_dir(&home), CLI_VERSION, None)?;
        let profile =
            home.join(".t3/userdata/providers/antigravity/abcd1234-0000/config/plugins/agy-fast");
        install_plugin(&profile, CLI_VERSION, Some(CLI_VERSION))?;
        let pid_file = home.join("helper.pid");
        fs::write(
            profile.join("bin/agy-fast-mcp"),
            format!(
                "#!/bin/sh\n(while :; do sleep 1; done) &\necho $! > '{}'\nwhile :; do sleep 1; done\n",
                pid_file.display()
            ),
        )?;

        let rep = doctor(&home)?;
        assert_eq!(
            rep["isolatedProfiles"][0]["status"],
            json!("broken"),
            "{rep}"
        );
        let pid = fs::read_to_string(&pid_file)?.trim().to_owned();
        // A killed process keeps its id until the system reaps it, which takes time on a busy
        // machine. The helper never ends on its own, so one that nobody killed outlives this limit.
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let is_alive = || -> std::io::Result<bool> {
            let status = Command::new("kill").args(["-0", &pid]).status_busy_retry();
            Ok(status?.success())
        };
        let mut alive = is_alive()?;
        while alive && std::time::Instant::now() < limit {
            std::thread::sleep(std::time::Duration::from_millis(50));
            alive = is_alive()?;
        }
        if alive {
            let _ = Command::new("kill").args(["-9", &pid]).status_busy_retry();
        }
        assert!(!alive, "the probe left process {pid} running");
        Ok(())
    }

    #[test]
    fn d1_doctor_reuses_the_global_probe_for_a_linked_acp_profile() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let home = real_home(&tmp)?;
        let global = global_plugin_dir(&home);
        install_plugin(&global, CLI_VERSION, None)?;
        let plugins = home.join(".t3/userdata/providers/antigravity/abcd1234-0000/config/plugins");
        fs::create_dir_all(&plugins)?;
        std::os::unix::fs::symlink(&global, plugins.join("agy-fast"))?;

        let rep = doctor(&home)?;
        let iso = &rep["isolatedProfiles"][0];
        assert_eq!(iso["status"], json!("ok"), "{rep}");
        assert_eq!(iso["binaryVersion"], json!(CLI_VERSION), "{rep}");
        assert_eq!(rep["ok"], json!(true), "{rep}");
        Ok(())
    }
}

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

fn call_step(step: u64, id: &str, tool: &str, args: &Value) -> String {
    json!({
        "step_index": step,
        "type": "PLANNER_RESPONSE",
        "created_at": "2026-12-20T01:00:00.000Z",
        "tool_calls": [{
            "id": id,
            "name": "call_mcp_tool",
            "args": {"ServerName": "agy-fast_fast", "ToolName": tool, "Arguments": args}
        }]
    })
    .to_string()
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
    let metrics = analyze_transcript_sessions(&[LoadedSession::new(parse_transcript_jsonl(&raw))]);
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
        .map(|(_, lines, _)| {
            filter_steps_by_time(&parse_transcript_jsonl(&lines.join("\n")), since, None)
        })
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

/// Live callers asked for full mode in 19 of 25 calls, mostly to see what a passing command
/// printed. Compact mode showed only its last line and did not say that it had dropped the rest.
#[cfg(unix)]
#[test]
fn d9_compact_mode_shows_the_data_that_a_passing_command_prints() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let run = |commands: Value| -> Result<String, Box<dyn std::error::Error>> {
        let args = json!({"cwd": home, "commands": commands}).to_string();
        let out = agy(&home)
            .env("AGY_FAST_SPILL_DIR", home.join("spills"))
            .args(["--cli", "run_checks", "--json", &args])
            .output_busy_retry()?;
        Ok(String::from_utf8(out.stdout)?)
    };

    // The output comes from a file, because the result also echoes the command.
    fs::write(
        home.join("counts"),
        "  12 src/a.rs\n  30 src/b.rs\n   7 src/c.rs\n  49 total\n",
    )?;
    let text = run(json!(["cat counts", "true"]))?;
    for line in ["12 src/a.rs", "30 src/b.rs", "7 src/c.rs", "49 total"] {
        assert!(text.contains(line), "{line} is missing: {text}");
    }

    // Long data keeps both ends, says that it is cut, and points to the whole output.
    let text = run(json!([
        "i=0; while [ $i -lt 900 ]; do echo row-$i; i=$((i+1)); done",
        "true"
    ]))?;
    assert!(
        text.contains("row-0\n") && text.contains("row-899"),
        "{text}"
    );
    assert!(!text.contains("row-450\n"), "{text}");
    assert!(text.contains("[truncated: folded"), "{text}");
    assert!(text.contains("[Full output saved:"), "{text}");
    assert!(text.len() <= 3_000, "{} bytes", text.len());

    // A report is data too, although one of its lines looks like a test summary.
    let report = "# Status\nversion: 1.2\nregion: here\n2 errors, 5 skipped\nowner: someone\n";
    fs::write(home.join("report"), report)?;
    let text = run(json!(["cat report", "true"]))?;
    assert!(text.contains(report.trim_end()), "{text}");
    fs::write(
        home.join("report"),
        format!("{report}{}", "more data here\n".repeat(300)),
    )?;
    let text = run(json!(["cat report", "true"]))?;
    assert!(
        text.contains("2 errors, 5 skipped [1 of 305 lines"),
        "{text}"
    );

    // A test log still shrinks to its summary.
    let passing = "test suite::case ... ok\n".repeat(40);
    let log = format!("running 40 tests\n{passing}\ntest result: ok. 40 passed; 0 failed\n");
    fs::write(home.join("log"), log)?;
    let text = run(json!(["cat log", "true"]))?;
    assert!(text.contains("40 passed"), "{text}");
    assert!(!text.contains("suite::case"), "{text}");

    // A few data lines next to a summary are shown too.
    for (data, summary) in [
        (
            "sha: abc123\nurl: https://example.test/deploy\n",
            "3 passed\n",
        ),
        ("host a down\nhost b down\n", "3 passed\n2 skipped\n"),
        (
            "PASS a\nPASS b\nversion: 4.5.6\ndeploy id 77\n",
            "Tests: 2 passed, 2 total\n",
        ),
    ] {
        fs::write(home.join("mixed"), format!("{data}{summary}"))?;
        let text = run(json!(["cat mixed", "true"]))?;
        for line in data.lines() {
            assert!(text.contains(line), "{line} is missing: {text}");
        }
    }

    // The status lines of common test runners do not count as data.
    for log in [
        "   Compiling demo v0.1.0\n     Running unittests src/lib.rs (target/debug/deps/demo-1)\n\nrunning 1 test\ntest a ... ok\n\ntest result: ok. 1 passed; 0 failed\n\n   Doc-tests demo\n",
        "============ test session starts ============\nplatform linux -- Python 3.12.0, pytest-8.3.0, pluggy-1.5.0\nrootdir: /w\nconfigfile: pyproject.toml\ncollected 3 items\n\ntests/test_a.py ...  [100%]\n\n============ 3 passed in 0.02s ============\n",
        "PASS src/a.test.ts\n\nTest Suites: 1 passed, 1 total\nTests:       3 passed, 3 total\nSnapshots:   0 total\nTime:        0.5 s\nRan all test suites.\n",
        "\n RUN  v2.1.0 /w\n\n Test Files  1 passed (1)\n      Tests  3 passed (3)\n   Start at  10:00:00\n   Duration  300ms (transform 20ms)\n",
        "ok  \texample.test/a\t0.012s\n?   \texample.test/cmd\t[no test files]\nok  \texample.test/b\t0.020s\n",
    ] {
        fs::write(home.join("log"), log)?;
        let text = run(json!(["cat log", "true"]))?;
        let check = text
            .lines()
            .find(|line| line.starts_with("- [PASS"))
            .ok_or("no check line")?;
        assert!(check.contains("passed") || check.contains("ok  "), "{text}");
        assert!(
            !text.contains("Snapshots:") && !text.contains("rootdir:"),
            "{text}"
        );
        assert!(
            !text.contains("Doc-tests") && !text.contains("Start at"),
            "{text}"
        );
        assert!(!text.contains("0 tests ran"), "{text}");
    }
    Ok(())
}

// The commands need a POSIX shell.
#[cfg(unix)]
#[test]
fn answers_redact_secrets_like_the_spill_file() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let token = format!("ghp_{}", "a1".repeat(18));
    let key = format!("AKIA{}", "B".repeat(16));
    fs::write(
        home.join("env"),
        format!("token {token}\n{key}\npassword=hunter2hunter2\n"),
    )?;
    fs::write(
        home.join("coloured"),
        format!("\u{1b}[32m{token}\u{1b}[m\n\u{1b}[1m{key}\u{1b}[0m\npassword=hunter2hunter2\n"),
    )?;
    fs::write(
        home.join("conf.py"),
        format!("A = 1\nTOKEN = '{token}'\nDB_PASSWORD = 'hunter2hunter2'\n"),
    )?;
    let echo = format!("echo {token}");
    let checks = |command: &str, mode: &str| json!({"cwd": home, "commands": [command, "true"], "outputMode": mode});
    let edit = |command: &str| json!({"cwd": home, "verify": command, "edits": [{"path": "new.txt", "create": "x\n", "overwrite": true}]});
    for (tool, args, expect_pass) in [
        ("run_checks", checks("cat env", "compact"), true),
        ("run_checks", checks("cat env; false", "compact"), false),
        ("run_checks", checks("cat env", "full"), true),
        ("run_checks", checks("cat env >&2; false", "full"), false),
        ("apply_edits", edit("cat env; false"), false),
        ("run_checks", checks("cat coloured", "compact"), true),
        ("run_checks", checks("cat coloured", "full"), true),
        ("apply_edits", edit("cat coloured; false"), false),
        // The commands themselves, and the source lines around an error.
        ("run_checks", checks(&echo, "compact"), true),
        ("run_checks", checks(&echo, "full"), true),
        ("apply_edits", edit(&format!("{echo}; false")), false),
        (
            "run_checks",
            checks("echo 'conf.py:2: error: bad'; cat env; false", "compact"),
            false,
        ),
    ] {
        let out = agy(&home)
            .env("AGY_FAST_SPILL_DIR", home.join("spills"))
            .args(["--cli", tool, "--json", &args.to_string()])
            .output_busy_retry()?;
        let text = String::from_utf8(out.stdout)?;
        assert_eq!(text.contains("FAIL"), !expect_pass, "{text}");
        for secret in [token.as_str(), key.as_str(), "hunter2hunter2"] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert!(text.contains("[REDACTED]"), "{text}");
    }
    // The key begins above the source lines that the answer shows.
    let end = "-----END PRIVATE KEY-----";
    for (data, blank, last) in [
        (
            "MIIEvQx7Tz0kPqW3nVb8YhR2sLdF9uJcA5gXeK1oZi6MwNtB4rSaHyQfGjUlCp7D",
            0,
            end,
        ),
        // An Ed25519 body that does not look random, and a key after blank lines. Both have no END.
        (
            "MC4CAQAwBQYDK2VwBCIEIOCu9DW/iq/4BDEQfoA7/465jKitjogXSJUAgm+5nSUV",
            0,
            "",
        ),
        (
            "x7Tz0kPqW3nVb8YhR2sLdF9uJcA5gXeK1oZi6MwNtB4rSaHyQfGjUlCp7DaB3dE4",
            9,
            "",
        ),
    ] {
        let body = format!("{}{}", "\n".repeat(blank), format!("{data}\n").repeat(8));
        fs::write(
            home.join("key.py"),
            format!("K = \"\"\"\n-----BEGIN PRIVATE KEY-----\n{body}{last}\n\"\"\"\n"),
        )?;
        let at = blank + 7;
        let command = format!("echo 'key.py:{at}: error: bad'; false");
        let args = checks(&command, "compact").to_string();
        let out = agy(&home)
            .args(["--cli", "run_checks", "--json", &args])
            .output_busy_retry()?;
        let text = String::from_utf8(out.stdout)?;
        assert!(
            text.contains(&format!("@ key.py:{}-{}", at - 2, at + 2)) && !text.contains(data),
            "{text}"
        );
    }
    // Markers without a key hide nothing else.
    fs::write(
        home.join("pem.py"),
        "A = '-----BEGIN PRIVATE KEY-----'\nwidth = 64\nB = '-----END PRIVATE KEY-----'\n",
    )?;
    let args = checks("echo 'pem.py:2: error: bad'; false", "compact").to_string();
    let out = agy(&home)
        .args(["--cli", "run_checks", "--json", &args])
        .output_busy_retry()?;
    let text = String::from_utf8(out.stdout)?;
    assert!(text.contains("width = 64"), "{text}");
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

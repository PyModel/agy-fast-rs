//! Integration tests for repeatable `--cli search --path` expansion and
//! tightened `rules/AGENTS.md`, `swarm_rules`, and MCP tool schema descriptions.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::process::Command;

use agy_fast::runtime::mcp_server_core::{AgyFastServerOptions, create_agy_fast_server};
use agy_fast::runtime::session_start::MAX_SNAPSHOT_BYTES;
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use agy_fast::utils::rules_profile::render_compact_plugin_rules;
use agy_fast::utils::swarm_rules::render_workspace_swarm_rules_block;
use agy_fast::utils::telemetry::ACTIVE_SEGMENT_NAME;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");
const REPO_ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn cli_cmd(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("GEMINI_HOME", home.join(".gemini"))
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_TELEMETRY_DIR", home.join("telemetry"))
        .env_remove("AGY_FAST_CACHE_DIR")
        .env_remove("AGY_FAST_ROUTING_REMINDERS")
        .env_remove("AGY_FAST_SPILL")
        .env_remove("AGY_FAST_SPILL_DIR");
    cmd
}

fn read_telemetry(home: &Path) -> Vec<Value> {
    let path = home.join("telemetry").join(ACTIVE_SEGMENT_NAME);
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

#[test]
fn cli_search_repeated_path_expands_across_distinct_dirs_and_respects_cap() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(ws.join("dirA"))?;
    fs::create_dir_all(ws.join("dirB"))?;
    fs::create_dir_all(ws.join("dirC"))?;
    fs::write(
        ws.join("dirA/a.rs"),
        "pub fn hit_alpha() { /* NEEDLE */ }\n",
    )?;
    fs::write(ws.join("dirB/b.rs"), "pub fn hit_beta() { /* needle */ }\n")?;
    fs::write(
        ws.join("dirC/c.rs"),
        "pub fn skip_gamma() { /* NEEDLE */ }\n",
    )?;

    // 1. Pre-query repeated --path searches only dirA and dirB (excluding dirC) and deduplicates repeats.
    let pre = cli_cmd(&home, &ws)
        .args([
            "--cli", "search", "--path", "dirA", "--paths", "dirB", "-p", "dirA", "-i", "--text",
            "NEEDLE",
        ])
        .output_busy_retry()?;
    assert!(
        pre.status.success(),
        "pre-query repeated --path failed: {}",
        String::from_utf8_lossy(&pre.stderr)
    );
    let pre_out = String::from_utf8_lossy(&pre.stdout);
    assert!(pre_out.contains("hit_alpha"), "{pre_out}");
    assert!(pre_out.contains("hit_beta"), "{pre_out}");
    assert!(!pre_out.contains("skip_gamma"), "{pre_out}");

    // 2. Trailing repeated --path applies to all unscoped queries and preserves trailing modifiers.
    let trailing = cli_cmd(&home, &ws)
        .args([
            "--cli",
            "search",
            "--text",
            "needle",
            "--path",
            "dirA",
            "--path=dirB",
            "--ignore-case",
        ])
        .output_busy_retry()?;
    assert!(
        trailing.status.success(),
        "trailing repeated --path failed: {}",
        String::from_utf8_lossy(&trailing.stderr)
    );
    let trailing_out = String::from_utf8_lossy(&trailing.stdout);
    assert!(trailing_out.contains("hit_alpha"), "{trailing_out}");
    assert!(trailing_out.contains("hit_beta"), "{trailing_out}");
    assert!(!trailing_out.contains("skip_gamma"), "{trailing_out}");

    // Telemetry records batch_size=2 for both expanded 2-path runs.
    let events = read_telemetry(&home);
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["batch_size"], 2);
    assert_eq!(events[1]["batch_size"], 2);

    // 3. Expanding beyond 20 queries fails clearly before execution.
    let mut over_args = vec!["--cli".to_owned(), "search".to_owned()];
    for i in 0..21 {
        over_args.push("--path".to_owned());
        over_args.push(format!("dir{i}"));
    }
    over_args.push("--text".to_owned());
    over_args.push("NEEDLE".to_owned());
    let over = cli_cmd(&home, &ws).args(&over_args).output_busy_retry()?;
    assert!(!over.status.success());
    let over_err = String::from_utf8_lossy(&over.stderr);
    assert!(
        over_err.contains("21") && over_err.contains("20"),
        "expected cap error in stderr: {over_err}"
    );

    // 4. Empty or dangling --path value fails cleanly.
    for bad in [
        &["--cli", "search", "--path"][..],
        &["--cli", "search", "--path=", "--text", "NEEDLE"][..],
    ] {
        let res = cli_cmd(&home, &ws).args(bad).output_busy_retry()?;
        assert!(!res.status.success(), "expected failure for {bad:?}");
        let err = String::from_utf8_lossy(&res.stderr);
        assert!(err.contains("Missing value after --path"), "{err}");
    }

    Ok(())
}

#[tokio::test]
async fn rules_swarm_block_and_schema_descriptions_stay_within_token_budgets() -> TestResult {
    let rules = fs::read_to_string(Path::new(REPO_ROOT).join("rules/AGENTS.md"))?;
    let compact = render_compact_plugin_rules();
    let swarm_block = render_workspace_swarm_rules_block("agy-fast-mcp --cli");

    // Budget caps against base commit a17fb51 (rules=1468 B, swarm_block=282 B, fixed=2590 B).
    assert!(rules.len() <= 1_468, "rules grew: {} B", rules.len());
    assert!(
        compact.len() < rules.len(),
        "compact rules ({}) must stay smaller than default rules ({})",
        compact.len(),
        rules.len()
    );
    assert!(
        swarm_block.len() <= 282,
        "swarm block grew: {} B",
        swarm_block.len()
    );
    assert!(
        rules.len() + MAX_SNAPSHOT_BYTES + swarm_block.len() <= 2_590,
        "fixed Turn-0 prompt footprint grew: {} B",
        rules.len() + MAX_SNAPSHOT_BYTES + swarm_block.len()
    );

    // P0/P2 routing guidance checks.
    assert!(rules.contains("180k") && !rules.contains("150k"), "{rules}");
    assert!(rules.contains("bestEffort: true"), "{rules}");
    assert!(
        rules.contains("150") && rules.contains("read_file"),
        "{rules}"
    );
    assert!(
        rules.contains("bm25") && rules.contains("impact") && rules.contains("symbol"),
        "{rules}"
    );
    assert!(
        swarm_block.contains("Batch")
            && swarm_block.contains("agy-fast-mcp --cli")
            && swarm_block.contains("search ")
            && swarm_block.contains("bm25")
            && swarm_block.contains("pack"),
        "{swarm_block}"
    );

    // Measure live MCP tools/list description totals for both array and string edits formats
    // and assert they remain <= HEAD (a17fb51: array=1345 B, string=1282 B).
    for (edits_format, head_desc_cap) in [("array", 1_345usize), ("string", 1_282usize)] {
        let opts = AgyFastServerOptions {
            env: Some(std::collections::HashMap::from([(
                "AGY_FAST_EDITS_FORMAT".to_owned(),
                edits_format.to_owned(),
            )])),
            ..AgyFastServerOptions::default()
        };
        let server = create_agy_fast_server(opts)?;
        let req = format!(
            "{}\n",
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })
        );
        let mut out = Vec::new();
        server.listen(req.as_bytes(), &mut out).await;
        let resp: Value = serde_json::from_slice(&out)?;
        let tools = resp
            .pointer("/result/tools")
            .and_then(Value::as_array)
            .ok_or("missing tools array")?;
        assert_eq!(tools.len(), 5);

        let desc_of = |name: &str| -> Result<&str, Box<dyn std::error::Error>> {
            tools
                .iter()
                .find(|t| t.get("name").and_then(Value::as_str) == Some(name))
                .and_then(|t| t.get("description"))
                .and_then(Value::as_str)
                .ok_or_else(|| format!("missing description for {name}").into())
        };
        let total_desc_bytes: usize = tools
            .iter()
            .filter_map(|t| t.get("description").and_then(Value::as_str))
            .map(str::len)
            .sum();
        assert!(
            total_desc_bytes <= head_desc_cap,
            "{edits_format}: total tool descriptions grew past HEAD ({total_desc_bytes} > {head_desc_cap})"
        );

        let apply_desc = desc_of("apply_edits")?;
        assert!(apply_desc.contains("bestEffort: true"), "{apply_desc}");
        let search_desc = desc_of("batch_search")?;
        assert!(
            search_desc.contains("bm25")
                && search_desc.contains("impact")
                && search_desc.contains("symbol")
                && search_desc.contains("./*=top-level"),
            "{search_desc}"
        );
        let slice_desc = desc_of("read_slices")?;
        assert!(
            slice_desc.contains(">150") && slice_desc.contains("parallel read_file"),
            "{slice_desc}"
        );
    }

    Ok(())
}

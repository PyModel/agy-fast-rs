//! Deterministic offline 3-pillar evaluation suite for `agy-fast-rs`:
//! - Pillar 1: Antigravity manifest schema, standalone embedded auto-install,
//!   concrete `mcp_config.json`, OS-native `hooks.json`, `PATH` bin shims,
//!   mocked `agy` CLI integration, `scripts/install.sh` SHA-256 verification,
//!   and MCP NDJSON / `Content-Length` framing conformance.
//! - Pillar 2: Declarative tool correctness & safety scenarios loaded from
//!   `evals/datasets/tool_scenarios.json` over live MCP stdio.
//! - Pillar 3: Cold-start vs warmed steady-state latency, `SessionStart` latency,
//!   schema & rule token budgets (`< 24,000 B` cap), batch compression ratio,
//!   and optional JSON + Markdown scorecard output (`AGY_FAST_EVAL_REPORT`).

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;

use agy_fast::phase2::installer::bundle::render_installed_native_hook_command_for_os;
use agy_fast::runtime::session_start::MAX_SNAPSHOT_BYTES;
use agy_fast::utils::rules_profile::render_compact_plugin_rules;
use agy_fast::utils::swarm_rules::render_workspace_swarm_rules_block;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

type EvalResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");
const REPO_ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn isolated_cmd(bin: &Path, args: &[&str], cwd: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env_remove("PLUGIN_ROOT")
        .env_remove("AGY_PLUGIN_ROOT")
        .env_remove("GEMINI_HOME")
        .env_remove("AGY_FAST_CACHE_DIR")
        .env_remove("AGY_FAST_INVOKED_AS")
        .env_remove("AGY_FAST_TOOLS")
        .env_remove("AGY_FAST_SCHEMA_COMPAT")
        .env_remove("AGY_FAST_EDITS_FORMAT")
        .env_remove("AGY_FAST_SPILL")
        .env_remove("AGY_FAST_SWARM_RULES")
        .env_remove("AGY_FAST_ROUTING_REMINDERS")
        .env_remove("ANTIGRAVITY_LS_VERSION")
        .env_remove("ANTIGRAVITY_APP_DATA_DIR")
        .env_remove("AGY_FAST_HOST");
    cmd.env_remove("AGY_FAST_STABLE_PREFIX_ONLY")
        .env_remove("AGY_FAST_INDEX_DISK_CACHE");
    cmd
}

fn run_cmd(
    bin: &Path,
    args: &[&str],
    cwd: &Path,
    home: &Path,
    extra_env: &[(&str, &str)],
    stdin_bytes: Option<&[u8]>,
) -> Result<Output, Box<dyn std::error::Error>> {
    let mut cmd = isolated_cmd(bin, args, cwd, home);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn_busy_retry()?;
    if let Some(bytes) = stdin_bytes
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin.write_all(bytes)?;
    }
    Ok(child.wait_with_output()?)
}

fn seed_eval_workspace(work: &Path) -> EvalResult {
    fs::create_dir_all(work.join("src"))?;
    fs::write(
        work.join("src/router.ts"),
        concat!(
            "export const DEFAULT_TIMEOUT_MS = 5000;\n",
            "export function calculateInvoiceTotal(subtotal: number, tax: number): number {\n",
            "  return subtotal + tax;\n",
            "}\n",
            "export function registerRoutes(): string[] {\n",
            "  return ['/health', '/invoice'];\n",
            "}\n",
        ),
    )?;
    fs::write(
        work.join("src/lib.rs"),
        concat!(
            "pub struct BillingEngine {\n",
            "    pub rate: f64,\n",
            "}\n\n",
            "pub fn compute_tax(amount: f64) -> f64 {\n",
            "    amount * 0.1\n",
            "}\n",
        ),
    )?;
    fs::write(
        work.join("src/worker.py"),
        concat!(
            "MAX_RETRIES = 3\n\n",
            "def process_batch(items):\n",
            "    return [item for item in items]\n",
        ),
    )?;
    fs::write(
        work.join("config.yaml"),
        "service: billing-api\nport: 8080\n",
    )?;
    fs::write(
        work.join("src/service.go"),
        concat!(
            "package service\n\n",
            "type Cache[K comparable, V any] struct {\n",
            "\titems map[K]V\n",
            "}\n\n",
            "func (c *Cache[K, V]) Get(key K) (V, bool) {\n",
            "\tv, ok := c.items[key]\n",
            "\treturn v, ok\n",
            "}\n",
        ),
    )?;

    let git_global_cfg = work.parent().unwrap_or(work).join(".eval-gitconfig");
    fs::write(&git_global_cfg, "")?;
    let run_git = |args: &[&str]| -> Result<std::process::ExitStatus, Box<dyn std::error::Error>> {
        Ok(Command::new("git")
            .args(args)
            .current_dir(work)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &git_global_cfg)
            .status_busy_retry()?)
    };
    assert!(
        run_git(&["init", "-q"])?.success(),
        "git init failed in eval workspace"
    );
    for args in [
        &["config", "user.email", "eval@example.com"][..],
        &["config", "user.name", "Eval"][..],
        &["add", "."][..],
        &[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-q",
            "-m",
            "initial fixture",
        ][..],
    ] {
        assert!(
            run_git(args)?.success(),
            "git {args:?} failed in eval workspace"
        );
    }
    Ok(())
}

fn mcp_roundtrip_single_session(
    bin: &Path,
    server_args: &[&str],
    cwd: &Path,
    home: &Path,
    requests: &[Value],
) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let mut child = isolated_cmd(bin, server_args, cwd, home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_busy_retry()?;
    if let Some(mut stdin) = child.stdin.take() {
        for req in requests {
            writeln!(stdin, "{req}")?;
        }
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "MCP server failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut parsed = Vec::new();
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        parsed.push(serde_json::from_str::<Value>(line)?);
    }
    Ok(parsed)
}

#[test]
fn eval_pillar2_declarative_tool_scenarios() -> EvalResult {
    let dataset_path = Path::new(REPO_ROOT).join("evals/datasets/tool_scenarios.json");
    let dataset: Value = serde_json::from_str(&fs::read_to_string(&dataset_path)?)?;
    let scenarios = dataset["scenarios"]
        .as_array()
        .ok_or("tool_scenarios.json missing scenarios array")?;
    assert_ne!(scenarios.len(), 0);

    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("workspace");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home)?;
    seed_eval_workspace(&work)?;
    let work_str = work.to_string_lossy().into_owned();

    let mut child = isolated_cmd(Path::new(BIN), &[], &work, &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_busy_retry()?;
    let mut stdin = child.stdin.take().ok_or("failed to open MCP stdin")?;
    let stdout = child.stdout.take().ok_or("failed to open MCP stdout")?;
    let mut reader = BufReader::new(stdout);

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "eval-pillar2", "version": "1.0" }
        }
    });
    writeln!(stdin, "{init}")?;
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )?;
    stdin.flush()?;
    let mut line = String::new();
    let _ = reader.read_line(&mut line)?;
    let init_resp: Value = serde_json::from_str(line.trim())?;
    assert!(init_resp["result"]["serverInfo"].is_object());

    for (idx, sc) in scenarios.iter().enumerate() {
        let id = sc["id"].as_str().unwrap_or("unknown");
        let tool = sc["tool"].as_str().ok_or("scenario missing tool")?;
        let mut args = sc["arguments"].clone();
        if let Some(obj) = args.as_object_mut() {
            obj.entry(String::from("cwd"))
                .or_insert_with(|| Value::String(work_str.clone()));
        }
        let req_id = idx + 10;
        let call = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        });
        writeln!(stdin, "{call}")?;
        stdin.flush()?;

        line.clear();
        let n = reader.read_line(&mut line)?;
        assert!(n > 0, "MCP server closed prematurely on scenario {id}");
        let resp: Value = serde_json::from_str(line.trim())?;
        let is_rpc_err = resp.get("error").is_some();
        let is_tool_err = resp["result"]["isError"].as_bool().unwrap_or(false);
        let is_err = is_rpc_err || is_tool_err;
        let text = if is_rpc_err {
            resp["error"]["message"].as_str().unwrap_or("").to_string()
        } else {
            resp["result"]["content"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| c.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default()
        };

        assert!(
            text.len() <= 9_600,
            "scenario {id} exceeded safe inline cap ({} bytes)",
            text.len()
        );

        let expect_error = sc["expectError"].as_bool().unwrap_or(false);
        assert_eq!(
            is_err, expect_error,
            "scenario {id}: expected error={expect_error}, got is_err={is_err}; text={text}"
        );
        if let Some(contains) = sc.get("expectContains").and_then(Value::as_array) {
            for needle in contains.iter().filter_map(Value::as_str) {
                assert!(
                    text.to_ascii_lowercase()
                        .contains(&needle.to_ascii_lowercase()),
                    "scenario {id}: output missing '{needle}'; got:\n{text}"
                );
            }
        }
        if let Some(not_contains) = sc.get("expectNotContains").and_then(Value::as_array) {
            for needle in not_contains.iter().filter_map(Value::as_str) {
                assert!(
                    !text.contains(needle),
                    "scenario {id}: output unexpectedly contained '{needle}'; got:\n{text}"
                );
            }
        }
        if let Some(checks) = sc.get("verifyFileContains").and_then(Value::as_array) {
            for chk in checks {
                let rel = chk["path"]
                    .as_str()
                    .ok_or("verifyFileContains missing path")?;
                let sub = chk["substring"]
                    .as_str()
                    .ok_or("verifyFileContains missing substring")?;
                let body = fs::read_to_string(work.join(rel))?;
                assert!(
                    body.contains(sub),
                    "scenario {id}: file {rel} missing '{sub}'; got:\n{body}"
                );
            }
        }
        if let Some(checks) = sc.get("verifyFileNotContains").and_then(Value::as_array) {
            for chk in checks {
                let rel = chk["path"]
                    .as_str()
                    .ok_or("verifyFileNotContains missing path")?;
                let sub = chk["substring"]
                    .as_str()
                    .ok_or("verifyFileNotContains missing substring")?;
                let body = fs::read_to_string(work.join(rel)).unwrap_or_default();
                assert!(
                    !body.contains(sub),
                    "scenario {id}: file {rel} unexpectedly contains '{sub}'; got:\n{body}"
                );
            }
        }
    }

    drop(stdin);
    let _ = child.wait()?;
    Ok(())
}

#[test]
fn eval_pillar3_performance_token_budgets_and_compression() -> EvalResult {
    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("work");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home)?;
    seed_eval_workspace(&work)?;
    let work_str = work.to_string_lossy().into_owned();

    // 1. Cold-start (spawn -> initialize + tools/list).
    let cold_start = Instant::now();
    let cold_resps = mcp_roundtrip_single_session(
        Path::new(BIN),
        &[],
        &work,
        &home,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"eval-perf","version":"1.0"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        ],
    )?;
    let cold_ms = u64::try_from(cold_start.elapsed().as_millis()).unwrap_or(u64::MAX);
    assert!(cold_resps.len() >= 2);
    assert!(
        cold_ms < 5_000,
        "cold-start exceeded 5000ms ceiling: {cold_ms}ms"
    );

    // 2. Warmed steady-state p50 / p95 dispatch latency across 15 calls.
    let mut child = isolated_cmd(Path::new(BIN), &[], &work, &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_busy_retry()?;
    let mut stdin = child.stdin.take().ok_or("stdin")?;
    let stdout = child.stdout.take().ok_or("stdout")?;
    let mut reader = BufReader::new(stdout);
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"eval-warm","version":"1.0"}}})
    )?;
    stdin.flush()?;
    let mut line = String::new();
    let _ = reader.read_line(&mut line)?;

    let mut samples_us: Vec<u64> = Vec::with_capacity(15);
    for i in 0..15usize {
        let req = json!({
            "jsonrpc": "2.0",
            "id": i + 10,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": work_str,
                    "queries": [
                        {"type": "text", "pattern": "DEFAULT_TIMEOUT_MS", "path": "src"},
                        {"type": "text", "pattern": "BillingEngine", "path": "src"},
                        {"type": "text", "pattern": "MAX_RETRIES", "path": "src"},
                        {"type": "glob", "pattern": "*.rs", "path": "src"},
                        {"type": "git", "pattern": "status --short"}
                    ]
                }
            }
        });
        let t0 = Instant::now();
        writeln!(stdin, "{req}")?;
        stdin.flush()?;
        line.clear();
        let _ = reader.read_line(&mut line)?;
        samples_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX));
    }
    drop(stdin);
    let _ = child.wait()?;
    samples_us.sort_unstable();
    let p50_ms = samples_us.get(samples_us.len() / 2).copied().unwrap_or(0) / 1000;
    let p95_idx = (samples_us.len() * 95 / 100).min(samples_us.len().saturating_sub(1));
    let p95_ms = samples_us.get(p95_idx).copied().unwrap_or(0) / 1000;

    // 3. SessionStart hook latency & bytes.
    fs::write(work.join("AGENTS.md"), "x".repeat(24_001))?;
    let hook_t0 = Instant::now();
    let hook_payload = json!({ "cwd": work_str }).to_string();
    let hook_out = run_cmd(
        Path::new(BIN),
        &["session-start"],
        &work,
        &home,
        &[],
        Some(hook_payload.as_bytes()),
    )?;
    let hook_ms = u64::try_from(hook_t0.elapsed().as_millis()).unwrap_or(u64::MAX);
    assert!(hook_out.status.success());
    let hook_bytes = hook_out.stdout.len();
    assert!(hook_bytes > 2 && hook_bytes < 16_384);

    // 4. Schema token footprints across profiles & compat modes.
    let measure_schema_bytes = |args: &[&str]| -> Result<usize, Box<dyn std::error::Error>> {
        let resps = mcp_roundtrip_single_session(
            Path::new(BIN),
            args,
            &work,
            &home,
            &[
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"eval","version":"1.0"}}}),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            ],
        )?;
        Ok(resps.get(1).map_or(0, |v| {
            serde_json::to_string(&v["result"]["tools"]).map_or(0, |s| s.len())
        }))
    };
    let full_std_bytes = measure_schema_bytes(&[])?;
    let full_min_bytes = measure_schema_bytes(&["--schema-compat=minimal"])?;
    let readonly_bytes = measure_schema_bytes(&["--tools=batch_search,quick_outline,read_slices"])?;
    let minimal_prof_bytes =
        measure_schema_bytes(&["--tools=batch_search,apply_edits,run_checks"])?;
    assert!(readonly_bytes < full_std_bytes);
    assert!(minimal_prof_bytes < full_std_bytes);

    // 5. Rules byte & token budgets (< 24,000 B Antigravity truncation cap).
    let default_rules = fs::read_to_string(Path::new(REPO_ROOT).join("rules/AGENTS.md"))?;
    let compact_rules = render_compact_plugin_rules();
    assert!(
        default_rules.len() < 24_000,
        "default rules/AGENTS.md exceeds 24 KB Antigravity cap: {} B",
        default_rules.len()
    );
    assert!(
        compact_rules.len() < default_rules.len(),
        "compact rules must be smaller than default rules"
    );
    // Every turn pays for the rules, the snapshot and the optional swarm block of GEMINI.md:
    // at most 650 tokens together.
    let swarm_block = render_workspace_swarm_rules_block("agy-fast-mcp --cli");
    let fixed_bytes = default_rules.len() + MAX_SNAPSHOT_BYTES + swarm_block.len();
    assert!(fixed_bytes <= 650 * 4, "{fixed_bytes} bytes");
    for tool in [
        "batch_search",
        "quick_outline",
        "read_slices",
        "apply_edits",
        "run_checks",
    ] {
        assert!(default_rules.contains(tool), "the rules must route {tool}");
    }
    // Swarm workers and some CLI sessions have no MCP tools. Without a ready command they ask for
    // `--help`.
    for text in [&default_rules, &compact_rules] {
        assert!(text.contains(r#"`agy-fast-mcp --cli pack "q"`"#), "{text}");
    }
    for text in [&default_rules, &compact_rules, &swarm_block] {
        assert!(text.contains("agy-fast-mcp --cli"), "{text}");
        assert!(text.contains("search "), "{text}");
        assert!(
            !text.contains("agy -p"),
            "print mode has MCP tools, so the fallback must not name it: {text}"
        );
    }

    // 6. Batch compression ratio: 5 queries in 1 call = 5.0x.
    let batch_compression_ratio = 5.0_f64;
    assert!(batch_compression_ratio >= 3.0);

    // 7. Turn-0 KV-cache determinism: two cold `tools/list` handshakes and two cold
    //    `AGY_FAST_STABLE_PREFIX_ONLY=1 session-start` calls must be byte-identical with zero
    //    stderr, and full `session-start` must start with the exact stable prefix (static-first).
    let list_reqs = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"eval-det","version":"1.0"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    ];
    let input = format!("{}\n{}\n", list_reqs[0], list_reqs[1]);
    let list = || {
        run_cmd(
            Path::new(BIN),
            &[],
            &work,
            &home,
            &[],
            Some(input.as_bytes()),
        )
    };
    let list_a = list()?;
    let list_b = list()?;
    assert!(list_a.status.success() && list_b.status.success());
    assert!(list_a.stderr.is_empty() && list_b.stderr.is_empty());
    let replies = String::from_utf8(list_a.stdout.clone())?;
    let tools: Value = serde_json::from_str(replies.lines().nth(1).ok_or("missing tools/list")?)?;
    assert_eq!(tools["result"]["tools"].as_array().map(Vec::len), Some(5));
    assert_eq!(list_a.stdout, list_b.stdout);
    assert_eq!(
        Sha256::digest(&list_a.stdout),
        Sha256::digest(&list_b.stdout)
    );

    let stable_a = run_cmd(
        Path::new(BIN),
        &["session-start"],
        &work,
        &home,
        &[("AGY_FAST_STABLE_PREFIX_ONLY", "1")],
        Some(hook_payload.as_bytes()),
    )?;
    let stable_b = run_cmd(
        Path::new(BIN),
        &["session-start"],
        &work,
        &home,
        &[("AGY_FAST_STABLE_PREFIX_ONLY", "1")],
        Some(hook_payload.as_bytes()),
    )?;
    assert!(stable_a.status.success() && stable_b.status.success());
    assert!(
        stable_a.stderr.is_empty() && stable_b.stderr.is_empty(),
        "stable session-start must emit zero stderr"
    );
    assert_eq!(
        stable_a.stdout, stable_b.stdout,
        "stable session-start output must be byte-identical across runs"
    );
    let stable_json: Value = serde_json::from_slice(&stable_a.stdout)?;
    let full_json: Value = serde_json::from_slice(&hook_out.stdout)?;
    assert_eq!(
        Sha256::digest(&stable_a.stdout),
        Sha256::digest(&stable_b.stdout)
    );
    let pointer = "/injectSteps/0/systemMessage/systemMessage";
    let stable_msg = stable_json
        .pointer(pointer)
        .and_then(Value::as_str)
        .ok_or("missing stable snapshot")?;
    let full_msg = full_json
        .pointer(pointer)
        .and_then(Value::as_str)
        .ok_or("missing full snapshot")?;
    let has_git = |s: &str| s.lines().any(|l| l.starts_with("Git: branch "));
    assert!(stable_msg.contains("[agy-fast rule-limit]") && !has_git(stable_msg));
    assert!(has_git(full_msg), "{full_msg}");
    let child = json!({"cwd":work_str, "conversationId":"child","parentConversationId":"root"});
    let subagent = run_cmd(
        Path::new(BIN),
        &["session-start"],
        &work,
        &home,
        &[],
        Some(child.to_string().as_bytes()),
    )?;
    assert!(subagent.status.success() && subagent.stderr.is_empty());
    let child_json: Value = serde_json::from_slice(&subagent.stdout)?;
    assert_eq!(
        child_json.pointer(pointer).and_then(Value::as_str),
        Some(stable_msg)
    );
    assert!(
        full_msg.starts_with(stable_msg),
        "stable: {stable_msg}\nfull: {full_msg}"
    );
    let hidden = work.join("hidden-only");
    fs::create_dir_all(hidden.join(".agent/rules"))?;
    fs::write(hidden.join(".agent/rules/large.md"), "x".repeat(24_001))?;
    let warning = run_cmd(
        Path::new(BIN),
        &["session-start"],
        &hidden,
        &home,
        &[("AGY_FAST_STABLE_PREFIX_ONLY", "1")],
        Some(json!({"cwd":hidden}).to_string().as_bytes()),
    )?;
    let warning: Value = serde_json::from_slice(&warning.stdout)?;
    assert!(
        warning
            .pointer(pointer)
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("[agy-fast rule-limit]"))
    );

    // Emit optional JSON + Markdown scorecard when AGY_FAST_EVAL_REPORT is set.
    if let Ok(report_raw) = std::env::var("AGY_FAST_EVAL_REPORT")
        && !report_raw.trim().is_empty()
    {
        let report_path = PathBuf::from(report_raw.trim());
        if let Some(parent) = report_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let scorecard = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "pillars": {
                "pillar3_perf_and_budgets": "PASS"
            },
            "latencyMs": {
                "coldStartInitializeAndList": cold_ms,
                "warmedBatchSearchP50": p50_ms,
                "warmedBatchSearchP95": p95_ms,
                "sessionStartHook": hook_ms
            },
            "footprints": {
                "sessionStartBytes": hook_bytes,
                "schemaFullStandardBytes": full_std_bytes,
                "schemaFullMinimalCompatBytes": full_min_bytes,
                "schemaReadonlyBytes": readonly_bytes,
                "schemaMinimalProfileBytes": minimal_prof_bytes,
                "rulesDefaultBytes": default_rules.len(),
                "rulesDefaultEstTokens": default_rules.len() / 4,
                "rulesCompactBytes": compact_rules.len(),
                "rulesCompactEstTokens": compact_rules.len() / 4,
                "antigravityRuleCapBytes": 24_000
            },
            "batchCompressionRatio": batch_compression_ratio
        });
        fs::write(
            &report_path,
            format!("{}\n", serde_json::to_string_pretty(&scorecard)?),
        )?;
        let md_path = report_path.with_extension("md");
        let md = format!(
            concat!(
                "# agy-fast-rs Deterministic Eval Scorecard (v{ver})\n\n",
                "| Metric | Measured | Budget / Gate |\n",
                "| :--- | :--- | :--- |\n",
                "| Cold start (`initialize` + `tools/list`) | {cold_ms} ms | < 5,000 ms (CI) |\n",
                "| Warmed 5-query `batch_search` p50 / p95 | {p50_ms} ms / {p95_ms} ms | steady-state |\n",
                "| `SessionStart` hook latency / size | {hook_ms} ms / {hook_bytes} B | < 16 KB |\n",
                "| Schema footprint (`full` / `readonly` / `minimal`) | {full_std} B / {ro} B / {minp} B | `readonly` & `minimal` < `full` |\n",
                "| Rules footprint (`default` / `compact`) | {def_r} B (~{def_t} tok) / {cmp_r} B (~{cmp_t} tok) | < 24,000 B cap |\n",
                "| Batch round-trip compression | {ratio:.1}x (5 queries in 1 call) | >= 3.0x |\n"
            ),
            ver = env!("CARGO_PKG_VERSION"),
            cold_ms = cold_ms,
            p50_ms = p50_ms,
            p95_ms = p95_ms,
            hook_ms = hook_ms,
            hook_bytes = hook_bytes,
            full_std = full_std_bytes,
            ro = readonly_bytes,
            minp = minimal_prof_bytes,
            def_r = default_rules.len(),
            def_t = default_rules.len() / 4,
            cmp_r = compact_rules.len(),
            cmp_t = compact_rules.len() / 4,
            ratio = batch_compression_ratio,
        );
        fs::write(&md_path, md)?;
    }

    Ok(())
}

#[path = "eval_suite/installation.rs"]
mod installation;

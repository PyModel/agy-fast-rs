//! Native pure-Rust multi-scenario stress & concurrency torture benchmark suite.
//!
//! Offline port of `scripts/stress-benchmark.mjs` exercising the real MCP stdio server
//! across 7 heavy scenarios in temporary directories with zero Node.js dependency.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::protocol::mcp::McpStdioServer;
use crate::runtime::{AgyFastServerOptions, create_agy_fast_server};
use crate::utils::snapshot::build_workspace_snapshot;

/// Scale preset controlling fixture volume and concurrency depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StressScale {
    Quick,
    Standard,
    Heavy,
}

impl StressScale {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "quick" => Some(Self::Quick),
            "standard" => Some(Self::Standard),
            "heavy" => Some(Self::Heavy),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Standard => "standard",
            Self::Heavy => "heavy",
        }
    }

    const fn monorepo_files(self) -> usize {
        match self {
            Self::Quick => 300,
            Self::Standard => 1_500,
            Self::Heavy => 2_500,
        }
    }

    const fn large_file_lines(self) -> usize {
        match self {
            Self::Quick => 400,
            Self::Standard => 1_500,
            Self::Heavy => 3_000,
        }
    }

    const fn edit_files(self) -> usize {
        match self {
            Self::Quick => 16,
            Self::Standard => 32,
            Self::Heavy => 50,
        }
    }

    const fn concurrent_mcp_requests(self) -> usize {
        match self {
            Self::Quick => 16,
            Self::Standard => 28,
            Self::Heavy => 40,
        }
    }
}

/// Measured outcome for a single stress scenario.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StressScenarioResult {
    pub id: u8,
    pub name: String,
    pub passed: bool,
    pub elapsed_ms: u64,
    pub detail: String,
}

/// Aggregate stress suite report.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StressReport {
    pub scale: String,
    pub passed: bool,
    pub total_elapsed_ms: u64,
    pub scenarios: Vec<StressScenarioResult>,
}

fn elapsed_ms_u64(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

async fn call_mcp_ndjson(
    server: &McpStdioServer,
    requests: &[Value],
) -> Result<Vec<Value>, String> {
    let mut input = String::new();
    for req in requests {
        let line = serde_json::to_string(req)
            .map_err(|e| format!("Failed to serialize MCP request: {e}"))?;
        input.push_str(&line);
        input.push('\n');
    }
    let mut out = Vec::new();
    server.listen(input.as_bytes(), &mut out).await;
    let text = String::from_utf8(out).map_err(|e| format!("Invalid UTF-8 MCP output: {e}"))?;
    let mut parsed = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("Failed to parse MCP JSON response: {e}"))?;
        parsed.push(val);
    }
    Ok(parsed)
}

fn response_text_for_id(responses: &[Value], target_id: i64) -> Option<(String, bool)> {
    for resp in responses {
        if resp.get("id").and_then(Value::as_i64) == Some(target_id) {
            let result = resp.get("result")?;
            let is_err = result
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let text = result
                .get("content")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            return Some((text, is_err));
        }
    }
    None
}

async fn scenario_1_monorepo_search(
    root: &Path,
    scale: StressScale,
    server: &McpStdioServer,
) -> Result<StressScenarioResult, String> {
    let file_count = scale.monorepo_files();
    let repo = root.join("s1-monorepo");
    let pkg_dirs = ["packages/api/src", "packages/web/src", "packages/core/src"];
    for rel in pkg_dirs {
        fs::create_dir_all(repo.join(rel)).map_err(|e| format!("s1 create dir failed: {e}"))?;
    }
    fs::create_dir_all(repo.join("node_modules/noisy-pkg"))
        .map_err(|e| format!("s1 create node_modules failed: {e}"))?;
    fs::write(
        repo.join("node_modules/noisy-pkg/index.js"),
        "export const NEEDLE_TOKEN = 'ignored_noise';\n",
    )
    .map_err(|e| format!("s1 write noise failed: {e}"))?;

    for idx in 0..file_count {
        let dir = pkg_dirs[idx % pkg_dirs.len()];
        let (ext, body) = match idx % 4 {
            0 => (
                "ts",
                format!(
                    "export function handler_{idx}(input: string): string {{\n  return input + \"_{idx}\";\n}}\n{}",
                    if idx % 25 == 0 {
                        "export const NEEDLE_TOKEN = 'found_ts';\n"
                    } else {
                        ""
                    }
                ),
            ),
            1 => (
                "rs",
                format!(
                    "pub fn compute_{idx}(n: usize) -> usize {{\n    n.saturating_add({idx})\n}}\n{}",
                    if idx % 25 == 0 {
                        "pub const NEEDLE_TOKEN: &str = \"found_rs\";\n"
                    } else {
                        ""
                    }
                ),
            ),
            2 => (
                "py",
                format!(
                    "def process_{idx}(x: int) -> int:\n    return x + {idx}\n{}",
                    if idx % 25 == 0 {
                        "NEEDLE_TOKEN = 'found_py'\n"
                    } else {
                        ""
                    }
                ),
            ),
            _ => (
                "go",
                format!(
                    "package svc\nfunc Run{idx}(v int) int {{ return v + {idx} }}\n{}",
                    if idx % 25 == 0 {
                        "const NEEDLE_TOKEN = \"found_go\"\n"
                    } else {
                        ""
                    }
                ),
            ),
        };
        let path = repo.join(dir).join(format!("mod_{idx:04}.{ext}"));
        fs::write(&path, body).map_err(|e| format!("s1 write file failed: {e}"))?;
    }

    let start = Instant::now();
    let cwd = repo.to_string_lossy().into_owned();
    let resps = call_mcp_ndjson(
        server,
        &[json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": cwd,
                    "queries": [
                        { "type": "text", "pattern": "NEEDLE_TOKEN", "outputMode": "count" },
                        { "type": "regex", "pattern": "fn compute_\\d+", "outputMode": "files_with_matches" },
                        { "type": "symbol", "pattern": "handler_0" },
                        { "type": "fuzzy", "pattern": "mod_0050" }
                    ]
                }
            }
        })],
    )
    .await?;
    let elapsed = elapsed_ms_u64(start);
    let Some((text, is_err)) = response_text_for_id(&resps, 1) else {
        return Err("s1 missing batch_search response".to_owned());
    };
    let ok = !is_err
        && text.contains("NEEDLE_TOKEN")
        && !text.contains("node_modules/noisy-pkg")
        && text.contains("handler_0");
    Ok(StressScenarioResult {
        id: 1,
        name: "Multi-core monorepo batch_search".to_owned(),
        passed: ok,
        elapsed_ms: elapsed,
        detail: format!("{file_count} files + node_modules noise, 4 queries in {elapsed}ms"),
    })
}

async fn scenario_2_large_outlines_and_utf8(
    root: &Path,
    scale: StressScale,
    server: &McpStdioServer,
) -> Result<StressScenarioResult, String> {
    let lines_per_file = scale.large_file_lines();
    let dir = root.join("s2-outlines");
    fs::create_dir_all(&dir).map_err(|e| format!("s2 mkdir failed: {e}"))?;

    let mut ts_src = String::new();
    let mut py_src = String::new();
    let mut rs_src = String::new();
    let mut go_src = String::from("package stress\n\ntype Worker struct{}\n\n");
    let funcs = (lines_per_file / 10).max(20);
    for i in 0..funcs {
        let _ = writeln!(
            ts_src,
            "export function fn_{i}(x: number): number {{ return x + {i}; }}"
        );
        let _ = writeln!(
            py_src,
            "def py_fn_{i}(x: int) -> int:\n    return x + {i}\n"
        );
        let _ = writeln!(rs_src, "pub fn rs_fn_{i}(x: usize) -> usize {{ x + {i} }}");
        let _ = writeln!(
            go_src,
            "func (w *Worker) GoFn{i}(x int) int {{ return x + {i} }}"
        );
    }
    let _ = writeln!(ts_src, "// CJK & emoji boundary: 测试 🚀 日本語");

    fs::write(dir.join("big.ts"), ts_src).map_err(|e| format!("s2 write ts: {e}"))?;
    fs::write(dir.join("big.py"), py_src).map_err(|e| format!("s2 write py: {e}"))?;
    fs::write(dir.join("big.rs"), rs_src).map_err(|e| format!("s2 write rs: {e}"))?;
    fs::write(dir.join("big.go"), go_src).map_err(|e| format!("s2 write go: {e}"))?;

    let start = Instant::now();
    let cwd = dir.to_string_lossy().into_owned();
    let resps = call_mcp_ndjson(
        server,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "quick_outline",
                    "arguments": {
                        "cwd": cwd,
                        "paths": ["big.ts", "big.go", "big.rs", "big.py"],
                        "mode": "skeleton"
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "read_slices",
                    "arguments": {
                        "cwd": cwd,
                        "symbols": ["big.go::Worker.GoFn0", "big.rs::rs_fn_0", "big.ts::fn_0"]
                    }
                }
            }),
        ],
    )
    .await?;
    let elapsed = elapsed_ms_u64(start);
    let ok2 = response_text_for_id(&resps, 2).is_some_and(|(t, e)| {
        !e && t.contains("big.go") && t.contains("big.rs") && t.contains("big.ts")
    });
    let ok3 = response_text_for_id(&resps, 3).is_some_and(|(t, e)| {
        !e && t.contains("GoFn0") && t.contains("rs_fn_0") && t.contains("fn_0")
    });
    Ok(StressScenarioResult {
        id: 2,
        name: "Large multi-language outlines & UTF-8 slices".to_owned(),
        passed: ok2 && ok3,
        elapsed_ms: elapsed,
        detail: format!(
            "4 languages ({funcs} fns each) skeleton + Go/Rust/TS symbol slices in {elapsed}ms"
        ),
    })
}

#[optimize(size)]
async fn scenario_3_batch_apply_edits(
    root: &Path,
    scale: StressScale,
    server: &McpStdioServer,
) -> Result<StressScenarioResult, String> {
    let count = scale.edit_files();
    let dir = root.join("s3-edits");
    fs::create_dir_all(&dir).map_err(|e| format!("s3 mkdir: {e}"))?;

    let mut edits = Vec::with_capacity(count);
    for i in 0..count {
        let fname = format!("file_{i:02}.txt");
        fs::write(dir.join(&fname), format!("line1\nOLD_{i}\nline3\n"))
            .map_err(|e| format!("s3 write {fname}: {e}"))?;
        edits.push(json!({
            "path": fname,
            "hunks": [{ "target": format!("OLD_{i}"), "replacement": format!("NEW_$&_{i}") }]
        }));
    }

    let start = Instant::now();
    let cwd = dir.to_string_lossy().into_owned();
    // 1. Atomic batch apply with literal `$&` safety (await completion before rollback probe).
    let resps4 = call_mcp_ndjson(
        server,
        &[json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "apply_edits",
                "arguments": { "cwd": cwd, "edits": edits }
            }
        })],
    )
    .await?;
    let ok4 = response_text_for_id(&resps4, 4).is_some_and(|(_, e)| !e);
    let applied_file0 = fs::read_to_string(dir.join("file_00.txt")).unwrap_or_default();
    let first_applied = ok4 && applied_file0.contains("NEW_$&_0");

    // 2. Atomic rollback check: first target matches, second file fails.
    let ok5 = if first_applied {
        let resps5 = call_mcp_ndjson(
            server,
            &[json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "apply_edits",
                    "arguments": {
                        "cwd": cwd,
                        "edits": [
                            { "path": "file_00.txt", "hunks": [{ "target": "NEW_$&_0", "replacement": "SHOULD_ROLLBACK" }] },
                            { "path": "file_01.txt", "hunks": [{ "target": "NONEXISTENT_TARGET", "replacement": "X" }] }
                        ]
                    }
                }
            })],
        )
        .await?;
        response_text_for_id(&resps5, 5)
            .is_some_and(|(t, e)| e && t.contains("file_01.txt") && !t.contains("file_00.txt"))
    } else {
        false
    };
    let elapsed = elapsed_ms_u64(start);
    let file0 = fs::read_to_string(dir.join("file_00.txt")).unwrap_or_default();
    let preserved = file0.contains("NEW_$&_0") && !file0.contains("SHOULD_ROLLBACK");
    Ok(StressScenarioResult {
        id: 3,
        name: "Atomic batch apply_edits & rollback".to_owned(),
        passed: first_applied && ok5 && preserved,
        elapsed_ms: elapsed,
        detail: format!("{count} atomic writes + literal $& safety + rollback in {elapsed}ms"),
    })
}

async fn scenario_4_concurrent_run_checks(
    root: &Path,
    server: &McpStdioServer,
) -> Result<StressScenarioResult, String> {
    let dir = root.join("s4-checks");
    fs::create_dir_all(&dir).map_err(|e| format!("s4 mkdir: {e}"))?;
    let start = Instant::now();
    let cwd = dir.to_string_lossy().into_owned();
    let cmds: Vec<Value> = (0..4)
        .map(|i| {
            json!({
                "name": format!("check-{i}"),
                "command": format!("echo check-{i}-ok")
            })
        })
        .collect();
    let resps = call_mcp_ndjson(
        server,
        &[json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "run_checks",
                "arguments": { "cwd": cwd, "commands": cmds, "concurrency": 4 }
            }
        })],
    )
    .await?;
    let elapsed = elapsed_ms_u64(start);
    let ok = response_text_for_id(&resps, 6).is_some_and(|(t, e)| {
        !e && !t.contains("[FAIL")
            && !t.contains("FAIL (")
            && !t.contains("[TIMEOUT")
            && t.matches("- [PASS ").count() == 4
            && (0..4)
                .all(|i| t.contains(&format!("check-{i}")) && t.contains(&format!("check-{i}-ok")))
    });
    Ok(StressScenarioResult {
        id: 4,
        name: "Concurrent run_checks compaction".to_owned(),
        passed: ok,
        elapsed_ms: elapsed,
        detail: format!("4 concurrent checks in {elapsed}ms"),
    })
}

async fn scenario_5_session_start_snapshot(root: &Path) -> Result<StressScenarioResult, String> {
    let repo = root.join("s1-monorepo");
    let start = Instant::now();
    let snap_cold = build_workspace_snapshot(&repo, 1_500).await?;
    let cold_ms = elapsed_ms_u64(start);
    let warm_start = Instant::now();
    let snap_warm = build_workspace_snapshot(&repo, 1_500).await?;
    let warm_ms = elapsed_ms_u64(warm_start);
    let ok = !snap_cold.is_empty() && !snap_warm.is_empty();
    Ok(StressScenarioResult {
        id: 5,
        name: "SessionStart snapshot cold/warm".to_owned(),
        passed: ok,
        elapsed_ms: cold_ms.saturating_add(warm_ms),
        detail: format!("cold={cold_ms}ms, warm={warm_ms}ms ({} B)", snap_warm.len()),
    })
}

async fn scenario_6_mcp_stdio_concurrency(
    root: &Path,
    scale: StressScale,
) -> Result<StressScenarioResult, String> {
    let server = create_agy_fast_server(AgyFastServerOptions::default())?;
    let req_count = scale.concurrent_mcp_requests();
    let cwd = root.join("s1-monorepo").to_string_lossy().into_owned();
    let mut requests = Vec::with_capacity(req_count + 2);
    requests.push(json!({
        "jsonrpc": "2.0",
        "id": 100,
        "method": "initialize",
        "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "stress", "version": "1.0" } }
    }));
    requests.push(json!({
        "jsonrpc": "2.0",
        "id": 101,
        "method": "tools/list"
    }));
    for i in 0..req_count {
        let id = i64::try_from(200 + i).unwrap_or(200);
        requests.push(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": cwd,
                    "queries": [{ "type": "glob", "pattern": "*.rs", "maxResults": 5 }]
                }
            }
        }));
    }

    let start = Instant::now();
    let resps = call_mcp_ndjson(&server, &requests).await?;
    let elapsed = elapsed_ms_u64(start);
    let init_ok = resps.iter().any(|r| {
        r.get("id").and_then(Value::as_i64) == Some(100)
            && r.get("error").is_none()
            && r.get("result").is_some()
    });
    let tools_ok = resps.iter().any(|r| {
        r.get("id").and_then(Value::as_i64) == Some(101)
            && r.get("error").is_none()
            && r.pointer("/result/tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| {
                    tools.len() == 5 && tools.iter().all(|t| t.get("annotations").is_some())
                })
    });
    let calls_ok = (0..req_count).all(|i| {
        let target_id = i64::try_from(200 + i).unwrap_or(200);
        resps.iter().any(|r| {
            r.get("id").and_then(Value::as_i64) == Some(target_id)
                && r.get("error").is_none()
                && r.get("result").is_some()
                && r.pointer("/result/isError").and_then(Value::as_bool) != Some(true)
        })
    });
    let ok = resps.len() == req_count + 2 && init_ok && tools_ok && calls_ok;
    Ok(StressScenarioResult {
        id: 6,
        name: "MCP stdio concurrency torture".to_owned(),
        passed: ok,
        elapsed_ms: elapsed,
        detail: format!(
            "{req_count} concurrent requests ({} responses) in {elapsed}ms",
            resps.len()
        ),
    })
}

async fn scenario_7_edge_paths(
    root: &Path,
    server: &McpStdioServer,
) -> Result<StressScenarioResult, String> {
    let dir = root.join("s7-edge");
    let nested = dir
        .join("dir with spaces (v2)")
        .join("日本語")
        .join("a/b/c/d");
    fs::create_dir_all(&nested).map_err(|e| format!("s7 mkdir: {e}"))?;
    fs::write(nested.join("edge (1).ts"), "export const EDGE_OK = true;\n")
        .map_err(|e| format!("s7 write: {e}"))?;

    let start = Instant::now();
    let cwd = dir.to_string_lossy().into_owned();
    let resps = call_mcp_ndjson(
        server,
        &[json!({
            "jsonrpc": "2.0",
            "id": 700,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": cwd,
                    "queries": [{ "type": "text", "pattern": "EDGE_OK" }]
                }
            }
        })],
    )
    .await?;
    let elapsed = elapsed_ms_u64(start);
    let ok = response_text_for_id(&resps, 700)
        .is_some_and(|(t, e)| !e && t.contains("EDGE_OK") && t.contains("edge (1).ts"));
    Ok(StressScenarioResult {
        id: 7,
        name: "Cross-platform edge paths (spaces/parens/CJK)".to_owned(),
        passed: ok,
        elapsed_ms: elapsed,
        detail: format!("spaces + parens + CJK + deep nesting in {elapsed}ms"),
    })
}

/// Run the full 7-scenario offline stress & concurrency torture suite.
#[optimize(size)]
pub fn run_stress_benchmark(scale: StressScale) -> Result<StressReport, String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Failed to create Tokio runtime for stress benchmark: {e}"))?;

    let tmp = TempDir::new().map_err(|e| format!("Failed to create temp dir: {e}"))?;
    let suite_start = Instant::now();
    let server = create_agy_fast_server(AgyFastServerOptions::default())?;

    let scenarios = rt.block_on(async {
        let mut results = Vec::with_capacity(7);
        results.push(scenario_1_monorepo_search(tmp.path(), scale, &server).await?);
        results.push(scenario_2_large_outlines_and_utf8(tmp.path(), scale, &server).await?);
        results.push(scenario_3_batch_apply_edits(tmp.path(), scale, &server).await?);
        results.push(scenario_4_concurrent_run_checks(tmp.path(), &server).await?);
        results.push(scenario_5_session_start_snapshot(tmp.path()).await?);
        results.push(scenario_6_mcp_stdio_concurrency(tmp.path(), scale).await?);
        results.push(scenario_7_edge_paths(tmp.path(), &server).await?);
        Ok::<Vec<StressScenarioResult>, String>(results)
    })?;

    let passed = scenarios.iter().all(|s| s.passed);
    Ok(StressReport {
        scale: scale.as_str().to_owned(),
        passed,
        total_elapsed_ms: elapsed_ms_u64(suite_start),
        scenarios,
    })
}

/// Format a [`StressReport`] as a concise Markdown table.
#[must_use]
pub fn format_stress_markdown(report: &StressReport) -> String {
    let mut out = format!(
        "# agy-fast Native Stress Benchmark (scale: {}, status: {}, total: {} ms)\n\n\
         | # | Scenario | Status | Time | Details |\n\
         | --- | --- | --- | ---: | --- |\n",
        report.scale,
        if report.passed { "PASS" } else { "FAIL" },
        report.total_elapsed_ms
    );
    for s in &report.scenarios {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} ms | {} |",
            s.id,
            s.name,
            if s.passed { "PASS" } else { "FAIL" },
            s.elapsed_ms,
            s.detail
        );
    }
    out
}

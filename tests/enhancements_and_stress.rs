//! Offline integration & regression tests for:
//! - Multi-core parallel `batch_search` deterministic ordering & `maxResults` truncation
//! - MCP tool `annotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`)
//!   and `notifications/progress` when `_meta.progressToken` is supplied
//! - Go, Rust, and TypeScript symbol outliners
//! - Native pure-Rust `benchmark stress --scale=quick`, `benchmark suggest`, `doctor --tune`, and Windows ARM64 archive candidates

use std::fs;
use std::process::Command;

use agy_fast::outliners::extract_symbols;
use agy_fast::phase2::benchmark::suggest::generate_tuning_recommendations;
use agy_fast::runtime::{AgyFastServerOptions, create_agy_fast_server};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

#[tokio::test]
async fn parallel_batch_search_preserves_order_counts_and_max_results() -> TestResult {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    for dir_idx in 0..5 {
        let sub = root.join(format!("pkg_{dir_idx:02}"));
        fs::create_dir_all(&sub)?;
        for file_idx in 0..18 {
            let content = format!(
                "pub const ITEM_{dir_idx}_{file_idx}: &str = \"PARALLEL_HIT\";\n\
                 pub fn f_{dir_idx}_{file_idx}() {{}}\n"
            );
            fs::write(sub.join(format!("mod_{file_idx:02}.rs")), content)?;
        }
    }

    let server = create_agy_fast_server(AgyFastServerOptions::default())?;
    let cwd = root.to_string_lossy().into_owned();
    let reqs = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": cwd,
                    "queries": [
                        { "type": "text", "pattern": "PARALLEL_HIT", "outputMode": "files_with_matches", "maxResults": 100 }
                    ]
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": cwd,
                    "queries": [
                        { "type": "text", "pattern": "PARALLEL_HIT", "outputMode": "files_with_matches", "maxResults": 10 }
                    ]
                }
            }
        }),
    ];
    let mut input = String::new();
    for r in &reqs {
        input.push_str(&serde_json::to_string(r)?);
        input.push('\n');
    }
    let mut out = Vec::new();
    server.listen(input.as_bytes(), &mut out).await;
    let out_str = String::from_utf8(out)?;
    let responses: Vec<Value> = out_str
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<Vec<_>, _>>()?;

    let text1 = responses
        .iter()
        .find(|v| v.get("id").and_then(Value::as_i64) == Some(1))
        .and_then(|v| v.pointer("/result/content/0/text"))
        .and_then(Value::as_str)
        .ok_or("missing response 1")?;
    let file_lines_1: Vec<&str> = text1
        .lines()
        .filter(|l| {
            l.starts_with("pkg_")
                && std::path::Path::new(l)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        })
        .collect();
    assert_eq!(file_lines_1.len(), 90, "expected all 90 files in output");
    let mut sorted_copy = file_lines_1.clone();
    sorted_copy.sort_unstable();
    assert_eq!(
        file_lines_1, sorted_copy,
        "parallel search output must preserve deterministic sorted file order"
    );

    let text2 = responses
        .iter()
        .find(|v| v.get("id").and_then(Value::as_i64) == Some(2))
        .and_then(|v| v.pointer("/result/content/0/text"))
        .and_then(Value::as_str)
        .ok_or("missing response 2")?;
    let file_lines_2: Vec<&str> = text2
        .lines()
        .filter(|l| {
            l.starts_with("pkg_")
                && std::path::Path::new(l)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        })
        .collect();
    assert_eq!(
        file_lines_2.len(),
        10,
        "maxResults=10 must cap output to first 10 sorted files"
    );
    assert_eq!(file_lines_2, &file_lines_1[..10]);
    Ok(())
}

#[tokio::test]
async fn mcp_tools_list_annotations_and_progress_notifications() -> TestResult {
    let tmp = TempDir::new()?;
    fs::write(tmp.path().join("demo.rs"), "pub fn alpha() {}\n")?;
    let cwd = tmp.path().to_string_lossy().into_owned();

    let server = create_agy_fast_server(AgyFastServerOptions::default())?;
    let reqs = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "quick_outline",
                "arguments": { "cwd": cwd, "paths": ["demo.rs"] },
                "_meta": { "progressToken": "tok-42" }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "quick_outline",
                "arguments": { "cwd": cwd, "paths": ["demo.rs"] }
            }
        }),
    ];
    let mut input = String::new();
    for r in &reqs {
        input.push_str(&serde_json::to_string(r)?);
        input.push('\n');
    }
    let mut out = Vec::new();
    server.listen(input.as_bytes(), &mut out).await;
    let out_str = String::from_utf8(out)?;
    let frames: Vec<Value> = out_str
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<Vec<_>, _>>()?;

    let tools = frames
        .iter()
        .find(|v| v.get("id").and_then(Value::as_i64) == Some(1))
        .and_then(|v| v.pointer("/result/tools"))
        .and_then(Value::as_array)
        .ok_or("missing tools/list tools array")?;
    assert_eq!(tools.len(), 5);
    // A host that checks arguments against the schema then rejects an unknown mode itself.
    let run_checks_modes = tools
        .iter()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some("run_checks"))
        .and_then(|tool| tool.pointer("/inputSchema/properties/outputMode/enum"));
    assert_eq!(run_checks_modes, Some(&json!(["compact", "full"])));

    for tool in tools {
        let name = tool
            .get("name")
            .and_then(Value::as_str)
            .ok_or("missing tool name")?;
        let ann = tool
            .get("annotations")
            .and_then(Value::as_object)
            .ok_or("missing annotations object")?;
        let read_only = ann.get("readOnlyHint").and_then(Value::as_bool);
        let destructive = ann.get("destructiveHint").and_then(Value::as_bool);
        match name {
            "batch_search" | "read_slices" | "quick_outline" => {
                assert_eq!(read_only, Some(true), "{name} should be readOnlyHint=true");
                assert_eq!(
                    destructive,
                    Some(false),
                    "{name} should be destructiveHint=false"
                );
            }
            "apply_edits" | "run_checks" => {
                assert_eq!(
                    read_only,
                    Some(false),
                    "{name} should be readOnlyHint=false"
                );
                assert_eq!(
                    destructive,
                    Some(true),
                    "{name} should be destructiveHint=true"
                );
                assert_eq!(
                    ann.get("openWorldHint").and_then(Value::as_bool),
                    Some(true),
                    "{name} should be openWorldHint=true"
                );
            }
            other => return Err(format!("unexpected tool {other}").into()),
        }
    }

    let progress_frames: Vec<&Value> = frames
        .iter()
        .filter(|v| v.get("method").and_then(Value::as_str) == Some("notifications/progress"))
        .collect();
    assert_eq!(
        progress_frames.len(),
        2,
        "expected start + finish progress notifications only for the call with progressToken, got: {progress_frames:?}"
    );
    assert_eq!(
        progress_frames[0].pointer("/params/progressToken"),
        Some(&json!("tok-42"))
    );
    assert_eq!(
        progress_frames[0].pointer("/params/progress"),
        Some(&json!(0))
    );
    assert_eq!(
        progress_frames[1].pointer("/params/progress"),
        Some(&json!(1))
    );
    Ok(())
}

#[test]
fn outliners_extract_go_rust_and_typescript_symbols() {
    let go_src = "\
package billing

type Payable interface {
    Amount() int
}

type Invoice struct {
    Total int
}

func (i *Invoice) Amount() int {
    return i.Total
}

func NewInvoice(total int) *Invoice {
    return &Invoice{Total: total}
}
";
    let go_syms = extract_symbols("pkg/billing.go", go_src);
    let go_names: Vec<&str> = go_syms.iter().map(|s| s.name.as_str()).collect();
    assert!(go_names.contains(&"Payable"), "{go_names:?}");
    assert!(go_names.contains(&"Invoice"), "{go_names:?}");
    assert!(go_names.contains(&"Invoice.Amount"), "{go_names:?}");
    assert!(go_names.contains(&"NewInvoice"), "{go_names:?}");

    let rs_src = "\
pub enum Status {
    Open,
    Closed,
}

pub struct Invoice {
    pub total: u64,
}

impl Invoice {
    pub fn amount(&self) -> u64 {
        self.total
    }
}

pub fn build_invoice(total: u64) -> Invoice {
    Invoice { total }
}
";
    let rs_syms = extract_symbols("src/billing.rs", rs_src);
    let rs_names: Vec<&str> = rs_syms.iter().map(|s| s.name.as_str()).collect();
    assert!(rs_names.contains(&"Status"), "{rs_names:?}");
    assert!(rs_names.contains(&"Invoice"), "{rs_names:?}");
    assert!(rs_names.contains(&"build_invoice"), "{rs_names:?}");

    let ts_src = "\
export interface Payable {
  amount(): number;
}

export class Invoice implements Payable {
  amount(): number {
    return 42;
  }
}

export function helperFn(n: number): number {
  return n + 1;
}
";
    let ts_syms = extract_symbols("src/invoice.ts", ts_src);
    let ts_names: Vec<&str> = ts_syms.iter().map(|s| s.name.as_str()).collect();
    assert!(ts_names.contains(&"Payable"), "{ts_names:?}");
    assert!(ts_names.contains(&"Invoice"), "{ts_names:?}");
    assert!(ts_names.contains(&"helperFn"), "{ts_names:?}");
}

#[test]
fn benchmark_stress_quick_and_suggest_work_offline() -> TestResult {
    // 1. Native 7-scenario stress suite (--scale=quick --json).
    let stress_out = Command::new(BIN)
        .args(["benchmark", "stress", "--scale=quick", "--json"])
        .output()?;
    assert!(
        stress_out.status.success(),
        "benchmark stress --scale=quick failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&stress_out.stdout),
        String::from_utf8_lossy(&stress_out.stderr)
    );
    let report: Value = serde_json::from_slice(&stress_out.stdout)?;
    assert_eq!(report.get("passed").and_then(Value::as_bool), Some(true));
    assert_eq!(
        report
            .get("scenarios")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(7)
    );

    // 2. Suggest advisor against synthetic doctor report JSON (including quoted targetDir).
    let synthetic_doctor = json!({
        "targetDir": "/tmp/custom \"quoted\" dir",
        "toolLoading": { "acpEagerRisk": true, "mismatch": true },
        "toolProfile": { "mismatch": false },
        "hostHygiene": {
            "oversizedRules": [{ "label": "AGENTS.md", "bytes": 26000, "truncatedBytes": 2000 }],
            "staleDisabledMcp": []
        },
        "spillCache": { "enabled": false },
        "localStorage": { "totalTrackedBytes": 100, "staleSessions60d": 0 }
    });
    let recs = generate_tuning_recommendations(None, Some(&synthetic_doctor));
    let ids: Vec<&str> = recs.iter().map(|r| r.id.as_str()).collect();
    assert!(ids.contains(&"acp-tool-loading-lazy"), "{ids:?}");
    assert!(ids.contains(&"sync-tool-config"), "{ids:?}");
    assert!(ids.contains(&"compact-rules-profile"), "{ids:?}");
    assert!(ids.contains(&"enable-spill-cache"), "{ids:?}");
    for rec in &recs {
        assert!(
            rec.command.contains("--target "),
            "expected quoted --target in command: {}",
            rec.command
        );
    }
    assert_eq!(
        agy_fast::phase2::benchmark::suggest::format_target_flag_for_platform(
            r"C:\plugins\$cache's dir",
            true
        ),
        " --target 'C:\\plugins\\$cache''s dir'"
    );
    assert_eq!(
        agy_fast::phase2::benchmark::suggest::format_target_flag_for_platform(
            "/tmp/custom \"quoted\" dir",
            false
        ),
        " --target \"/tmp/custom \\\"quoted\\\" dir\""
    );

    // 3. CLI `benchmark suggest` rejects explicit nonexistent paths and reports zero-session empty dir.
    let tmp = TempDir::new()?;
    let missing_path = tmp.path().join("does-not-exist-transcript");
    let missing_out = Command::new(BIN)
        .args(["benchmark", "suggest", &missing_path.to_string_lossy()])
        .output()?;
    assert!(
        !missing_out.status.success(),
        "benchmark suggest must reject explicit nonexistent path"
    );

    let suggest_text_out = Command::new(BIN)
        .args(["benchmark", "suggest", &tmp.path().to_string_lossy()])
        .output()?;
    assert!(
        suggest_text_out.status.success(),
        "benchmark suggest text mode failed: {}",
        String::from_utf8_lossy(&suggest_text_out.stderr)
    );
    let suggest_text = String::from_utf8_lossy(&suggest_text_out.stdout);
    assert!(
        suggest_text.contains("No matching sessions analyzed")
            && !suggest_text.contains("looks healthy"),
        "expected zero-session notice, got: {suggest_text}"
    );

    let suggest_out = Command::new(BIN)
        .args([
            "benchmark",
            "suggest",
            &tmp.path().to_string_lossy(),
            "--json",
        ])
        .output()?;
    assert!(
        suggest_out.status.success(),
        "benchmark suggest failed: {}",
        String::from_utf8_lossy(&suggest_out.stderr)
    );
    let suggest_json: Value = serde_json::from_slice(&suggest_out.stdout)?;
    assert!(suggest_json.get("recommendations").is_some());

    // 4. Windows ARM64 native updater candidate parity with Prism x86_64 fallback.
    assert_eq!(
        agy_fast::phase2::native_update::candidate_release_archive_names_for("windows", "aarch64"),
        vec![
            "agy-fast-rs-aarch64-pc-windows-msvc.zip",
            "agy-fast-rs-x86_64-pc-windows-msvc.zip",
        ]
    );
    Ok(())
}

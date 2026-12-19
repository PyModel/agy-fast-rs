//! Offline integration & regression tests for:
//! - Multi-core parallel `batch_search` deterministic ordering & `maxResults` truncation
//! - MCP tool `annotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`)
//!   and `notifications/progress` when `_meta.progressToken` is supplied
//! - Ruby (`.rb`) and PHP (`.php`) symbol outliners
//! - Native pure-Rust `benchmark stress --scale=quick`, `benchmark suggest`, and `doctor --tune`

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
fn outliners_extract_ruby_and_php_symbols() -> TestResult {
    let ruby_src = "\
MAX_RETRIES = 3

module Billing
  class Invoice
    class << self
      def factory
        new
      end
    end

    def self.build(id)
      new(id)
    end

    def greet(name = \"world\")
      \"hi #{name}\"
    end

    def quick(x = 1) = x + 1

    def total(tax)
      if tax > 0
        100 + tax
      end
    end
  end
end
";
    let rb_syms = extract_symbols("app/billing.rb", ruby_src);
    let rb_names: Vec<(&str, &str)> = rb_syms
        .iter()
        .map(|s| (s.kind.as_str(), s.name.as_str()))
        .collect();
    assert!(rb_names.contains(&("const", "MAX_RETRIES")), "{rb_names:?}");
    assert!(rb_names.contains(&("module", "Billing")), "{rb_names:?}");
    assert!(
        rb_names.contains(&("class", "Billing::Invoice")),
        "{rb_names:?}"
    );
    assert!(
        rb_names.contains(&("method", "Billing::Invoice.self.build")),
        "{rb_names:?}"
    );
    assert!(
        rb_names.contains(&("method", "Billing::Invoice.greet")),
        "{rb_names:?}"
    );
    assert!(
        rb_names.contains(&("method", "Billing::Invoice.quick")),
        "{rb_names:?}"
    );
    assert!(
        rb_names.contains(&("method", "Billing::Invoice.total")),
        "{rb_names:?}"
    );
    let greet_sym = rb_syms
        .iter()
        .find(|s| s.name == "Billing::Invoice.greet")
        .ok_or("missing greet symbol")?;
    assert!(
        greet_sym.start_line < greet_sym.end_line,
        "multi-line method with default arg must span to its end line: {greet_sym:?}"
    );
    let quick_sym = rb_syms
        .iter()
        .find(|s| s.name == "Billing::Invoice.quick")
        .ok_or("missing quick symbol")?;
    assert_eq!(
        quick_sym.start_line, quick_sym.end_line,
        "endless method with default arg must stay single-line: {quick_sym:?}"
    );
    let invoice_sym = rb_syms
        .iter()
        .find(|s| s.name == "Billing::Invoice")
        .ok_or("missing invoice class")?;
    assert_eq!(
        invoice_sym.end_line, 26,
        "class end_line must not be truncated by class << self or default-arg methods: {invoice_sym:?}"
    );

    let php_src = "\
<?php
namespace App\\Billing;

interface Payable {
    public function amount(): int;
}

trait Auditable {
    protected function audit(): void {
    }
}

enum Status {
    case Open;
}

final class Invoice implements Payable {
    public function amount(): int {
        return 42;
    }
}

function helper_fn(): void {
}
";
    let php_syms = extract_symbols("src/Invoice.php", php_src);
    let php_names: Vec<(&str, &str)> = php_syms
        .iter()
        .map(|s| (s.kind.as_str(), s.name.as_str()))
        .collect();
    assert!(
        php_names.contains(&("namespace", "App\\Billing")),
        "{php_names:?}"
    );
    assert!(
        php_names.contains(&("interface", "Payable")),
        "{php_names:?}"
    );
    assert!(php_names.contains(&("trait", "Auditable")), "{php_names:?}");
    assert!(php_names.contains(&("enum", "Status")), "{php_names:?}");
    assert!(php_names.contains(&("class", "Invoice")), "{php_names:?}");
    assert!(
        php_names.contains(&("method", "Invoice.amount")),
        "{php_names:?}"
    );
    assert!(php_names.contains(&("fn", "helper_fn")), "{php_names:?}");
    Ok(())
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

    // 2. Suggest advisor against synthetic doctor report JSON.
    let synthetic_doctor = json!({
        "toolLoading": { "acpEagerRisk": true, "mismatch": false },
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
    assert!(ids.contains(&"compact-rules-profile"), "{ids:?}");
    assert!(ids.contains(&"enable-spill-cache"), "{ids:?}");

    // 3. CLI `benchmark suggest` on an empty temp transcript dir exits 0 cleanly.
    let tmp = TempDir::new()?;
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
    Ok(())
}

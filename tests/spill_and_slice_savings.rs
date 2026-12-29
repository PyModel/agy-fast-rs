//! Regression tests for:
//! - P0-1: `batch_search` adaptive multi-query fit without unnecessary spill churn.
//! - P0-1: `quick_outline` skeleton import collapsing without losing exports or symbols.
//! - P1-5 (S5): `read_slices` ranged `raw_bytes` cap at Antigravity's 46,080 B single-read limit
//!   while preserving full-file credit for `quick_outline` and symbol discovery.

#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use agy_fast::outliners::extract_skeleton;
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::tools::read_slices::{run_quick_outline, run_read_slices};
use agy_fast::utils::telemetry::{
    CallStats, TelemetrySurface, build_event, scope_call_stats, with_sync_call_stats,
};
use agy_fast::utils::workspace_cache::clear_workspace_caches;
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const MAX_REPLY_BYTES: usize = 9_600;
const NATIVE_SINGLE_READ_MAX_BYTES: u64 = 46_080;

fn obj(value: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match value {
        Value::Object(map) => Ok(map),
        _ => Err("expected JSON object".into()),
    }
}

#[tokio::test]
async fn batch_search_six_mixed_queries_stay_inline_without_spill() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src"))?;

    for idx in 0..4usize {
        let mut src = String::new();
        for n in 0..35usize {
            let _ = writeln!(
                src,
                "pub fn handler_{idx}_{n}(ctx: &Context) -> usize {{ let x = token_alpha_{idx}(ctx, \"payload_{n}_{}\"); x + {n} }}",
                "a".repeat(55)
            );
        }
        fs::write(tmp.path().join(format!("src/text_{idx}.rs")), src)?;
    }

    let mut sym_src = String::from(
        "pub struct BillingLedger { pub cents: i64 }\npub fn BillingLedger_init() -> BillingLedger { BillingLedger { cents: 0 } }\n",
    );
    for n in 0..36usize {
        let _ = writeln!(
            sym_src,
            "fn call_billing_{n}(b: &BillingLedger) -> i64 {{ b.cents + {n} /* billing ledger usage detail {} */ }}",
            "b".repeat(40)
        );
    }
    fs::write(tmp.path().join("src/billing.rs"), sym_src)?;

    for n in 0..10usize {
        fs::write(
            tmp.path().join(format!("src/auth_{n}.rs")),
            format!(
                "/// Verifies signed session token renewal for tenant gateway #{n}.\n\
                 pub fn verify_session_token_renewal_{n}(token: &str, tenant_id: &str) -> bool {{\n\
                     let signature_ok = token.len() > {n} && !tenant_id.is_empty();\n\
                     signature_ok\n\
                 }}\n"
            ),
        )?;
    }

    let args = obj(json!({
        "cwd": tmp.path(),
        "queries": [
            { "type": "text", "pattern": "token_alpha_0" },
            { "type": "text", "pattern": "token_alpha_1" },
            { "type": "text", "pattern": "token_alpha_2" },
            { "type": "text", "pattern": "token_alpha_3" },
            { "type": "symbol", "pattern": "BillingLedger" },
            { "type": "bm25", "pattern": "verify session token renewal tenant gateway" }
        ]
    }))?;

    let stats = Arc::new(CallStats::default());
    let res = scope_call_stats(Arc::clone(&stats), run_batch_search(&args, tmp.path())).await;
    assert!(!res.is_error, "{}", res.text);
    assert!(
        res.text.len() <= MAX_REPLY_BYTES,
        "reply exceeded 9.6 KB: {} bytes",
        res.text.len()
    );
    assert!(
        !stats.wire_clamped.load(Ordering::Relaxed),
        "6-query mixed batch must fit without wire clamping/spilling:\n{}",
        res.text
    );
    assert!(
        !res.text.contains("Full output saved"),
        "unexpected spill footer:\n{}",
        res.text
    );
    for q in 1..=6 {
        assert!(
            res.text.contains(&format!("## Query {q}")),
            "missing Query {q} header:\n{}",
            res.text
        );
    }
    assert!(res.text.contains("struct BillingLedger"), "{}", res.text);
    assert!(
        res.text.contains("verify_session_token_renewal_"),
        "{}",
        res.text
    );
    Ok(())
}

#[tokio::test]
async fn batch_search_eight_context_queries_stay_inline_without_spill() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src"))?;

    for idx in 0..8usize {
        let mut src = String::new();
        for n in 0..14usize {
            let _ = writeln!(src, "// context before {idx}_{n} {}", "c".repeat(30));
            let _ = writeln!(src, "let before_{idx}_{n} = setup_step({n});");
            let _ = writeln!(
                src,
                "let hit_{idx}_{n} = ctx_marker_{idx}(before_{idx}_{n}, {});",
                n + 1
            );
            let _ = writeln!(src, "let after_{idx}_{n} = finish_step(hit_{idx}_{n});");
            let _ = writeln!(src, "// context after {idx}_{n} {}", "d".repeat(30));
            src.push('\n');
        }
        fs::write(tmp.path().join(format!("src/ctx_{idx}.rs")), src)?;
    }

    let queries: Vec<Value> = (0..8)
        .map(|idx| {
            json!({
                "type": "text",
                "pattern": format!("ctx_marker_{idx}"),
                "contextLines": 2
            })
        })
        .collect();
    let args = obj(json!({ "cwd": tmp.path(), "queries": queries }))?;

    let stats = Arc::new(CallStats::default());
    let res = scope_call_stats(Arc::clone(&stats), run_batch_search(&args, tmp.path())).await;
    assert!(!res.is_error, "{}", res.text);
    assert!(
        res.text.len() <= MAX_REPLY_BYTES,
        "reply exceeded 9.6 KB: {} bytes",
        res.text.len()
    );
    assert!(
        !stats.wire_clamped.load(Ordering::Relaxed),
        "8-query batch with contextLines=2 must fit without wire clamping:\n{}",
        res.text
    );
    assert!(
        !res.text.contains("omitted context lines"),
        "context lines must not be cut:\n{}",
        res.text
    );
    for idx in 0..8 {
        assert!(
            res.text.contains(&format!("## Query {}", idx + 1)),
            "missing Query {}:\n{}",
            idx + 1,
            res.text
        );
        assert!(
            res.text
                .contains(&format!("3: let hit_{idx}_0 = ctx_marker_{idx}")),
            "missing match line for query {idx}:\n{}",
            res.text
        );
        for ctx_line in [
            format!("1- // context before {idx}_0"),
            format!("2- let before_{idx}_0 = setup_step(0);"),
            format!("4- let after_{idx}_0 = finish_step(hit_{idx}_0);"),
            format!("5- // context after {idx}_0"),
        ] {
            assert!(
                res.text.contains(&ctx_line),
                "missing rendered context line `{ctx_line}` for query {idx}:\n{}",
                res.text
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn batch_search_mixed_fixed_and_text_does_not_starve_fixed_section() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src"))?;

    // 5 text queries with 35 verbose matches each (~3.5 KB wanted, ~200 B complete each).
    for idx in 0..5usize {
        let mut src = String::new();
        for n in 0..35usize {
            let _ = writeln!(
                src,
                "let item_{idx}_{n} = verbose_text_{idx}(\"{}\");",
                "v".repeat(65)
            );
        }
        fs::write(tmp.path().join(format!("src/verbose_{idx}.rs")), src)?;
    }
    // Many matching paths for a fuzzy query (Fixed section, ~3.4 KB wanted).
    fs::create_dir_all(tmp.path().join("src/deeply/nested/feature_modules"))?;
    for n in 0..55usize {
        fs::write(
            tmp.path().join(format!(
                "src/deeply/nested/feature_modules/order_pipeline_stage_{n:02}.rs"
            )),
            "pub fn stage() {}\n",
        )?;
    }

    let args = obj(json!({
        "cwd": tmp.path(),
        "queries": [
            { "type": "text", "pattern": "verbose_text_0" },
            { "type": "text", "pattern": "verbose_text_1" },
            { "type": "text", "pattern": "verbose_text_2" },
            { "type": "text", "pattern": "verbose_text_3" },
            { "type": "text", "pattern": "verbose_text_4" },
            { "type": "fuzzy", "pattern": "order_pipeline_stage", "maxResults": 55 }
        ]
    }))?;

    let stats = Arc::new(CallStats::default());
    let res = scope_call_stats(Arc::clone(&stats), run_batch_search(&args, tmp.path())).await;
    assert!(!res.is_error, "{}", res.text);
    assert!(res.text.len() <= MAX_REPLY_BYTES, "{}", res.text.len());
    assert!(
        !stats.wire_clamped.load(Ordering::Relaxed),
        "Fixed fuzzy section that fits alongside complete text answers must not spill:\n{}",
        res.text
    );
    assert!(
        res.text.contains("order_pipeline_stage_54.rs"),
        "Fixed fuzzy section should remain complete:\n{}",
        res.text
    );
    Ok(())
}

#[tokio::test]
async fn batch_search_ten_query_batch_stays_compact_without_spill() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src"))?;

    for idx in 0..6usize {
        let mut src = String::new();
        for n in 0..25usize {
            let _ = writeln!(
                src,
                "pub fn q_{idx}_{n}() {{ call_ten_query_{idx}(\"{}\"); }}",
                "q".repeat(45)
            );
        }
        fs::write(tmp.path().join(format!("src/q_{idx}.rs")), src)?;
    }
    for idx in 0..2usize {
        let mut sym = format!("pub struct SymTarget{idx} {{ pub id: usize }}\n");
        for n in 0..36usize {
            let _ = writeln!(
                sym,
                "fn use_sym_{idx}_{n}(s: &SymTarget{idx}) -> usize {{ s.id + {n} /* symbol detail {} */ }}",
                "s".repeat(45)
            );
        }
        fs::write(tmp.path().join(format!("src/sym_{idx}.rs")), sym)?;
    }
    for idx in 0..10usize {
        fs::write(
            tmp.path().join(format!("src/rank_{idx}.rs")),
            format!(
                "/// Computes invoice settlement ledger delta for batch {idx}.\n\
                 pub fn settle_ledger_delta_{idx}(amount: i64, currency: &str) -> i64 {{ amount * 2 + currency.len() as i64 }}\n"
            ),
        )?;
    }

    let args = obj(json!({
        "cwd": tmp.path(),
        "queries": [
            { "type": "text", "pattern": "call_ten_query_0" },
            { "type": "text", "pattern": "call_ten_query_1" },
            { "type": "text", "pattern": "call_ten_query_2" },
            { "type": "text", "pattern": "call_ten_query_3" },
            { "type": "text", "pattern": "call_ten_query_4" },
            { "type": "text", "pattern": "call_ten_query_5" },
            { "type": "symbol", "pattern": "SymTarget0" },
            { "type": "symbol", "pattern": "SymTarget1" },
            { "type": "bm25", "pattern": "invoice settlement ledger delta" },
            { "type": "glob", "pattern": "src/*.rs" }
        ]
    }))?;

    let stats = Arc::new(CallStats::default());
    let res = scope_call_stats(Arc::clone(&stats), run_batch_search(&args, tmp.path())).await;
    assert!(!res.is_error, "{}", res.text);
    assert!(res.text.len() <= MAX_REPLY_BYTES, "{}", res.text.len());
    assert!(
        !stats.wire_clamped.load(Ordering::Relaxed),
        "10-query batch must fit cleanly under 9.6 KB without spill:\n{}",
        res.text
    );
    for q in 1..=10 {
        assert!(
            res.text.contains(&format!("## Query {q}")),
            "missing Query {q}:\n{}",
            res.text
        );
    }
    Ok(())
}

#[test]
fn skeleton_collapses_verbose_imports_across_languages_and_keeps_symbols() {
    // Rust: private `use` collapsed; `pub use` re-export and all defined symbols preserved.
    let mut rs = String::new();
    for i in 0..15 {
        let _ = writeln!(rs, "use crate::internal::dep_{i}::{{Alpha{i}, Beta{i}}};");
    }
    rs.push_str(
        "pub use crate::api::PublicExport;\n\n\
         pub struct Service {\n    id: usize,\n}\n\n\
         impl Service {\n    pub fn run(&self, n: usize) -> usize {\n        self.id + n\n    }\n}\n",
    );
    let rs_skel = extract_skeleton("src/service.rs", &rs);
    assert!(rs_skel.contains("// imports: 15 lines"), "{rs_skel}");
    assert!(!rs_skel.contains("internal::dep_0"), "{rs_skel}");
    assert!(
        rs_skel.contains("pub use crate::api::PublicExport;"),
        "{rs_skel}"
    );
    assert!(rs_skel.contains("pub struct Service"), "{rs_skel}");
    assert!(
        rs_skel.contains("pub fn run(&self, n: usize) -> usize"),
        "{rs_skel}"
    );

    // TypeScript: single + multi-line imports collapsed; exports preserved.
    let mut ts = String::new();
    for i in 0..10 {
        let _ = writeln!(
            ts,
            "import {{ Helper{i}, Type{i} }} from './internal/module_{i}';"
        );
    }
    ts.push_str(
        "import {\n  MultiA,\n  MultiB,\n} from './multi';\n\n\
         export interface Config {\n  readonly port: number;\n}\n\n\
         export function startServer(cfg: Config): number {\n  return cfg.port;\n}\n",
    );
    let ts_skel = extract_skeleton("src/server.ts", &ts);
    assert!(ts_skel.contains("// imports: 14 lines"), "{ts_skel}");
    assert!(!ts_skel.contains("./internal/module_0"), "{ts_skel}");
    assert!(ts_skel.contains("export interface Config"), "{ts_skel}");
    assert!(
        ts_skel.contains("export function startServer(cfg: Config): number"),
        "{ts_skel}"
    );

    // Python: `# imports:` summary; class and def preserved.
    let mut py = String::new();
    for i in 0..8 {
        let _ = writeln!(py, "from pkg.sub_{i} import helper_{i}");
    }
    py.push_str(
        "from pkg.big import (\n    one,\n    two,\n)\n\n\
         class Runner:\n    def execute(self, count: int) -> int:\n        return count\n",
    );
    let py_skel = extract_skeleton("src/runner.py", &py);
    assert!(py_skel.contains("# imports: 12 lines"), "{py_skel}");
    assert!(!py_skel.contains("pkg.sub_0"), "{py_skel}");
    assert!(py_skel.contains("class Runner:"), "{py_skel}");
    assert!(
        py_skel.contains("def execute(self, count: int) -> int:"),
        "{py_skel}"
    );

    // Go: grouped `import (...)` collapsed; type and func preserved.
    let mut go = String::from("package server\n\nimport (\n");
    for i in 0..10 {
        let _ = writeln!(go, "\t\"example.com/app/internal/pkg{i}\"");
    }
    go.push_str(
        ")\n\ntype Handler struct {\n\tPort int\n}\n\nfunc (h Handler) Serve() int {\n\treturn h.Port\n}\n",
    );
    let go_skel = extract_skeleton("pkg/server.go", &go);
    assert!(go_skel.contains("// imports: 12 lines"), "{go_skel}");
    assert!(!go_skel.contains("internal/pkg0"), "{go_skel}");
    assert!(go_skel.contains("type Handler struct"), "{go_skel}");
    assert!(
        go_skel.contains("func (h Handler) Serve() int"),
        "{go_skel}"
    );
}

#[test]
fn quick_outline_skeleton_import_heavy_batch_fits_without_wire_clamp() -> TestResult {
    clear_workspace_caches();
    let tmp = tempfile::tempdir()?;
    let mut paths = Vec::new();
    for file_idx in 0..8usize {
        let rel = format!("src/mod_{file_idx}.ts");
        let full = tmp.path().join(&rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut src = String::new();
        for imp in 0..20usize {
            let _ = writeln!(
                src,
                "import {{ ServiceDependencyAlpha{imp}, ServiceDependencyBeta{imp}, ServiceConfig{imp} }} from '@acme/platform/services/internal/dependency_module_{imp}';"
            );
        }
        src.push('\n');
        for fn_idx in 0..8usize {
            let _ = writeln!(
                src,
                "export function processOrder_{file_idx}_{fn_idx}(id: string, amount: number): number {{\n  return id.length + amount;\n}}\n"
            );
        }
        fs::write(&full, src)?;
        paths.push(Value::String(rel));
    }

    let args = obj(json!({
        "cwd": tmp.path(),
        "paths": paths,
        "mode": "skeleton"
    }))?;
    let stats = Arc::new(CallStats::default());
    let res = with_sync_call_stats(Some(Arc::clone(&stats)), || {
        run_quick_outline(&args, tmp.path())
    });
    assert!(!res.is_error, "{}", res.text);
    assert!(
        res.text.len() <= MAX_REPLY_BYTES,
        "exceeded 9.6 KB: {}",
        res.text.len()
    );
    assert!(
        !stats.wire_clamped.load(Ordering::Relaxed),
        "8 import-heavy skeleton files should fit without wire clamping once imports collapse:\n{}",
        res.text
    );
    for file_idx in 0..8usize {
        assert!(
            res.text.contains(&format!(
                "processOrder_{file_idx}_7(id: string, amount: number)"
            )),
            "missing exported function from mod_{file_idx}.ts:\n{}",
            res.text
        );
    }
    Ok(())
}

#[test]
fn read_slices_ranged_calls_cap_raw_bytes_while_outline_and_symbols_keep_full_file() -> TestResult {
    clear_workspace_caches();
    let tmp = tempfile::tempdir()?;

    // ~480 KB SQL dump (> 10x Antigravity's 46,080 B single-read cap).
    let mut sql = String::with_capacity(500_000);
    for row in 1..=6_000usize {
        let _ = writeln!(
            sql,
            "INSERT INTO ledger_events (id, payload) VALUES ({row}, 'row_payload_{row:06}_abcdefghijklmno');"
        );
    }
    let sql_len = u64::try_from(sql.len())?;
    assert!(sql_len > NATIVE_SINGLE_READ_MAX_BYTES * 8);
    fs::write(tmp.path().join("dump.sql"), &sql)?;

    // 8 ranged calls on the large SQL file must each cap raw_bytes at 46,080 B.
    let mut total_raw = 0u64;
    for batch in 0..8usize {
        let start = batch * 100 + 1;
        let end = start + 29;
        let args = obj(json!({
            "cwd": tmp.path(),
            "lineRanges": [format!("dump.sql:{start}-{end}")]
        }))?;
        let stats = Arc::new(CallStats::default());
        let res = with_sync_call_stats(Some(Arc::clone(&stats)), || {
            run_read_slices(&args, tmp.path())
        });
        assert!(!res.is_error, "{}", res.text);
        let ev = build_event(
            TelemetrySurface::Mcp,
            "read_slices",
            tmp.path(),
            1_000,
            1,
            64,
            u64::try_from(res.text.len())?,
            &res.text,
            res.is_error,
            &stats,
        );
        assert_eq!(
            ev.raw_bytes, NATIVE_SINGLE_READ_MAX_BYTES,
            "ranged read_slices on large file must cap raw_bytes at 46,080 B (got {}, file={sql_len})",
            ev.raw_bytes
        );
        total_raw += ev.raw_bytes;
    }
    assert_eq!(total_raw, 8 * NATIVE_SINGLE_READ_MAX_BYTES);

    // Multiple ranged slices on the same large file in one call still credit once at 46,080 B.
    let multi_range_args = obj(json!({
        "cwd": tmp.path(),
        "lineRanges": ["dump.sql:1-5", "dump.sql:200-205"]
    }))?;
    let multi_stats = Arc::new(CallStats::default());
    let multi_res = with_sync_call_stats(Some(Arc::clone(&multi_stats)), || {
        run_read_slices(&multi_range_args, tmp.path())
    });
    assert!(!multi_res.is_error, "{}", multi_res.text);
    let multi_ev = build_event(
        TelemetrySurface::Mcp,
        "read_slices",
        tmp.path(),
        1_000,
        2,
        64,
        u64::try_from(multi_res.text.len())?,
        &multi_res.text,
        multi_res.is_error,
        &multi_stats,
    );
    assert_eq!(multi_ev.raw_bytes, NATIVE_SINGLE_READ_MAX_BYTES);

    // Large ~120 KB Rust file: quick_outline (cold + warm) and symbol discovery keep full-file raw_bytes,
    // and mixed slice + symbol / outline + slice credit full-file size exactly once without double counting.
    let mut big_rs = String::with_capacity(130_000);
    big_rs.push_str("pub fn target_entry(x: usize) -> usize {\n    x + 1\n}\n");
    for i in 0..1_200usize {
        let _ = writeln!(
            big_rs,
            "fn padding_helper_{i:04}(v: usize) -> usize {{ /* padding detail {} */ v + {i} }}",
            "p".repeat(32)
        );
    }
    let rs_len = u64::try_from(big_rs.len())?;
    assert!(rs_len > NATIVE_SINGLE_READ_MAX_BYTES * 2);
    fs::write(tmp.path().join("large.rs"), &big_rs)?;

    // Cold and warm quick_outline keep full file raw_bytes.
    for _ in 0..2 {
        let out_args = obj(json!({
            "cwd": tmp.path(),
            "paths": ["large.rs"],
            "mode": "skeleton"
        }))?;
        let out_stats = Arc::new(CallStats::default());
        let out_res = with_sync_call_stats(Some(Arc::clone(&out_stats)), || {
            run_quick_outline(&out_args, tmp.path())
        });
        assert!(!out_res.is_error, "{}", out_res.text);
        assert_eq!(out_stats.raw_bytes.load(Ordering::Relaxed), rs_len);
    }

    // Symbol discovery keeps full file raw_bytes.
    let sym_args = obj(json!({
        "cwd": tmp.path(),
        "symbols": ["large.rs::target_entry"]
    }))?;
    let sym_stats = Arc::new(CallStats::default());
    let sym_res = with_sync_call_stats(Some(Arc::clone(&sym_stats)), || {
        run_read_slices(&sym_args, tmp.path())
    });
    assert!(!sym_res.is_error, "{}", sym_res.text);
    assert_eq!(sym_stats.raw_bytes.load(Ordering::Relaxed), rs_len);

    // Mixed lineRanges + symbols on same file credits exact full-file bytes once (no double counting).
    let mixed_args = obj(json!({
        "cwd": tmp.path(),
        "lineRanges": ["large.rs:1-3"],
        "symbols": ["large.rs::target_entry"]
    }))?;
    let mixed_stats = Arc::new(CallStats::default());
    let mixed_res = with_sync_call_stats(Some(Arc::clone(&mixed_stats)), || {
        run_read_slices(&mixed_args, tmp.path())
    });
    assert!(!mixed_res.is_error, "{}", mixed_res.text);
    assert_eq!(mixed_stats.raw_bytes.load(Ordering::Relaxed), rs_len);

    // Mixed outlines + lineRanges on same file credits exact full-file bytes once.
    let mixed_out_args = obj(json!({
        "cwd": tmp.path(),
        "outlines": ["large.rs"],
        "lineRanges": ["large.rs:1-3"]
    }))?;
    let mixed_out_stats = Arc::new(CallStats::default());
    let mixed_out_res = with_sync_call_stats(Some(Arc::clone(&mixed_out_stats)), || {
        run_read_slices(&mixed_out_args, tmp.path())
    });
    assert!(!mixed_out_res.is_error, "{}", mixed_out_res.text);
    assert_eq!(mixed_out_stats.raw_bytes.load(Ordering::Relaxed), rs_len);

    Ok(())
}

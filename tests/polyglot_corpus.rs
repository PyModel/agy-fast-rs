//! Polyglot corpus regression suite: one fused `batch_search` call must resolve
//! TS/Node, Go, Python and Rust import/sibling/test graphs, and batched text
//! queries must keep deterministic order.

use std::fs;
use std::path::Path;

use agy_fast::tools::batch_search::run_batch_search;
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn write_file(root: &Path, rel: &str, body: &str) -> std::io::Result<()> {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, body)
}

fn object(value: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match value {
        Value::Object(map) => Ok(map),
        _ => Err("expected JSON object".into()),
    }
}

fn seed_polyglot_workspace(root: &Path) -> std::io::Result<()> {
    write_file(
        root,
        "tsconfig.json",
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@core/*":["ts/src/core/*"]}}}"#,
    )?;
    write_file(root, "package.json", r#"{"name":"poly"}"#)?;
    write_file(root, "go.mod", "module acme.example/polyglot\n\ngo 1.24\n")?;
    write_file(root, "pyproject.toml", "[project]\nname = 'poly'\n")?;
    write_file(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/billing\"]\nresolver = \"2\"\n",
    )?;

    write_file(
        root,
        "ts/src/core/money.ts",
        "export interface Money { readonly cents: number; }\nexport const addMoney = (a: Money, b: Money): Money => ({ cents: a.cents + b.cents });\n",
    )?;
    write_file(
        root,
        "ts/src/services/invoice.ts",
        "import { addMoney, type Money } from '@core/money.js';\nexport const computeInvoiceTotal = (a: Money, b: Money): Money => addMoney(a, b);\n",
    )?;
    write_file(
        root,
        "ts/src/services/invoice.test.ts",
        "import { computeInvoiceTotal } from './invoice.js';\nexport const ok = computeInvoiceTotal({ cents: 1 }, { cents: 2 });\n",
    )?;

    write_file(
        root,
        "go/pkg/tax/rate.go",
        "package tax\n\nfunc RateFor(region string) float64 { return 0.08 }\n",
    )?;
    write_file(
        root,
        "go/pkg/ledger/entry.go",
        "package ledger\n\nimport \"acme.example/polyglot/go/pkg/tax\"\n\ntype Entry struct { Amount float64 }\n\nfunc (e Entry) WithTax() float64 { return e.Amount * (1 + tax.RateFor(\"US\")) }\n",
    )?;
    write_file(
        root,
        "go/pkg/ledger/helper.go",
        "package ledger\n\nfunc FormatEntry(e Entry) float64 { return e.Amount }\n",
    )?;
    write_file(
        root,
        "go/pkg/ledger/entry_test.go",
        "package ledger\n\nfunc TestEntry() { _ = Entry{Amount: 10}.WithTax() }\n",
    )?;

    write_file(
        root,
        "src/billing/__init__.py",
        "from .pricing import calc_price\n",
    )?;
    write_file(
        root,
        "src/billing/pricing.py",
        "def calc_price(base: float, qty: int) -> float:\n    return base * qty\n",
    )?;
    write_file(
        root,
        "src/billing/checkout.py",
        "from billing.pricing import calc_price\n\ndef run_checkout(base: float, qty: int) -> float:\n    return calc_price(base, qty)\n",
    )?;
    write_file(
        root,
        "tests/checkout_test.py",
        "from billing.checkout import run_checkout\n\ndef test_checkout():\n    assert run_checkout(10.0, 2) == 20.0\n",
    )?;

    write_file(
        root,
        "crates/billing/Cargo.toml",
        "[package]\nname = \"billing\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )?;
    write_file(
        root,
        "crates/billing/src/tax.rs",
        "pub fn tax_cents(cents: i64) -> i64 { cents / 10 }\n",
    )?;
    write_file(
        root,
        "crates/billing/src/engine.rs",
        "use crate::tax::tax_cents;\n\npub fn total_cents<T: Into<i64>>(amount: T) -> i64 {\n    let base = amount.into();\n    base + tax_cents(base)\n}\n",
    )?;
    write_file(
        root,
        "crates/billing/src/lib.rs",
        "pub mod engine;\npub mod tax;\n",
    )?;
    write_file(
        root,
        "crates/billing/tests/engine_integration.rs",
        "#[test]\nfn engine_ok() { assert_eq!(billing::engine::total_cents(100), 110); }\n",
    )?;
    Ok(())
}

#[tokio::test]
async fn related_resolves_imports_siblings_and_tests_across_four_languages() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("ws");
    seed_polyglot_workspace(&root)?;
    let cwd = root.to_string_lossy().into_owned();

    let args = object(json!({
        "cwd": cwd,
        "queries": [
            {"type": "related", "pattern": "ts/src/services/invoice.ts"},
            {"type": "related", "pattern": "go/pkg/ledger/entry.go"},
            {"type": "related", "pattern": "src/billing/checkout.py"},
            {"type": "related", "pattern": "crates/billing/src/engine.rs"}
        ]
    }))?;
    let res = run_batch_search(&args, Path::new(".")).await;
    assert!(!res.is_error, "batch_search failed: {}", res.text);

    for needle in [
        "money.ts",
        "invoice.test.ts",
        "rate.go",
        "helper.go",
        "entry_test.go",
        "pricing.py",
        "checkout_test.py",
        "tax.rs",
        "engine_integration.rs",
    ] {
        assert!(
            res.text.contains(needle),
            "related output missing '{needle}':\n{}",
            res.text
        );
    }
    Ok(())
}

#[tokio::test]
async fn batched_text_queries_keep_deterministic_order() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("ws");
    fs::create_dir_all(root.join("src"))?;
    for idx in 0..8usize {
        fs::write(
            root.join(format!("src/mod_{idx}.ts")),
            format!("export const token_{idx} = 'unique_token_{idx}';\n"),
        )?;
    }
    let cwd = root.to_string_lossy().into_owned();
    let queries: Vec<Value> = (0..8)
        .map(|idx| json!({"type": "text", "pattern": format!("unique_token_{idx}"), "path": "src"}))
        .collect();
    let args = object(json!({"cwd": cwd, "queries": queries, "maxChars": 8800}))?;
    let res = run_batch_search(&args, Path::new(".")).await;
    assert!(!res.is_error, "batch_search failed: {}", res.text);

    let mut last = 0usize;
    for idx in 0..8usize {
        let header = format!("## Query {}", idx + 1);
        let Some(pos) = res.text.find(&header) else {
            return Err(format!("missing {header} in order:\n{}", res.text).into());
        };
        assert!(
            pos >= last,
            "query headers out of order at {header}:\n{}",
            res.text
        );
        last = pos;
        assert!(
            res.text.contains(&format!("mod_{idx}.ts")),
            "query {} did not return mod_{idx}.ts:\n{}",
            idx + 1,
            res.text
        );
    }
    Ok(())
}

#[tokio::test]
async fn fused_batch_search_matches_individual_query_oracle() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("ws");
    seed_polyglot_workspace(&root)?;
    let cwd = root.to_string_lossy().into_owned();

    let queries = vec![
        json!({"type": "text", "pattern": "computeInvoiceTotal"}),
        json!({"type": "text", "pattern": "calc_price", "outputMode": "files_with_matches"}),
        json!({"type": "text", "pattern": "tax", "outputMode": "count"}),
        json!({"type": "regex", "pattern": "pub fn [a-z_]+"}),
        json!({"type": "symbol", "pattern": "Entry"}),
        json!({"type": "text", "pattern": "computeInvoiceTotal", "glob": "!*.test.ts"}),
    ];

    let fused_args = object(json!({"cwd": cwd, "queries": queries, "maxChars": 8800}))?;
    let fused_res = run_batch_search(&fused_args, Path::new(".")).await;
    assert!(
        !fused_res.is_error,
        "fused search failed: {}",
        fused_res.text
    );

    for (idx, q) in queries.iter().enumerate() {
        let solo_args = object(json!({"cwd": cwd, "queries": [q], "maxChars": 8800}))?;
        let solo_res = run_batch_search(&solo_args, Path::new(".")).await;
        assert!(
            !solo_res.is_error,
            "solo query {} failed: {}",
            idx + 1,
            solo_res.text
        );
        let solo_body = solo_res.text.split_once('\n').map_or("", |(_, rest)| rest);
        let expected_hdr = format!("## Query {} ", idx + 1);
        assert!(
            fused_res.text.contains(&expected_hdr),
            "missing header {expected_hdr}"
        );
        assert!(
            fused_res.text.contains(solo_body),
            "fused output diverged from solo query {}:\n--- solo ---\n{solo_body}\n--- fused ---\n{}",
            idx + 1,
            fused_res.text
        );
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn related_resolves_imports_for_in_workspace_symlink() -> TestResult {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("ws");
    seed_polyglot_workspace(&root)?;
    let link = root.join("ts/src/services/invoice_link.ts");
    symlink(root.join("ts/src/services/invoice.ts"), &link)?;
    // Also exercise a symlinked workspace root (mirrors macOS `/var -> /private/var`).
    let ws_link = tmp.path().join("ws_link");
    symlink(&root, &ws_link)?;
    let cwd = ws_link.to_string_lossy().into_owned();

    let args = object(json!({
        "cwd": cwd,
        "queries": [{"type": "related", "pattern": "ts/src/services/invoice_link.ts"}]
    }))?;
    let res = run_batch_search(&args, Path::new(".")).await;
    assert!(!res.is_error, "related on symlink failed: {}", res.text);
    assert!(
        res.text.contains("money.ts"),
        "expected symlinked target to resolve @core/money.ts:\n{}",
        res.text
    );
    Ok(())
}

#[tokio::test]
async fn negated_glob_matches_consistently_on_file_and_dir_targets() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("ws");
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join("src/a.ts"), "export const a = 1;\n")?;
    fs::write(root.join("src/b.ts"), "export const b = 2;\n")?;
    let cwd = root.to_string_lossy().into_owned();

    let args = object(json!({
        "cwd": cwd,
        "queries": [
            {"type": "glob", "path": "src/a.ts", "pattern": "!a.ts"},
            {"type": "glob", "path": "src", "pattern": "!a.ts"},
            {"type": "glob", "path": "src/b.ts", "pattern": "!{private/a.ts,b.ts}"}
        ]
    }))?;
    let res = run_batch_search(&args, Path::new(".")).await;
    assert!(!res.is_error, "negated glob failed: {}", res.text);
    assert!(
        res.text.contains("(no files matched)"),
        "single file a.ts should be excluded: {}",
        res.text
    );
    assert!(
        res.text.contains("src/b.ts"),
        "dir walk and slash-containing pattern should keep src/b.ts: {}",
        res.text
    );
    Ok(())
}

#[tokio::test]
async fn non_multiline_fast_path_and_line_iterator_match_decoded_lines() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("ws");
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join("src/lines.txt"), "a\nb\n")?;
    fs::write(root.join("src/crlf.txt"), "x\r\n")?;
    let cwd = root.to_string_lossy().into_owned();

    let args = object(json!({
        "cwd": cwd,
        "queries": [
            {"type": "text", "pattern": "a\nb", "outputMode": "files_with_matches"},
            {"type": "text", "pattern": "a\nb", "outputMode": "count"},
            {"type": "regex", "pattern": "^$", "path": "src/crlf.txt", "outputMode": "count"}
        ]
    }))?;
    let res = run_batch_search(&args, Path::new(".")).await;
    assert!(!res.is_error, "line parity query failed: {}", res.text);
    assert!(
        !res.text.contains("lines.txt") && !res.text.contains("crlf.txt: 1"),
        "non-multiline newline literal or trailing CRLF matched unexpectedly:\n{}",
        res.text
    );
    Ok(())
}

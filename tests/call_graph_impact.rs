use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;

use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use agy_fast::utils::workspace_cache::clear_workspace_caches;
use serde_json::{Map, Value, json};

fn json_obj(val: Value) -> Result<Map<String, Value>, String> {
    match val {
        Value::Object(map) => Ok(map),
        _ => Err("expected JSON object".to_owned()),
    }
}

fn isolated_cli_command(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"));
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env_remove("GEMINI_HOME")
        .env_remove("AGY_FAST_CACHE_DIR")
        .env_remove("AGY_FAST_INDEX_DISK_CACHE");
    cmd
}

fn run_git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new("git").args(args).current_dir(dir).output()?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

#[tokio::test]
async fn impact_finds_direct_transitive_callers_callees_tests_and_ignores_comments()
-> Result<(), Box<dyn std::error::Error>> {
    clear_workspace_caches();
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("tests"))?;

    fs::write(
        root.join("src/tax.rs"),
        "pub struct TaxRate {\n    pub bps: u32,\n}\n\npub fn compute_tax(amount: u64, rate: &TaxRate) -> u64 {\n    round_cents(amount * u64::from(rate.bps))\n}\n\nfn round_cents(raw: u64) -> u64 {\n    raw / 10_000\n}\n",
    )?;
    fs::write(
        root.join("src/checkout.rs"),
        "use crate::tax::{TaxRate, compute_tax};\n\npub fn calc_total(amount: u64, rate: &TaxRate) -> u64 {\n    amount + compute_tax(amount, rate)\n}\n\npub fn place_order(amount: u64, rate: &TaxRate) -> u64 {\n    calc_total(amount, rate)\n}\n\npub fn comment_only() -> &'static str {\n    // compute_tax should not create a phantom edge in comments\n    \"compute_tax inside string literal\"\n}\n",
    )?;
    fs::write(
        root.join("tests/tax_test.rs"),
        "use crate::checkout::place_order;\nuse crate::tax::{TaxRate, compute_tax};\n\nfn test_compute_tax_direct() {\n    let r = TaxRate { bps: 500 };\n    let _ = compute_tax(100, &r);\n}\n\nfn test_place_order_indirect() {\n    let r = TaxRate { bps: 500 };\n    let _ = place_order(100, &r);\n}\n",
    )?;

    let args = json_obj(json!({
        "queries": [
            { "type": "impact", "pattern": "compute_tax" }
        ]
    }))?;
    let res = run_batch_search(&args, root).await;
    assert!(!res.is_error, "unexpected error: {}", res.text);
    assert!(
        res.text
            .contains("impact: compute_tax (function) src/tax.rs:5-7 public"),
        "{}",
        res.text
    );
    assert!(
        res.text
            .contains("calc_total (function) src/checkout.rs:3 d=1"),
        "{}",
        res.text
    );
    assert!(
        res.text
            .contains("place_order (function) src/checkout.rs:7 d=2"),
        "{}",
        res.text
    );
    assert!(
        res.text.contains("round_cents (function) src/tax.rs:9 d=1"),
        "{}",
        res.text
    );
    assert!(res.text.contains("tests/tax_test.rs"), "{}", res.text);
    assert!(res.text.contains("test_compute_tax_direct"), "{}", res.text);
    assert!(
        res.text.contains("test_place_order_indirect"),
        "{}",
        res.text
    );
    assert!(
        res.text.contains("type_declaration src/tax.rs:1 TaxRate"),
        "{}",
        res.text
    );
    assert!(
        !res.text.contains("comment_only"),
        "comment/string mention must not create phantom caller:\n{}",
        res.text
    );
    Ok(())
}

#[tokio::test]
async fn impact_supports_polyglot_ts_python_go_and_typo_suggestions()
-> Result<(), Box<dyn std::error::Error>> {
    clear_workspace_caches();
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir_all(root.join("web"))?;
    fs::create_dir_all(root.join("py"))?;
    fs::create_dir_all(root.join("go"))?;

    fs::write(
        root.join("web/auth.ts"),
        "export function verifyJwtToken(raw: string): boolean {\n  return raw.length > 0;\n}\nexport function guardRequest(raw: string): boolean {\n  return verifyJwtToken(raw);\n}\n",
    )?;
    fs::write(
        root.join("py/billing.py"),
        "def charge_invoice(amount):\n    return amount * 100\n\ndef settle_account(amount):\n    return charge_invoice(amount)\n",
    )?;
    fs::write(
        root.join("go/cache.go"),
        "package cache\n\nfunc EvictStale() int {\n\treturn 1\n}\n\nfunc SweepAll() int {\n\treturn EvictStale()\n}\n",
    )?;

    let args = json_obj(json!({
        "queries": [
            { "type": "impact", "pattern": "web/auth.ts::verifyJwtToken" },
            { "type": "impact", "pattern": "charge_invoice", "path": "py/billing.py" },
            { "type": "impact", "pattern": "EvictStale" },
            { "type": "impact", "pattern": "verifyJwtTokn" }
        ]
    }))?;
    let res = run_batch_search(&args, root).await;
    assert!(!res.is_error, "{}", res.text);
    assert!(
        res.text
            .contains("guardRequest (function) web/auth.ts:4 d=1"),
        "{}",
        res.text
    );
    assert!(
        res.text
            .contains("settle_account (function) py/billing.py:4 d=1"),
        "{}",
        res.text
    );
    assert!(
        res.text.contains("SweepAll (function) go/cache.go:7 d=1"),
        "{}",
        res.text
    );
    assert!(
        res.text.contains("Did you mean: `verifyJwtToken`"),
        "expected typo suggestion:\n{}",
        res.text
    );
    Ok(())
}

#[tokio::test]
async fn impact_changed_and_staged_map_git_hunks_to_symbols_and_tests()
-> Result<(), Box<dyn std::error::Error>> {
    clear_workspace_caches();
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("tests"))?;

    fs::write(
        root.join("src/lib.rs"),
        "pub fn greet(name: &str) -> String {\n    format!(\"hi {name}\")\n}\n\npub fn untouched() -> i32 {\n    42\n}\n",
    )?;
    fs::write(
        root.join("tests/greet_test.rs"),
        "fn test_greet_output() {\n    let _ = greet(\"world\");\n}\n",
    )?;

    run_git(root, &["init", "--quiet"])?;
    run_git(root, &["add", "--", "src/lib.rs", "tests/greet_test.rs"])?;
    run_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "baseline",
        ],
    )?;

    // Unstaged modification inside `greet`, plus top-of-file comment insertions shifting `untouched`
    // down by 12 lines — `untouched` must NOT be falsely flagged via pre-edit `-old` coordinates.
    let mut shifted = String::new();
    for i in 0..12 {
        let _ = writeln!(shifted, "// header line {i}");
    }
    shifted.push_str(
        "pub fn greet(name: &str) -> String {\n    format!(\"hello {name}!\")\n}\n\npub fn untouched() -> i32 {\n    42\n}\n",
    );
    fs::write(root.join("src/lib.rs"), &shifted)?;

    // Also scope with subdirectory `path: "src"` — sibling callers in `tests/` must still appear!
    let unstaged_args = json_obj(json!({
        "queries": [
            { "type": "impact", "pattern": "@changed", "path": "src" }
        ]
    }))?;
    let unstaged = run_batch_search(&unstaged_args, root).await;
    assert!(!unstaged.is_error, "{}", unstaged.text);
    assert!(
        unstaged.text.contains("changed files (1, unstaged):"),
        "{}",
        unstaged.text
    );
    assert!(
        unstaged.text.contains("greet (function) src/lib.rs:13-15"),
        "{}",
        unstaged.text
    );
    assert!(
        !unstaged.text.contains("untouched (function)"),
        "shifted untouched symbol must not be falsely flagged:\n{}",
        unstaged.text
    );
    assert!(
        unstaged.text.contains("tests/greet_test.rs"),
        "subdirectory path scope must keep sibling callers in tests/:\n{}",
        unstaged.text
    );

    // Stage the modification and query `@staged`.
    run_git(root, &["add", "--", "src/lib.rs"])?;
    let staged_args = json_obj(json!({
        "queries": [
            { "type": "impact", "pattern": "@staged" }
        ]
    }))?;
    let staged = run_batch_search(&staged_args, root).await;
    assert!(!staged.is_error, "{}", staged.text);
    assert!(
        staged.text.contains("changed files (1, staged):"),
        "{}",
        staged.text
    );
    assert!(
        staged.text.contains("greet (function) src/lib.rs:13-15"),
        "{}",
        staged.text
    );
    assert!(
        staged.text.contains("tests/greet_test.rs"),
        "{}",
        staged.text
    );
    Ok(())
}

#[tokio::test]
async fn impact_respects_gitignore_and_preserves_cross_dir_callers_and_new_calls()
-> Result<(), Box<dyn std::error::Error>> {
    clear_workspace_caches();
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("tests"))?;
    fs::create_dir_all(root.join("ignored_build"))?;

    run_git(root, &["init", "--quiet"])?;
    fs::write(root.join(".gitignore"), "ignored_build/\n")?;
    fs::write(
        root.join("src/widget.rs"),
        "pub struct Widget;\nimpl Widget {\n    pub fn new() -> Self { Self }\n}\n",
    )?;
    fs::write(
        root.join("tests/widget_test.rs"),
        "fn test_make_widget() {\n    let _ = Widget::new();\n}\n",
    )?;
    fs::write(
        root.join("ignored_build/generated.rs"),
        "pub fn phantom_ignored_caller() {\n    let _ = Widget::new();\n}\n",
    )?;

    let args = json_obj(json!({
        "queries": [
            { "type": "impact", "pattern": "new", "path": "src" }
        ]
    }))?;
    let res = run_batch_search(&args, root).await;
    assert!(!res.is_error, "{}", res.text);
    assert!(
        res.text.contains("test_make_widget"),
        "Widget::new caller in tests/ must be found even with path='src':\n{}",
        res.text
    );
    assert!(
        !res.text.contains("phantom_ignored_caller"),
        "gitignored file must be excluded from call graph:\n{}",
        res.text
    );
    Ok(())
}

#[tokio::test]
async fn apply_edits_enriches_api_impact_with_tests_only_when_clean_and_invalidates_after_write()
-> Result<(), Box<dyn std::error::Error>> {
    clear_workspace_caches();
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("tests"))?;

    fs::write(
        root.join("src/api.rs"),
        "pub fn validate_key(k: &str) -> bool {\n    !k.is_empty()\n}\n",
    )?;
    fs::write(
        root.join("src/handler.rs"),
        "use crate::api::validate_key;\n\npub fn handle_req(k: &str) -> bool {\n    validate_key(k)\n}\n",
    )?;
    fs::write(
        root.join("tests/handler_test.rs"),
        "fn test_handle_req_flow() {\n    let _ = handle_req(\"abc\");\n}\n",
    )?;

    // Cold graph: dry-run signature change keeps generic fallback and does NOT warm the graph.
    let edit_cold = json_obj(json!({
        "dryRun": true,
        "edits": [{
            "path": "src/api.rs",
            "hunks": [{
                "target": "pub fn validate_key(k: &str) -> bool {",
                "replacement": "pub fn validate_key(k: &str, strict: bool) -> bool {"
            }]
        }]
    }))?;
    let cold_res = run_apply_edits(&edit_cold, root).await;
    assert!(!cold_res.is_error, "{}", cold_res.text);
    assert!(
        cold_res.text.contains("[api-impact] check callers"),
        "cold cache must keep generic hint:\n{}",
        cold_res.text
    );

    // Warm the graph via `impact`.
    let warm_args = json_obj(json!({
        "queries": [{ "type": "impact", "pattern": "validate_key" }]
    }))?;
    let warm_res = run_batch_search(&warm_args, root).await;
    assert!(!warm_res.is_error, "{}", warm_res.text);

    // Now a real write altering the public signature surfaces concrete caller + transitive test count.
    let edit_warm = json_obj(json!({
        "edits": [{
            "path": "src/api.rs",
            "hunks": [{
                "target": "pub fn validate_key(k: &str) -> bool {\n    !k.is_empty()\n}",
                "replacement": "pub fn validate_key_v2(k: &str) -> bool {\n    !k.is_empty()\n}"
            }]
        }]
    }))?;
    let warm_edit_res = run_apply_edits(&edit_warm, root).await;
    assert!(!warm_edit_res.is_error, "{}", warm_edit_res.text);
    assert!(
        warm_edit_res
            .text
            .contains("[api-impact] 1 caller(s), 1 linked test(s): src/handler.rs (run impact)"),
        "warm graph must enrich api-impact hint with transitive linked tests:\n{}",
        warm_edit_res.text
    );

    // A second immediate edit before graph refresh must NOT serve stale pre-edit callers.
    let edit_stale = json_obj(json!({
        "dryRun": true,
        "edits": [{
            "path": "src/api.rs",
            "hunks": [{
                "target": "pub fn validate_key_v2(k: &str) -> bool {",
                "replacement": "pub fn validate_key_v3(k: &str) -> bool {"
            }]
        }]
    }))?;
    let stale_res = run_apply_edits(&edit_stale, root).await;
    assert!(!stale_res.is_error, "{}", stale_res.text);
    assert!(
        stale_res.text.contains("[api-impact] check callers"),
        "dirty graph must fall back to generic hint rather than serving stale callers:\n{}",
        stale_res.text
    );

    // Subsequent impact query sees the renamed symbol after invalidation.
    let after_args = json_obj(json!({
        "queries": [{ "type": "impact", "pattern": "validate_key_v2" }]
    }))?;
    let after_res = run_batch_search(&after_args, root).await;
    assert!(!after_res.is_error, "{}", after_res.text);
    assert!(
        after_res
            .text
            .contains("impact: validate_key_v2 (function) src/api.rs:1-3 public"),
        "{}",
        after_res.text
    );
    Ok(())
}

#[test]
fn cli_impact_flag_runs_end_to_end() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("src/core.rs"),
        "pub fn format_badge(n: u32) -> String {\n    n.to_string()\n}\n\npub fn render_card(n: u32) -> String {\n    format_badge(n)\n}\n",
    )?;

    let out = isolated_cli_command(home.path())
        .args([
            "--cli",
            "search",
            "--cwd",
            &root.display().to_string(),
            "--impact",
            "format_badge",
        ])
        .output_busy_retry()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}\nstdout: {stdout}");
    assert!(stdout.contains("impact: format_badge"), "{stdout}");
    assert!(
        stdout.contains("render_card (function) src/core.rs:5 d=1"),
        "{stdout}"
    );
    Ok(())
}

#[tokio::test]
async fn staged_impact_uses_index_for_targets_and_callers() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    run_git(root, &["init", "--quiet"])?;
    fs::write(root.join("lib.rs"), "pub fn greet() -> u32 {\n    1\n}\n")?;
    fs::write(root.join("caller.rs"), "fn staged_caller() { greet(); }\n")?;
    run_git(root, &["add", "--", "lib.rs", "caller.rs"])?;
    run_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "base",
        ],
    )?;
    fs::write(root.join("lib.rs"), "pub fn greet() -> u32 {\n    2\n}\n")?;
    run_git(root, &["add", "--", "lib.rs"])?;
    fs::write(
        root.join("lib.rs"),
        "pub fn other() -> u32 {\n    3\n}\npub fn greet() -> u32 {\n    2\n}\n",
    )?;
    fs::remove_file(root.join("caller.rs"))?;
    fs::write(root.join("new.rs"), "fn unstaged_caller() { greet(); }\n")?;
    let args = json_obj(json!({"queries":[{"type":"impact", "pattern":"@staged"}]}))?;
    let res = run_batch_search(&args, root).await;
    assert!(
        res.text.contains("greet (function) lib.rs:1-3"),
        "{}",
        res.text
    );
    assert!(
        res.text.contains("staged_caller (function) caller.rs:1"),
        "{}",
        res.text
    );
    assert!(
        !res.text.contains("unstaged_caller") && !res.text.contains("other (function)"),
        "{}",
        res.text
    );
    Ok(())
}

#[tokio::test]
async fn impact_finds_rust_go_despite_keyword_in_another_language()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::write(root.join("lib.rs"), "pub fn go() {}\nfn run() { go(); }\n")?;
    let args = json_obj(json!({"queries":[{"type":"impact", "pattern":"go"}]}))?;
    let res = run_batch_search(&args, root).await;
    assert!(
        res.text.contains("run (function) lib.rs:2 d=1"),
        "{}",
        res.text
    );
    Ok(())
}

#[tokio::test]
async fn impact_warns_about_unindexed_callers_even_on_warm_queries()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::write(root.join("lib.rs"), "pub fn leaf() {}\n")?;
    let query = json_obj(json!({"queries":[{"type":"impact", "pattern":"leaf"}]}))?;
    let warm = run_batch_search(&query, root).await;
    assert!(
        warm.text.contains("impact: leaf") && !warm.text.contains("incomplete"),
        "{}",
        warm.text
    );
    fs::write(
        root.join("oversize.rs"),
        format!("fn caller() {{ leaf(); }}\n{}", " ".repeat(2 * 1024 * 1024)),
    )?;
    for _ in 0..2 {
        let res = run_batch_search(&query, root).await;
        assert!(res.text.contains("call graph incomplete"), "{}", res.text);
    }
    Ok(())
}

#[tokio::test]
async fn staged_impact_preserves_duplicate_blobs_and_subdirectory_scope()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let subdir = root.join("nested");
    fs::create_dir(&subdir)?;
    run_git(root, &["init", "--quiet"])?;
    let caller = "fn same_caller() {\n    greet();\n}  ";
    fs::write(subdir.join("a.rs"), caller)?;
    fs::write(subdir.join("b différent.rs"), caller)?;
    fs::write(subdir.join("café.rs"), "\n\npub fn greet() {\n}\n")?;
    fs::write(
        root.join("outside.rs"),
        "fn outside_caller() { greet(); }\n",
    )?;
    run_git(root, &["add", "--", "nested", "outside.rs"])?;
    fs::remove_file(subdir.join("a.rs"))?;
    fs::remove_file(subdir.join("b différent.rs"))?;
    let args =
        json_obj(json!({"queries":[{"type":"impact", "pattern":"@staged", "path":"café.rs"}]}))?;
    let res = run_batch_search(&args, &subdir).await;
    assert!(
        res.text.contains("greet (function) café.rs:3-4"),
        "{}",
        res.text
    );
    assert!(
        res.text.contains("same_caller (function) a.rs:1"),
        "{}",
        res.text
    );
    assert!(
        res.text.contains("same_caller (function) b différent.rs:1"),
        "{}",
        res.text
    );
    assert!(
        !res.text.contains("outside") && !res.text.contains("nested/"),
        "{}",
        res.text
    );
    Ok(())
}

#[tokio::test]
async fn impact_keywords_only_apply_to_their_source_language()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::write(
        root.join("lib.rs"),
        "pub fn default() {}\npub fn from() {}\nfn rust_caller() { default(); from(); }\n",
    )?;
    fs::write(
        root.join("code.py"),
        "def switch():\n    pass\ndef python_caller():\n    switch()\n",
    )?;
    fs::write(
        root.join("web.js"),
        "function match() {}\nfunction js_caller() { match(); }\n",
    )?;
    for (target, caller) in [
        ("default", "rust_caller"),
        ("from", "rust_caller"),
        ("switch", "python_caller"),
        ("match", "js_caller"),
    ] {
        let query = json_obj(json!({"queries":[{"type":"impact", "pattern":target}]}))?;
        let res = run_batch_search(&query, root).await;
        assert!(
            res.text.contains(&format!("{caller} (function)")),
            "{}",
            res.text
        );
    }
    Ok(())
}

#[tokio::test]
async fn staged_impact_isolates_non_utf8_blobs() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    run_git(root, &["init", "--quiet"])?;
    fs::write(
        root.join("before.rs"),
        "fn before() { greet(); } // \u{fffd}\n",
    )?;
    fs::write(root.join("legacy.rs"), b"// \xff\n")?;
    fs::write(root.join("target.rs"), "pub fn greet() {}\n")?;
    run_git(root, &["add", "--", "before.rs", "legacy.rs", "target.rs"])?;
    let query =
        json_obj(json!({"queries":[{"type":"impact","pattern":"@staged","path":"target.rs"}]}))?;
    let res = run_batch_search(&query, root).await;
    assert!(
        res.text.contains("greet (function) target.rs:1-1"),
        "{}",
        res.text
    );
    assert!(
        res.text.contains("before (function) before.rs:1"),
        "{}",
        res.text
    );
    assert!(res.text.contains("call graph incomplete"), "{}", res.text);
    Ok(())
}

#[tokio::test]
async fn staged_impact_scopes_missing_working_files_and_directories()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let workspace = tmp.path().join("workspace");
    fs::create_dir(&workspace)?;
    let root = workspace.as_path();
    run_git(root, &["init", "--quiet"])?;
    fs::create_dir_all(root.join("nested/src"))?;
    fs::write(root.join("lib.rs"), "pub fn greet() {}\n")?;
    fs::write(root.join("nested/src/tools.rs"), "pub fn winner() {}\n")?;
    fs::write(
        root.join("caller.rs"),
        "fn caller() { greet(); winner(); }\n",
    )?;
    run_git(root, &["add", "--", "."])?;
    fs::remove_file(root.join("lib.rs"))?;
    fs::remove_file(root.join("nested/src/tools.rs"))?;
    fs::remove_dir(root.join("nested/src"))?;
    fs::remove_dir(root.join("nested"))?;
    for (scope, target) in [
        ("lib.rs", "greet (function) lib.rs:1-1"),
        (
            "nested/src/tools.rs",
            "winner (function) nested/src/tools.rs:1-1",
        ),
        ("nested/src", "winner (function) nested/src/tools.rs:1-1"),
    ] {
        let query =
            json_obj(json!({"queries":[{"type":"impact", "pattern":"@staged", "path":scope}]}))?;
        let res = run_batch_search(&query, root).await;
        assert!(
            res.text.contains("changed files (1, staged)") && res.text.contains(target),
            "{}",
            res.text
        );
        assert!(
            res.text.contains("caller (function) caller.rs:1"),
            "{}",
            res.text
        );
    }
    for path in ["not-in-index.rs", "../missing-workspace/not-in-index.rs"] {
        let query =
            json_obj(json!({"queries":[{"type":"impact", "pattern":"@staged", "path":path}]}))?;
        let res = run_batch_search(&query, root).await;
        assert!(res.text.contains("Path does not exist"), "{}", res.text);
    }
    Ok(())
}

#[tokio::test]
async fn impact_scopes_staged_and_unstaged_deletions() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    run_git(root, &["init", "--quiet"])?;
    fs::write(root.join("deleted.rs"), "pub fn gone() {}\n")?;
    run_git(root, &["add", "--", "deleted.rs"])?;
    run_git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "base",
        ],
    )?;
    fs::remove_file(root.join("deleted.rs"))?;
    let unchanged =
        json_obj(json!({"queries":[{"type":"impact", "pattern":"@staged","path":"deleted.rs"}]}))?;
    let res = run_batch_search(&unchanged, root).await;
    assert!(
        res.text.contains("changed files (0, staged)"),
        "{}",
        res.text
    );
    for (pattern, marker) in [("@changed", "unstaged"), ("@staged", "staged")] {
        if pattern == "@staged" {
            run_git(root, &["add", "--", "deleted.rs"])?;
        }
        let query =
            json_obj(json!({"queries":[{"type":"impact","pattern":pattern,"path":"deleted.rs"}]}))?;
        let res = run_batch_search(&query, root).await;
        assert!(
            res.text
                .contains(&format!("changed files (1, {marker}):\n  deleted.rs")),
            "{}",
            res.text
        );
        assert!(res.text.contains("touched symbols (0)"), "{}", res.text);
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn staged_impact_preserves_git_quoted_names() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    run_git(root, &["init", "--quiet"])?;
    for (path, symbol) in [
        ("a\"b.rs", "quoted"),
        ("back\\slash.rs", "literal_backslash"),
        ("tab\tname.rs", "tabbed"),
        ("octal\x01name.rs", "octal_escape"),
    ] {
        fs::write(root.join(path), format!("pub fn {symbol}() {{}}\n"))?;
        run_git(root, &["add", "--", path])?;
        let query =
            json_obj(json!({"queries":[{"type":"impact","pattern":"@staged","path":path}]}))?;
        let res = run_batch_search(&query, root).await;
        assert!(
            res.text
                .contains(&format!("{symbol} (function) {path}:1-1")),
            "{}",
            res.text
        );
    }
    Ok(())
}

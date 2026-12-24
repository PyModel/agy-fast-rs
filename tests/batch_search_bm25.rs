use std::fs;
use std::path::Path;
use std::process::Command;

use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::utils::bm25::{DEFAULT_RRF_K, fuse_rrf};
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn isolated_cli_cmd(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"));
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", if cfg!(windows) { "" } else { "/usr/bin:/bin" })
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY", "0");
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_CACHE_DIR",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_INVOKED_AS",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

async fn search_bm25(
    cwd: &Path,
    query: Value,
) -> Result<(String, bool), Box<dyn std::error::Error>> {
    let mut args = Map::new();
    args.insert("queries".to_owned(), json!([query]));
    let res = run_batch_search(&args, cwd).await;
    Ok((res.text, res.is_error))
}

#[tokio::test]
async fn bm25_ranks_camel_and_snake_symbols_above_incidental_mentions() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src"))?;
    fs::write(
        tmp.path().join("src/rate_limiter.rs"),
        concat!(
            "pub struct TokenBucket {\n",
            "    capacity: u64,\n",
            "    available_tokens: u64,\n",
            "}\n\n",
            "impl TokenBucket {\n",
            "    pub fn refill_tokens(&mut self, delta: u64) -> bool {\n",
            "        self.available_tokens = (self.available_tokens + delta).min(self.capacity);\n",
            "        self.available_tokens > 0\n",
            "    }\n",
            "}\n",
        ),
    )?;
    fs::write(
        tmp.path().join("src/audit.rs"),
        concat!(
            "pub fn record_request(note: &str) {\n",
            "    let _ = format!(\"request token log: {note}\");\n",
            "}\n",
        ),
    )?;

    let (text, is_err) = search_bm25(
        tmp.path(),
        json!({
            "type": "bm25",
            "pattern": "token bucket refill rate limit",
            "maxResults": 5
        }),
    )
    .await?;
    assert!(!is_err, "{text}");
    let first_hit_line = text
        .lines()
        .find(|line| line.starts_with("1. "))
        .ok_or("missing rank 1 hit")?;
    assert!(
        first_hit_line.contains("src/rate_limiter.rs"),
        "expected rate_limiter.rs at rank 1, got:\n{text}"
    );
    Ok(())
}

#[tokio::test]
async fn bm25_dedup_keeps_production_chunk_over_higher_scoring_test_duplicate() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src"))?;
    fs::create_dir_all(tmp.path().join("tests"))?;
    // Give the test file extra query keywords in its path so raw BM25 scores the test higher;
    // dedup must still keep the production source chunk as canonical!
    fs::write(
        tmp.path().join("tests/billing_invoice_settle_test.rs"),
        "pub fn billing_invoice_settle(amount: u64) -> u64 {\n    let fee = amount / 10;\n    amount + fee\n}\n",
    )?;
    fs::write(
        tmp.path().join("src/engine.rs"),
        "pub fn billing_invoice_settle(amount: u64) -> u64 {\n    let fee = amount / 10;\n    amount + fee\n}\n",
    )?;

    let (text, is_err) = search_bm25(
        tmp.path(),
        json!({
            "type": "bm25",
            "pattern": "billing invoice settle",
            "dedup": true,
            "groupNoisy": true
        }),
    )
    .await?;
    assert!(!is_err, "{text}");
    assert!(text.contains("src/engine.rs"), "{text}");
    assert!(
        !text.contains("tests/billing_invoice_settle_test.rs"),
        "noisy test duplicate must collapse under production source:\n{text}"
    );
    assert!(
        text.contains("dedup: collapsed 1 near-duplicate chunk(s)"),
        "{text}"
    );
    Ok(())
}

#[tokio::test]
async fn bm25_indexes_non_symbol_docs_and_honors_filters_and_enclosing() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("docs"))?;
    fs::create_dir_all(tmp.path().join("src"))?;
    fs::create_dir_all(tmp.path().join("tests"))?;
    fs::write(
        tmp.path().join("docs/deploy.txt"),
        "Kubernetes rolling restart guide\nConfigure readiness probes and graceful shutdown.\n",
    )?;
    fs::write(
        tmp.path().join("src/probe.rs"),
        "pub fn readiness_probe_status() -> bool {\n    true\n}\n",
    )?;
    fs::write(
        tmp.path().join("tests/probe_test.rs"),
        "fn test_readiness_probe_status() {\n    assert!(readiness_probe_status());\n}\n",
    )?;

    let (doc_text, err1) = search_bm25(
        tmp.path(),
        json!({
            "type": "bm25",
            "pattern": "kubernetes graceful shutdown",
            "path": "docs"
        }),
    )
    .await?;
    assert!(!err1, "{doc_text}");
    assert!(doc_text.contains("docs/deploy.txt"), "{doc_text}");

    let (rs_text, err2) = search_bm25(
        tmp.path(),
        json!({
            "type": "bm25",
            "pattern": "readiness probe status",
            "fileType": "rust",
            "enclosing": true,
            "groupNoisy": true
        }),
    )
    .await?;
    assert!(!err2, "{rs_text}");
    assert!(!rs_text.contains("docs/deploy.txt"), "{rs_text}");
    assert!(rs_text.contains("src/probe.rs"), "{rs_text}");
    assert!(
        rs_text.contains("--- tests / mocks / generated:"),
        "{rs_text}"
    );
    assert!(
        rs_text.contains("2:     true"),
        "expected enclosing lines:\n{rs_text}"
    );

    let (files_text, err3) = search_bm25(
        tmp.path(),
        json!({
            "type": "bm25",
            "pattern": "readiness probe",
            "outputMode": "files_with_matches"
        }),
    )
    .await?;
    assert!(!err3, "{files_text}");
    assert!(files_text.contains("src/probe.rs"), "{files_text}");
    assert!(!files_text.contains("(score "), "{files_text}");
    Ok(())
}

#[tokio::test]
async fn bm25_cache_invalidates_after_apply_edits_and_external_write() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("engine.rs");
    fs::write(
        &target,
        "pub fn legacy_invoice_calc(a: i32) -> i32 {\n    a + 1\n}\n",
    )?;

    let (before, err1) = search_bm25(
        tmp.path(),
        json!({ "type": "bm25", "pattern": "quantum ledger settle" }),
    )
    .await?;
    assert!(!err1, "{before}");
    assert!(before.contains("(no matches)"), "{before}");

    let Value::Object(edit_args) = json!({
        "edits": [{
            "path": "engine.rs",
            "hunks": [{
                "target": "pub fn legacy_invoice_calc(a: i32) -> i32 {",
                "replacement": "pub fn quantum_ledger_settle(a: i32) -> i32 {"
            }]
        }]
    }) else {
        return Err("expected object".into());
    };
    let edit_res = run_apply_edits(&edit_args, tmp.path()).await;
    assert!(!edit_res.is_error, "{}", edit_res.text);

    let (after, err2) = search_bm25(
        tmp.path(),
        json!({ "type": "bm25", "pattern": "quantum ledger settle" }),
    )
    .await?;
    assert!(!err2, "{after}");
    assert!(after.contains("quantum_ledger_settle"), "{after}");
    Ok(())
}

#[test]
fn rrf_fusion_combines_multiple_ranked_lists_deterministically() {
    let bm25 = vec!["sym_a", "sym_b", "sym_c"];
    let exact = vec!["sym_d", "sym_b", "sym_a"];
    let graph = vec!["sym_b", "sym_e"];
    let fused = fuse_rrf(&[&bm25, &exact, &graph], DEFAULT_RRF_K, 4);
    assert_eq!(fused.first().map(|(id, _)| *id), Some("sym_b"));
    assert_eq!(fused.get(1).map(|(id, _)| *id), Some("sym_a"));
    assert_eq!(fused.len(), 4);
}

#[test]
fn cli_search_supports_bm25_flag() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src"))?;
    fs::write(
        tmp.path().join("src/auth.rs"),
        "pub fn verify_oauth_handshake(token: &str) -> bool {\n    !token.is_empty()\n}\n",
    )?;

    let out = isolated_cli_cmd(home.path(), tmp.path())
        .args([
            "--cli",
            "search",
            "--cwd",
            &tmp.path().to_string_lossy(),
            "--bm25",
            "oauth handshake verify",
        ])
        .output_busy_retry()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}\nstdout: {stdout}");
    assert!(stdout.contains("verify_oauth_handshake"), "{stdout}");
    Ok(())
}

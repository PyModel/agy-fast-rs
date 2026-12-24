use std::fmt::Write as _;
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

#[tokio::test]
async fn bm25_honors_max_results_up_to_200_and_reports_omitted_hits() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut src = String::new();
    for idx in 1..=60 {
        let _ = write!(
            src,
            "pub fn zeta_shard_{idx}() -> usize {{\n    {idx}\n}}\n\n"
        );
    }
    fs::write(tmp.path().join("shards.rs"), src)?;

    let (default_text, err1) = search_bm25(
        tmp.path(),
        json!({ "type": "bm25", "pattern": "zeta shard" }),
    )
    .await?;
    assert!(!err1, "{default_text}");
    assert!(
        default_text.contains("(+50 more ranked hit(s))"),
        "default maxResults=10 must report 50 omitted hits:\n{default_text}"
    );

    let (wide_text, err2) = search_bm25(
        tmp.path(),
        json!({
            "type": "bm25",
            "pattern": "zeta shard",
            "maxResults": 60,
            "maxChars": 32_768,
            "outputMode": "content"
        }),
    )
    .await?;
    assert!(!err2, "{wide_text}");
    assert!(
        wide_text.contains("55. ") && !wide_text.contains("(+10 more"),
        "maxResults=60 must not silently clamp to 50:\n{wide_text}"
    );
    Ok(())
}

#[tokio::test]
async fn bm25_applies_result_limit_after_aggregation_and_dedup() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src"))?;
    fs::create_dir_all(tmp.path().join("tests"))?;
    fs::write(
        tmp.path().join("src/alpha.rs"),
        concat!(
            "pub fn omega_alpha_one() -> i32 { 1 }\n",
            "pub fn omega_alpha_two() -> i32 { 2 }\n",
            "pub fn omega_alpha_three() -> i32 { 3 }\n",
        ),
    )?;
    fs::write(
        tmp.path().join("src/beta.rs"),
        "pub fn omega_beta_only() -> i32 { 4 }\n",
    )?;

    let (files_text, err1) = search_bm25(
        tmp.path(),
        json!({
            "type": "bm25",
            "pattern": "omega",
            "outputMode": "files_with_matches",
            "maxResults": 2
        }),
    )
    .await?;
    assert!(!err1, "{files_text}");
    assert!(files_text.contains("src/alpha.rs"), "{files_text}");
    assert!(
        files_text.contains("src/beta.rs"),
        "files_with_matches must aggregate files before maxResults:\n{files_text}"
    );

    let (count_text, err2) = search_bm25(
        tmp.path(),
        json!({
            "type": "bm25",
            "pattern": "omega",
            "outputMode": "count",
            "maxResults": 1
        }),
    )
    .await?;
    assert!(!err2, "{count_text}");
    assert!(
        count_text.contains("src/alpha.rs: 3"),
        "count mode must preserve full per-file chunk count before maxResults:\n{count_text}"
    );
    assert!(
        count_text.contains("(+1 more matching file(s))"),
        "count mode must report omitted matching files:\n{count_text}"
    );

    // 4 higher-scoring test duplicates must not crowd out the production copy under maxResults=1.
    for i in 1..=4 {
        fs::write(
            tmp.path()
                .join(format!("tests/aurora_ledger_copy_{i}_test.rs")),
            "pub fn aurora_ledger_reconcile(x: u64) -> u64 {\n    let fee = x / 5;\n    x + fee\n}\n",
        )?;
    }
    fs::write(
        tmp.path().join("src/core.rs"),
        "pub fn aurora_ledger_reconcile(x: u64) -> u64 {\n    let fee = x / 5;\n    x + fee\n}\n",
    )?;
    let (dedup_text, err3) = search_bm25(
        tmp.path(),
        json!({
            "type": "bm25",
            "pattern": "aurora ledger reconcile",
            "dedup": true,
            "maxResults": 1
        }),
    )
    .await?;
    assert!(!err3, "{dedup_text}");
    assert!(
        dedup_text.contains("src/core.rs"),
        "production copy must survive even with >3 higher-scoring test duplicates:\n{dedup_text}"
    );
    Ok(())
}

#[tokio::test]
async fn bm25_dedup_uses_full_chunk_body_and_enclosing_notes_body_truncation() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let shared_prefix = concat!(
        "pub fn pipeline_stage() -> usize {\n",
        "    let step_one = 1;\n",
        "    let step_two = 2;\n",
        "    let step_three = 3;\n",
        "    let step_four = 4;\n",
        "    let step_five = 5;\n",
        "    let step_six = 6;\n",
        "    let step_seven = 7;\n",
    );
    let body_a = format!(
        "{shared_prefix}    let pulsar_alpha = step_one + step_two;\n    let quasar_alpha = step_three * 9;\n    let comet_alpha = step_four + 11;\n    let meteor_alpha = step_five + 13;\n    let nebula_alpha = step_six + 17;\n    pulsar_alpha + quasar_alpha + comet_alpha + meteor_alpha + nebula_alpha + step_seven\n}}\n"
    );
    let body_b = format!(
        "{shared_prefix}    let pulsar_beta = step_one + step_two;\n    let fjord_beta = step_three * 19;\n    let glacier_beta = step_four + 23;\n    let tundra_beta = step_five + 29;\n    let canyon_beta = step_six + 31;\n    pulsar_beta + fjord_beta + glacier_beta + tundra_beta + canyon_beta + step_seven\n}}\n"
    );
    fs::write(tmp.path().join("first.rs"), body_a)?;
    fs::write(tmp.path().join("second.rs"), body_b)?;

    let (dedup_text, err1) = search_bm25(
        tmp.path(),
        json!({
            "type": "bm25",
            "pattern": "pulsar pipeline stage",
            "dedup": true,
            "enclosing": true
        }),
    )
    .await?;
    assert!(!err1, "{dedup_text}");
    assert!(dedup_text.contains("first.rs"), "{dedup_text}");
    assert!(
        dedup_text.contains("second.rs"),
        "chunks with distinct bodies after line 8 must not collapse as duplicates:\n{dedup_text}"
    );
    assert!(
        dedup_text.contains("body truncated"),
        "enclosing output for >8-line chunks must note body truncation:\n{dedup_text}"
    );
    Ok(())
}

#[tokio::test]
async fn bm25_honors_out_of_tree_glob_and_explicit_ignored_dir_override() -> TestResult {
    let parent = tempfile::tempdir()?;
    let main_dir = parent.path().join("main");
    let sibling_dir = parent.path().join("sibling");
    fs::create_dir_all(main_dir.join("dist"))?;
    fs::create_dir_all(sibling_dir.join("src"))?;
    fs::write(
        sibling_dir.join("src/example.rs"),
        "pub fn sibling_telescope_signal() {}\n",
    )?;
    fs::write(
        main_dir.join("dist/generated_bundle.rs"),
        "pub fn dist_override_beacon() {}\n",
    )?;

    let (sibling_text, err1) = search_bm25(
        &main_dir,
        json!({
            "type": "bm25",
            "pattern": "sibling telescope signal",
            "path": "../sibling",
            "glob": "src/*.rs"
        }),
    )
    .await?;
    assert!(!err1, "{sibling_text}");
    assert!(
        sibling_text.contains("example.rs"),
        "out-of-tree path + glob must match:\n{sibling_text}"
    );

    let (dist_text, err2) = search_bm25(
        &main_dir,
        json!({
            "type": "bm25",
            "pattern": "dist override beacon",
            "glob": "dist/*.rs"
        }),
    )
    .await?;
    assert!(!err2, "{dist_text}");
    assert!(
        dist_text.contains("dist/generated_bundle.rs"),
        "explicit glob targeting dist/ must override default ignore:\n{dist_text}"
    );
    Ok(())
}

#[tokio::test]
async fn bm25_reports_skipped_oversized_candidates() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("small.rs"),
        "pub fn tiny_compass_needle() {}\n",
    )?;
    // Exceed MAX_INDEXABLE_FILE_BYTES (2 MiB).
    let huge = "a".repeat(2 * 1024 * 1024 + 64);
    fs::write(tmp.path().join("huge.rs"), huge)?;

    let (text, is_err) = search_bm25(
        tmp.path(),
        json!({ "type": "bm25", "pattern": "tiny compass needle" }),
    )
    .await?;
    assert!(!is_err, "{text}");
    assert!(text.contains("small.rs"), "{text}");
    assert!(
        text.contains("skipped 1 oversized/unreadable candidate file(s)"),
        "oversized candidate skip must be reported:\n{text}"
    );
    Ok(())
}

#[tokio::test]
async fn bm25_minimal_output_keeps_scan_warnings() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let body = format!("    // {}\n", "x".repeat(150)).repeat(10);
    fs::write(
        tmp.path().join("tiny.rs"),
        format!("pub fn tiny_compass_needle() {{\n{body}}}\n"),
    )?;
    fs::write(tmp.path().join("huge.rs"), "a".repeat(2 * 1024 * 1024 + 1))?;
    let args = json!({"maxChars":500, "queries":[{"type":"bm25","pattern":"tiny compass needle","enclosing":true, "maxChars":500}]});
    let res = run_batch_search(args.as_object().ok_or("invalid fixture")?, tmp.path()).await;
    assert!(!res.is_error && res.text.len() <= 500, "{}", res.text);
    assert!(res.text.contains("ranked hit(s) omitted"), "{}", res.text);
    assert!(
        res.text.contains("skipped 1 oversized/unreadable"),
        "{}",
        res.text
    );
    Ok(())
}

#[tokio::test]
async fn bm25_count_accepts_200_files() -> TestResult {
    let tmp = tempfile::tempdir()?;
    for idx in 0..200 {
        fs::write(tmp.path().join(format!("{idx}.txt")), "needle")?;
    }
    let (text, err) = search_bm25(
        tmp.path(),
        json!({"type":"bm25", "pattern":"needle", "outputMode":"count", "maxResults":200}),
    )
    .await?;
    assert!(!err, "{text}");
    assert_eq!(text.matches(".txt: 1").count(), 200, "{text}");
    Ok(())
}

#[tokio::test]
async fn bm25_dedup_preserves_distinct_repetitive_matches() -> TestResult {
    let tmp = tempfile::tempdir()?;
    for (file, word) in [
        ("a", "alpha"),
        ("b", "beta"),
        ("c", "gamma"),
        ("d", "delta"),
    ] {
        fs::write(
            tmp.path().join(format!("{file}.txt")),
            format!("{word} ").repeat(8),
        )?;
    }
    let (text, error) = search_bm25(
        tmp.path(),
        json!({"type":"bm25", "pattern":"alpha beta gamma delta", "dedup":true}),
    )
    .await?;
    assert!(!error, "{text}");
    for file in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        assert!(text.contains(file), "missing {file}: {text}");
    }
    assert!(!text.contains("dedup: collapsed"), "{text}");
    Ok(())
}

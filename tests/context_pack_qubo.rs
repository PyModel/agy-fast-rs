use std::fs;
use std::path::Path;
use std::process::Command;

use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::tools::read_slices::run_read_slices;
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn as_map(value: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match value {
        Value::Object(map) => Ok(map),
        _ => Err("expected JSON object".into()),
    }
}

fn seed_billing_workspace(root: &Path) -> TestResult {
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("src/billing.rs"),
        concat!(
            "pub struct InvoiceConfig {\n",
            "    pub tax_rate: f64,\n",
            "    pub currency: String,\n",
            "}\n\n",
            "pub fn compute_invoice_total(subtotal: f64, cfg: &InvoiceConfig) -> f64 {\n",
            "    let tax = subtotal * cfg.tax_rate;\n",
            "    subtotal + tax\n",
            "}\n",
        ),
    )?;
    fs::write(
        root.join("src/handler.rs"),
        concat!(
            "use crate::billing::{InvoiceConfig, compute_invoice_total};\n\n",
            "pub fn handle_checkout(subtotal: f64, cfg: &InvoiceConfig) -> f64 {\n",
            "    compute_invoice_total(subtotal, cfg)\n",
            "}\n",
        ),
    )?;
    fs::write(
        root.join("src/banner.rs"),
        concat!(
            "pub fn render_ascii_banner(title: &str) -> String {\n",
            "    format!(\"=== {title} ===\")\n",
            "}\n",
        ),
    )?;
    Ok(())
}

fn extract_rev_for_file(text: &str, file_path: &str) -> Option<String> {
    for line in text.lines() {
        if line.contains(file_path)
            && let Some(after) = line.split("[rev:").nth(1)
            && let Some(rev) = after.split(']').next()
            && rev.len() == 12
        {
            return Some(rev.to_owned());
        }
    }
    None
}

#[test]
fn context_pack_enforces_hard_budget_and_includes_graph_neighbors() -> TestResult {
    let tmp = tempfile::tempdir()?;
    seed_billing_workspace(tmp.path())?;

    let args = as_map(json!({
        "pack": {
            "query": "compute invoice total",
            "maxChars": 1500
        }
    }))?;
    let res = run_read_slices(&args, tmp.path());
    assert!(!res.is_error, "unexpected error: {}", res.text);
    assert!(
        res.text.len() <= 1500,
        "pack exceeded 1500B budget: {} B\n{}",
        res.text.len(),
        res.text
    );
    assert!(res.text.contains("## Context Pack:"), "{}", res.text);
    assert!(res.text.contains("compute_invoice_total"), "{}", res.text);
    assert!(res.text.contains("[rev:"), "{}", res.text);
    assert!(
        res.text.lines().any(|line| {
            line.starts_with("--- ")
                && line.ends_with(" ---")
                && (line.contains("] handle_checkout [") || line.contains("] InvoiceConfig ["))
        }),
        "expected call-graph/type neighbor in packed context:\n{}",
        res.text
    );

    // Tight budget with multi-byte emoji query must stay strictly bounded in UTF-8 bytes
    // without mid-header corruption.
    let emoji_query = format!("compute invoice total {}", "🔥".repeat(80));
    let tight_args = as_map(json!({
        "pack": {
            "query": emoji_query,
            "maxChars": 500
        }
    }))?;
    let tight = run_read_slices(&tight_args, tmp.path());
    assert!(!tight.is_error, "unexpected tight error: {}", tight.text);
    assert!(
        tight.text.len() <= 500,
        "pack exceeded 500B budget: {} B\n{}",
        tight.text.len(),
        tight.text
    );
    assert!(tight.text.starts_with("## Context Pack"), "{}", tight.text);
    Ok(())
}

#[test]
fn context_pack_suppresses_near_duplicate_clones() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src"))?;
    fs::write(
        tmp.path().join("src/auth_primary.rs"),
        concat!(
            "pub fn validate_session_token_primary(token: &str, secret: &str) -> bool {\n",
            "    let trimmed = token.trim();\n",
            "    let expected_prefix = \"tok_\";\n",
            "    trimmed.starts_with(expected_prefix) && trimmed.contains(secret) && trimmed.len() > 16\n",
            "}\n",
        ),
    )?;
    fs::write(
        tmp.path().join("src/auth_copy.rs"),
        concat!(
            "pub fn validate_session_token_copy(token: &str, secret: &str) -> bool {\n",
            "    let trimmed = token.trim();\n",
            "    let expected_prefix = \"tok_\";\n",
            "    trimmed.starts_with(expected_prefix) && trimmed.contains(secret) && trimmed.len() > 16\n",
            "}\n",
        ),
    )?;
    fs::write(
        tmp.path().join("src/refresh.rs"),
        concat!(
            "pub fn rotate_signing_key(epoch: u64) -> String {\n",
            "    format!(\"key_epoch_{epoch}\")\n",
            "}\n",
        ),
    )?;

    let args = as_map(json!({
        "pack": {
            "query": "validate session token",
            "maxChars": 4000
        }
    }))?;
    let res = run_read_slices(&args, tmp.path());
    assert!(!res.is_error, "unexpected error: {}", res.text);
    let has_primary = res.text.contains("validate_session_token_primary");
    let has_copy = res.text.contains("validate_session_token_copy");
    assert!(
        has_primary ^ has_copy,
        "expected QUBO to pick exactly one of the two near-duplicate clones:\n{}",
        res.text
    );
    assert!(
        res.text.contains("clone pair(s) penalized"),
        "expected clone penalty summary:\n{}",
        res.text
    );
    Ok(())
}

#[test]
fn context_pack_respects_gitignore_and_external_path() -> TestResult {
    let outer = tempfile::tempdir()?;
    let cwd_dir = outer.path().join("caller_cwd");
    let ext_repo = outer.path().join("external_repo");
    fs::create_dir_all(&cwd_dir)?;
    fs::create_dir_all(ext_repo.join("src"))?;
    fs::create_dir_all(ext_repo.join("ignored_dir"))?;

    let git_init = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&ext_repo)
        .output()?;
    assert!(git_init.status.success());
    fs::write(ext_repo.join(".gitignore"), "ignored_dir/\n")?;
    fs::write(
        ext_repo.join("src/ledger.rs"),
        "pub fn reconcile_ledger_balance(cents: i64) -> i64 {\n    cents.saturating_add(1)\n}\n",
    )?;
    fs::write(
        ext_repo.join("ignored_dir/leak.rs"),
        "pub fn reconcile_ledger_balance_ignored(cents: i64) -> i64 {\n    cents\n}\n",
    )?;

    let args = as_map(json!({
        "pack": {
            "query": "reconcile ledger balance",
            "path": ext_repo.display().to_string(),
            "maxChars": 2000
        }
    }))?;
    let res = run_read_slices(&args, &cwd_dir);
    assert!(!res.is_error, "unexpected error: {}", res.text);
    assert!(
        res.text.contains("reconcile_ledger_balance"),
        "{}",
        res.text
    );
    assert!(
        !res.text.contains("reconcile_ledger_balance_ignored"),
        "gitignored file must be excluded from context pack:\n{}",
        res.text
    );
    Ok(())
}

#[tokio::test]
async fn context_pack_rev_matches_apply_edits_expected_rev() -> TestResult {
    let tmp = tempfile::tempdir()?;
    seed_billing_workspace(tmp.path())?;

    let pack_args = as_map(json!({
        "pack": { "query": "compute invoice total" }
    }))?;
    let packed = run_read_slices(&pack_args, tmp.path());
    assert!(!packed.is_error, "{}", packed.text);
    let rev = extract_rev_for_file(&packed.text, "src/billing.rs")
        .ok_or("missing [rev:<12-hex>] for src/billing.rs in context pack")?;

    let edit_args = as_map(json!({
        "edits": [{
            "path": "src/billing.rs",
            "expectedRev": rev,
            "hunks": [{
                "target": "subtotal + tax",
                "replacement": "(subtotal + tax).max(0.0)"
            }]
        }]
    }))?;
    let edited = run_apply_edits(&edit_args, tmp.path()).await;
    assert!(
        !edited.is_error,
        "expectedRev from context pack should match apply_edits: {}",
        edited.text
    );
    let updated = fs::read_to_string(tmp.path().join("src/billing.rs"))?;
    assert!(updated.contains("(subtotal + tax).max(0.0)"));
    Ok(())
}

#[tokio::test]
async fn context_pack_delta_marks_already_packed_spans_unchanged() -> TestResult {
    let tmp = tempfile::tempdir()?;
    seed_billing_workspace(tmp.path())?;

    let pack_args = as_map(json!({
        "pack": {
            "query": "compute invoice total",
            "path": "src/billing.rs",
            "maxChars": 3000
        },
        "delta": true
    }))?;
    let first = run_read_slices(&pack_args, tmp.path());
    assert!(!first.is_error, "{}", first.text);
    assert!(first.text.contains("let tax = subtotal * cfg.tax_rate;"));
    assert!(!first.text.contains("already read in session)"));

    let second = run_read_slices(&pack_args, tmp.path());
    assert!(!second.is_error, "{}", second.text);
    assert!(
        second.text.contains("unchanged (L") && second.text.contains("already read in session)"),
        "expected unchanged stub on second delta pack:\n{}",
        second.text
    );

    // Editing the file must invalidate the tracked span so the next pack re-emits full body.
    let edit_args = as_map(json!({
        "edits": [{
            "path": "src/billing.rs",
            "hunks": [{
                "target": "let tax = subtotal * cfg.tax_rate;",
                "replacement": "let tax = (subtotal * cfg.tax_rate).abs();"
            }]
        }]
    }))?;
    let edited = run_apply_edits(&edit_args, tmp.path()).await;
    assert!(!edited.is_error, "{}", edited.text);

    let third = run_read_slices(&pack_args, tmp.path());
    assert!(!third.is_error, "{}", third.text);
    assert!(
        third
            .text
            .contains("let tax = (subtotal * cfg.tax_rate).abs();"),
        "expected refreshed body after edit:\n{}",
        third.text
    );
    Ok(())
}

#[test]
fn context_pack_delta_covers_signature_fallbacks_only_after_full_delivery() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let body = "    total = total.saturating_add(1);\n".repeat(16);
    fs::write(
        tmp.path().join("billing.rs"),
        format!("pub fn billing_total(mut total: usize) -> usize {{\n{body}    total\n}}\n"),
    )?;
    let read = |budget| -> Result<String, Box<dyn std::error::Error>> {
        let args = as_map(json!({
            "pack": {"query": "billing total", "maxChars": budget},
            "delta": true
        }))?;
        let result = run_read_slices(&args, tmp.path());
        assert!(!result.is_error, "{}", result.text);
        Ok(result.text)
    };

    let preview = read(500)?;
    assert!(preview.contains("[signature]"), "{preview}");
    let full = read(3000)?;
    assert!(full.contains("total.saturating_add(1)"), "{full}");
    let repeat = read(3000)?;
    assert_eq!(
        repeat.matches("already read in session)").count(),
        1,
        "{repeat}"
    );
    assert!(!repeat.contains("[signature]"), "{repeat}");
    Ok(())
}

#[test]
fn context_pack_delta_prefers_fresh_unread_symbol_over_already_read_stub() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src"))?;
    fs::write(
        tmp.path().join("src/already_read.rs"),
        concat!(
            "pub fn process_refund_primary(order_id: u64, amount_cents: i64) -> i64 {\n",
            "    let fee = amount_cents / 50;\n",
            "    let net = amount_cents.saturating_sub(fee);\n",
            "    net.saturating_add(i64::try_from(order_id % 7).unwrap_or(0))\n",
            "}\n",
        ),
    )?;
    fs::write(
        tmp.path().join("src/unread_next.rs"),
        concat!(
            "pub fn process_refund_audit(order_id: u64, amount_cents: i64) -> String {\n",
            "    format!(\"refund_audit:{order_id}:{amount_cents}\")\n",
            "}\n",
        ),
    )?;

    // First read only `src/already_read.rs` into the delta session.
    let seed_read = as_map(json!({
        "lineRanges": ["src/already_read.rs:1-5"],
        "delta": true
    }))?;
    let seeded = run_read_slices(&seed_read, tmp.path());
    assert!(!seeded.is_error, "{}", seeded.text);

    // Tight budget forces the packer to choose: the unread symbol must win over
    // emitting only a stub for the already-read symbol.
    let pack_args = as_map(json!({
        "pack": {
            "query": "process refund",
            "maxChars": 500
        },
        "delta": true
    }))?;
    let packed = run_read_slices(&pack_args, tmp.path());
    assert!(!packed.is_error, "{}", packed.text);
    assert!(
        packed.text.contains("process_refund_audit") && packed.text.contains("refund_audit:"),
        "expected unread symbol body to beat already-read stub under tight budget:\n{}",
        packed.text
    );
    Ok(())
}

#[test]
fn context_pack_rejects_invalid_inputs_and_supports_cli_pack() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("work");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home)?;
    seed_billing_workspace(&work)?;

    for bad in [
        json!({"pack": ""}),
        json!({"pack": "bare string rejected"}),
        json!({"pack": {"query": "   "}}),
        json!({"pack": {"query": "invoice", "maxChars": 1234.5}}),
        json!({"pack": {"query": "invoice", "maxChars": 0}}),
        json!({"pack": 42}),
        json!({"pack": {"query": "invoice", "path": "does_not_exist"}}),
        json!({"pack": {"query": "invoice"}, "lineRanges": ["src/billing.rs:1-3"]}),
    ] {
        let res = run_read_slices(&as_map(bad)?, &work);
        assert!(
            res.is_error,
            "expected validation error, got:\n{}",
            res.text
        );
    }

    let run_cli = |args: &[&str]| -> Result<std::process::Output, Box<dyn std::error::Error>> {
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .current_dir(&work)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("AGY_FAST_AUTO_UPDATE", "off")
            .env_remove("GEMINI_HOME")
            .env_remove("AGY_FAST_CACHE_DIR");
        Ok(cmd.output_busy_retry()?)
    };

    let request = r#"{"pack":{"query":"compute invoice total","maxChars":1500}}"#;
    for command in ["pack", "slice"] {
        let nested = run_cli(&["--cli", command, "--json", request])?;
        assert!(nested.status.success(), "{nested:?}");
        let wide = String::from_utf8(nested.stdout)?;
        assert!(wide.contains("/1500B") && wide.len() > 501, "{wide}");

        let capped = run_cli(&["--cli", command, "--json", request, "--max-chars", "500"])?;
        assert!(capped.status.success(), "{capped:?}");
        let narrow = String::from_utf8(capped.stdout)?;
        assert!(narrow.contains("/500B") && narrow.len() <= 501, "{narrow}");
    }

    let out1 = run_cli(&[
        "--cli",
        "pack",
        "compute invoice total",
        "--path",
        "src",
        "--max-chars",
        "1500",
        "--delta",
        "--session",
        "cli-pack-s1",
    ])?;
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        out1.status.success(),
        "cli pack failed: stdout={stdout1}\nstderr={stderr1}"
    );
    assert!(stdout1.contains("## Context Pack:"), "{stdout1}");
    assert!(stdout1.contains("compute_invoice_total"), "{stdout1}");
    assert!(stdout1.len() <= 1501, "len={}", stdout1.len());

    let out2 = run_cli(&[
        "--cli",
        "slice",
        "--pack",
        "compute invoice total",
        "--path",
        "src",
        "--max-chars",
        "1500",
        "--delta",
        "--session",
        "cli-pack-s1",
    ])?;
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        out2.status.success(),
        "cli slice --pack failed: stdout={stdout2}\nstderr={stderr2}"
    );
    assert!(
        stdout2.contains("unchanged (L") && stdout2.contains("already read in session)"),
        "expected cross-invocation named session delta:\n{stdout2}"
    );
    Ok(())
}

#[test]
fn pack_uses_exact_file_when_names_differ_by_a_leading_space() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join(" api.rs"), "pub fn intended_receipt() {}\n")?;
    fs::write(tmp.path().join("api.rs"), "pub fn wrong_receipt() {}\n")?;
    let args = as_map(json!({
        "pack": {"query": "receipt", "path": "./ api.rs", "maxChars": 1000}
    }))?;
    let res = run_read_slices(&args, tmp.path());
    assert!(!res.is_error, "{}", res.text);
    assert!(res.text.contains("./ api.rs:1-1"), "{}", res.text);
    assert!(res.text.contains("intended_receipt"), "{}", res.text);
    assert!(!res.text.contains("wrong_receipt"), "{}", res.text);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn pack_paths_round_trip_through_edits_without_home_expansion() -> TestResult {
    for path in [r"./~\api.rs", "./\u{feff}api.rs"] {
        let tmp = tempfile::tempdir()?;
        fs::write(tmp.path().join(path), "pub fn receipt_total() {}\n")?;
        let args = as_map(json!({"pack": {"query": "receipt", "path": path}}))?;
        let res = run_read_slices(&args, tmp.path());
        assert!(res.text.contains(&format!("{path}:1-1")), "{}", res.text);
        let rev = extract_rev_for_file(&res.text, path).ok_or("missing revision")?;
        let edit = as_map(json!({"edits": [{
            "path": path, "expectedRev": rev,
            "hunks": [{"target":"receipt_total", "replacement":"invoice_total"}]
        }]}))?;
        let edited = run_apply_edits(&edit, tmp.path()).await;
        assert!(!edited.is_error, "{}", edited.text);
        assert!(fs::read_to_string(tmp.path().join(path))?.contains("invoice_total"));
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn pack_discloses_paths_that_would_lose_trailing_spaces() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("note.txt "),
        "receipt payment invoice customer credit order balance\n",
    )?;
    let args = as_map(json!({"pack": {"query": "receipt"}}))?;
    let res = run_read_slices(&args, tmp.path());
    assert!(!res.text.contains("[rev:"), "{}", res.text);
    assert!(res.text.contains("trailing whitespace"), "{}", res.text);
    Ok(())
}

#[test]
fn pack_never_silently_trims_an_explicit_path() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("api.rs"), "pub fn wrong_receipt() {}\n")?;
    fs::write(tmp.path().join(" api.rs"), "pub fn intended_receipt() {}\n")?;
    let query = |path: &str| as_map(json!({"pack":{"query":"receipt", "path":path}}));
    let trailing = run_read_slices(&query("./api.rs ")?, tmp.path());
    assert!(
        trailing.is_error && trailing.text.contains("trailing whitespace"),
        "{}",
        trailing.text
    );
    let leading = run_read_slices(&query(" api.rs")?, tmp.path());
    assert!(
        leading.text.contains("intended_receipt"),
        "{}",
        leading.text
    );
    Ok(())
}

//! A separate integration binary isolates the warm cache from global clears and LRU eviction.
use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::utils::workspace_cache::clear_workspace_caches;
use serde_json::json;
use std::fs;

#[tokio::test]
async fn apply_edits_enriches_api_impact_with_tests_only_when_clean_and_invalidates_after_write()
-> Result<(), Box<dyn std::error::Error>> {
    clear_workspace_caches();
    planned_paths_preserve_leading_spaces().await?;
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
    let edit_cold = json!({
        "dryRun": true,
        "edits": [{
            "path": "src/api.rs",
            "hunks": [{
                "target": "pub fn validate_key(k: &str) -> bool {",
                "replacement": "pub fn validate_key(k: &str, strict: bool) -> bool {"
            }]
        }]
    })
    .as_object()
    .ok_or("expected object")?
    .clone();
    let cold_res = run_apply_edits(&edit_cold, root).await;
    assert!(!cold_res.is_error, "{}", cold_res.text);
    assert!(
        cold_res.text.contains("[api-impact] check callers"),
        "cold cache must keep generic hint:\n{}",
        cold_res.text
    );

    // Warm the graph via `impact`.
    let warm_args = json!({
        "queries": [{ "type": "impact", "pattern": "validate_key" }]
    })
    .as_object()
    .ok_or("expected object")?
    .clone();
    let warm_res = run_batch_search(&warm_args, root).await;
    assert!(!warm_res.is_error, "{}", warm_res.text);

    let handler = root.join("src/handler.rs");
    let saved = fs::read(&handler)?;
    fs::remove_file(&handler)?;
    let removed = run_apply_edits(&edit_cold, root).await;
    assert!(
        removed.text.contains("[api-impact] check callers"),
        "{}",
        removed.text
    );
    assert!(!removed.text.contains("handler.rs"));
    fs::write(&handler, &saved)?;
    fs::write(root.join("src/new.rs"), "fn added() { validate_key(); }")?;
    let added = run_apply_edits(&edit_cold, root).await;
    assert!(
        added.text.contains("[api-impact] check callers"),
        "{}",
        added.text
    );
    fs::remove_file(root.join("src/new.rs"))?;
    fs::write(&handler, "pub fn handle_req() {}")?;
    let changed = run_apply_edits(&edit_cold, root).await;
    assert!(
        changed.text.contains("[api-impact] check callers"),
        "{}",
        changed.text
    );
    fs::write(&handler, saved)?;
    fs::write(
        root.join("src/api.rs"),
        "pub fn validate_key(k: &str) -> bool {\n    !k.is_empty()\n}\n#[test]\nfn inline_check() { validate_key(\"abc\"); }\n",
    )?;
    let refreshed = run_batch_search(&warm_args, root).await;
    assert!(!refreshed.is_error, "{}", refreshed.text);

    // Now a real write altering the public signature surfaces concrete caller + transitive test count.
    let edit_warm = json!({
        "edits": [{
            "path": "src/api.rs",
            "hunks": [{
                "target": "pub fn validate_key(k: &str) -> bool {\n    !k.is_empty()\n}",
                "replacement": "pub fn validate_key_v2(k: &str) -> bool {\n    !k.is_empty()\n}"
            }]
        }]
    })
    .as_object()
    .ok_or("expected object")?
    .clone();
    let warm_edit_res = run_apply_edits(&edit_warm, root).await;
    assert!(!warm_edit_res.is_error, "{}", warm_edit_res.text);
    assert!(
        warm_edit_res
            .text
            .contains("[api-impact] 1 caller(s), 2 linked test(s): src/handler.rs (run impact)"),
        "warm graph must enrich api-impact hint with transitive linked tests:\n{}",
        warm_edit_res.text
    );

    // A second immediate edit before graph refresh must NOT serve stale pre-edit callers.
    let edit_stale = json!({
        "dryRun": true,
        "edits": [{
            "path": "src/api.rs",
            "hunks": [{
                "target": "pub fn validate_key_v2(k: &str) -> bool {",
                "replacement": "pub fn validate_key_v3(k: &str) -> bool {"
            }]
        }]
    })
    .as_object()
    .ok_or("expected object")?
    .clone();
    let stale_res = run_apply_edits(&edit_stale, root).await;
    assert!(!stale_res.is_error, "{}", stale_res.text);
    assert!(
        stale_res.text.contains("[api-impact] check callers"),
        "dirty graph must fall back to generic hint rather than serving stale callers:\n{}",
        stale_res.text
    );

    // Subsequent impact query sees the renamed symbol after invalidation.
    let after_args = json!({
        "queries": [{ "type": "impact", "pattern": "validate_key_v2" }]
    })
    .as_object()
    .ok_or("expected object")?
    .clone();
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

async fn planned_paths_preserve_leading_spaces() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::write(root.join(" api.rs"), "pub fn spaced() {}\n")?;
    fs::write(root.join("api.rs"), "pub fn plain() {}\n")?;
    fs::write(root.join("right.rs"), "fn correct() { spaced(); }\n")?;
    fs::write(root.join("wrong.rs"), "fn incorrect() { plain(); }\n")?;
    let query = serde_json::from_value(json!({
        "queries": [{"type": "impact", "pattern": "spaced"}]
    }))?;
    let warm = run_batch_search(&query, root).await;
    assert!(!warm.is_error, "{}", warm.text);
    let edit = serde_json::from_value(json!({
        "dryRun": true,
        "edits": [{"path": "./ api.rs", "hunks": [{
            "target":"pub fn spaced() {}", "replacement":"pub fn spaced(arg: u32) {}"
        }]}]
    }))?;
    let result = run_apply_edits(&edit, root).await;
    assert!(
        !result.is_error && result.text.contains("right.rs"),
        "{}",
        result.text
    );
    assert!(!result.text.contains("wrong.rs"), "{}", result.text);
    Ok(())
}

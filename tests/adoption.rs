use std::fs;

use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::tools::read_slices::run_read_slices;
use agy_fast::utils::output_filter::{fold_repetitive_log_templates, normalize_terminal_output};
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn args(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

#[tokio::test]
async fn snapshot_accepts_unlimited_byte_budget() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("visible.txt"), "item")?;
    let snapshot =
        agy_fast::utils::snapshot::build_workspace_snapshot(tmp.path(), usize::MAX).await?;
    assert!(snapshot.contains("visible.txt"));
    Ok(())
}

#[tokio::test]
async fn revisions_guard_mixed_eol_edits_and_overwrite() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("lib.rs");
    let initial = "\u{feff}pub fn a() {\r\n    // café\n    work();\r\n}\n";
    fs::write(&path, initial)?;
    let read = run_read_slices(&args(json!({"lineRanges":["lib.rs:1-2"]})), tmp.path());
    let rev = read
        .text
        .split_once("[rev:")
        .and_then(|(_, tail)| tail.split_once(']'))
        .ok_or("missing revision")?
        .0;
    assert_eq!(rev.len(), 12);
    let change = args(
        json!({"edits":[{"path":"lib.rs","expectedRev":rev,"hunks":[{
            "target":"pub fn a() {\n    // café\n    work();\n}",
            "replacement":"pub fn b() {\n    // café\n    more();\n}"
        }]}]}),
    );
    let edit = run_apply_edits(&change, tmp.path()).await;
    assert!(
        !edit.is_error && edit.text.contains("[api-impact]"),
        "{}",
        edit.text
    );
    let expected = initial.replace("fn a", "fn b").replace("work", "more");
    assert_eq!(fs::read_to_string(&path)?, expected);
    for token in [rev, "bad"] {
        let stale = args(
            json!({"edits":[{"path":"lib.rs","expectedRev":token,"overwrite":true,"create":"replaced"}]}),
        );
        let result = run_apply_edits(&stale, tmp.path()).await;
        assert!(
            result.is_error && result.text.contains("expectedRev"),
            "{}",
            result.text
        );
        assert_eq!(fs::read_to_string(&path)?, expected);
    }
    Ok(())
}

#[tokio::test]
async fn legacy_revision_allows_explicit_utf8_rewrite_only() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("legacy.txt");
    let gb18030 = b"\xd6\xd0\xce\xc4\r\n";
    fs::write(&path, gb18030)?;
    let read = run_read_slices(&args(json!({"lineRanges":["legacy.txt:1-1"]})), tmp.path());
    assert!(read.text.contains("中文"), "{}", read.text);
    let rev = read
        .text
        .split_once("[rev:")
        .and_then(|(_, tail)| tail.split_once(']'))
        .ok_or("missing revision")?
        .0;
    let hunk = args(json!({"edits":[{"path":"legacy.txt","expectedRev":rev,
        "hunks":[{"target":"中文","replacement":"replacement"}]}]}));
    assert!(run_apply_edits(&hunk, tmp.path()).await.is_error);
    assert_eq!(fs::read(&path)?, gb18030);
    let rewrite = args(json!({"edits":[{"path":"legacy.txt","expectedRev":rev,
        "create":"中文\n","overwrite":true}]}));
    let edited = run_apply_edits(&rewrite, tmp.path()).await;
    assert!(!edited.is_error, "{}", edited.text);
    assert_eq!(fs::read_to_string(&path)?, "中文\n");
    Ok(())
}

#[tokio::test]
async fn invalid_rollback_options_reject_before_writing() -> TestResult {
    let tmp = tempfile::tempdir()?;
    for options in [json!({}), json!({"verify":"exit 1", "bestEffort":true})] {
        let mut request = args(options);
        request.insert("rollbackOnVerifyFail".into(), json!(true));
        request.insert("edits".into(), json!([{"path":"new.txt","create":"new"}]));
        let rejected = run_apply_edits(&request, tmp.path()).await;
        assert!(rejected.is_error && rejected.text.contains("rollbackOnVerifyFail"));
        assert!(!tmp.path().join("new.txt").exists());
    }
    Ok(())
}

#[tokio::test]
async fn verify_restores_original_and_deletes_only_unchanged_creations() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("original.txt");
    fs::write(&path, "first\r\n")?;
    let mut request = args(
        json!({"rollbackOnVerifyFail":true, "verify":"exit 1", "edits":[
            {"path":"original.txt","hunks":[{"target":"first","replacement":"second"}]},
            {"path":"new/sub/item.txt","create":"planned"}
        ]}),
    );
    let failed = run_apply_edits(&request, tmp.path()).await;
    assert!(
        failed.is_error && failed.text.contains("Changes rolled back"),
        "{}",
        failed.text
    );
    assert_eq!(fs::read(&path)?, b"first\r\n");
    assert!(!tmp.path().join("new").exists());
    request.insert(
        "verify".into(),
        json!(if cfg!(windows) {
            "echo external>original.txt & exit /b 1"
        } else {
            "echo external >original.txt; exit 1"
        }),
    );
    let conflict = run_apply_edits(&request, tmp.path()).await;
    assert!(
        conflict.is_error && conflict.text.contains("Rollback incomplete"),
        "{}",
        conflict.text
    );
    assert_eq!(fs::read_to_string(&path)?.trim(), "external");
    assert!(!tmp.path().join("new").exists());
    Ok(())
}

#[test]
fn oversized_symbol_falls_back_without_hiding_small_neighbor() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("lib.rs"),
        format!(
            "pub fn huge() {{\n{}}}\npub fn small() {{ ok(); }}\n",
            "    compute();\n".repeat(100)
        ),
    )?;
    let request =
        args(json!({"symbols":["lib.rs::huge,small"], "maxChars":1000, "skeletonFallback":true}));
    let output = run_read_slices(&request, tmp.path());
    assert!(
        !output.is_error && output.text.contains("[skeleton]"),
        "{}",
        output.text
    );
    assert!(output.text.contains("lineRanges: lib.rs:1-102"));
    assert!(output.text.contains("ok();"));
    assert!(!output.text.contains("compute();"));
    Ok(())
}

#[tokio::test]
async fn indexed_and_fused_search_follow_edits_and_ignore_precedence() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir(root.join("nested"))?;
    fs::write(root.join("nested/.rgignore"), "visible.txt\n")?;
    fs::write(
        root.join("nested/.antigravityignore"),
        "!visible.txt\nexcluded.txt\n",
    )?;
    fs::write(root.join("nested/excluded.txt"), "needle")?;
    let path = root.join("nested/visible.txt");
    fs::write(&path, "before")?;
    let query = json!({"type":"text","pattern":"needle"});
    let single = args(json!({"queries":[query]}));
    let fused = args(json!({"queries":[query,{"type":"regex","pattern":"needl[e]"}]}));
    let cold = run_batch_search(&single, root).await;
    assert!(
        !cold.is_error && !cold.text.contains("excluded.txt"),
        "{}",
        cold.text
    );
    fs::write(&path, "needle")?;
    for request in [&fused, &single] {
        let hit = run_batch_search(request, root).await;
        assert!(
            hit.text.contains("visible.txt") && !hit.text.contains("excluded.txt"),
            "{}",
            hit.text
        );
    }
    let edit = args(
        json!({"edits":[{"path":"nested/.antigravityignore","create":"visible.txt\n","overwrite":true}]}),
    );
    assert!(!run_apply_edits(&edit, root).await.is_error);
    let changed = run_batch_search(&single, root).await;
    assert!(
        changed.text.contains("excluded.txt") && !changed.text.contains("visible.txt"),
        "{}",
        changed.text
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn disk_index_rescans_external_changes_across_processes() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir()?;
    let cache = tmp.path().join("cache");
    let root = tmp.path().join("work");
    fs::create_dir(&root)?;
    fs::create_dir(&cache)?;
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o700))?;
    let file = root.join("item.txt");
    fs::write(&file, "before")?;
    fs::File::open(&file)?
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(1500))?;
    let search = || -> Result<String, Box<dyn std::error::Error>> {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"))
            .current_dir(&root)
            .env("HOME", tmp.path())
            .env("AGY_FAST_AUTO_UPDATE", "off")
            .env("AGY_FAST_CACHE_DIR", &cache)
            .env("AGY_FAST_INDEX_DISK_CACHE", "1")
            .args(["--cli", "search", "--text", "needle"])
            .output()?;
        assert!(out.status.success(), "{out:?}");
        Ok(String::from_utf8(out.stdout)?)
    };
    assert!(!search()?.contains("item.txt"));
    let slot = fs::read_dir(cache.join("index-cache"))?
        .next()
        .ok_or("no catalog")??;
    assert_eq!(slot.metadata()?.permissions().mode() & 0o077, 0);
    fs::write(file, "needle")?;
    assert!(search()?.contains("item.txt"));
    assert!(search()?.contains("item.txt"));
    Ok(())
}

#[test]
fn terminal_frames_and_template_folding_preserve_diagnostics() {
    let raw = "spinner\r\x1b[31m\x1b[0K\n✓ ok\r\nx\u{8}done\x1b[0m";
    assert_eq!(normalize_terminal_output(raw), "✓ ok\ndone");
    let mut lines: Vec<_> = (0..50)
        .map(|i| format!("processing record {i} in {i}ms"))
        .collect();
    lines.insert(11, "error: lib.rs:41:3 missing value".into());
    let (output, count) = fold_repetitive_log_templates(lines.clone());
    assert!(count > 0 && output.contains(&lines[11]));
    assert!(output.ends_with(&lines[lines.len() - 15..]));
}

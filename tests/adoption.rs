#[cfg(unix)]
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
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
    fs::write(tmp.path().join("generated.txt"), "item")?;
    fs::write(
        tmp.path().join(".antigravityignore"),
        format!("#{}\ngenerated.txt\n", "x".repeat(70_000)),
    )?;
    let snapshot =
        agy_fast::utils::snapshot::build_workspace_snapshot(tmp.path(), usize::MAX).await?;
    assert!(snapshot.contains("visible.txt"));
    assert!(!snapshot.contains("generated.txt"));
    Ok(())
}

#[tokio::test]
async fn snapshot_detects_bun_test_runner_over_node_test() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("package.json"),
        r#"{"name":"sample","scripts":{"test":"bun tooling/scripts/test-suite.mjs"}}"#,
    )?;
    fs::write(
        tmp.path().join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\n",
    )?;
    fs::write(tmp.path().join("bunfig.toml"), "[test]\n")?;
    let snapshot = agy_fast::utils::snapshot::build_workspace_snapshot(tmp.path(), 1500).await?;
    assert!(
        snapshot.contains("test: bun"),
        "expected bun test runner in snapshot, got:\n{snapshot}"
    );
    assert!(
        !snapshot.contains("test: node:test"),
        "bun scripts/test-suite.mjs must not misdetect as node:test:\n{snapshot}"
    );

    // Explicit `node --test` wins over a path containing `bun`.
    let tmp_node = tempfile::tempdir()?;
    fs::write(
        tmp_node.path().join("package.json"),
        r#"{"name":"sample","scripts":{"test":"node --test tests/bun/foo.test.js"}}"#,
    )?;
    let snap_node =
        agy_fast::utils::snapshot::build_workspace_snapshot(tmp_node.path(), 1500).await?;
    assert!(
        snap_node.contains("test: node:test"),
        "explicit node --test must not misdetect as bun:\n{snap_node}"
    );

    // `bunfig.toml` alone does not add `bun` when vitest is already configured.
    let tmp_vitest = tempfile::tempdir()?;
    fs::write(
        tmp_vitest.path().join("package.json"),
        r#"{"name":"sample","scripts":{"test":"vitest run"}}"#,
    )?;
    fs::write(tmp_vitest.path().join("bunfig.toml"), "[install]\n")?;
    fs::write(
        tmp_vitest.path().join("vitest.config.ts"),
        "export default {};\n",
    )?;
    let snap_vitest =
        agy_fast::utils::snapshot::build_workspace_snapshot(tmp_vitest.path(), 1500).await?;
    assert!(
        snap_vitest.contains("test: vitest") && !snap_vitest.contains("vitest, bun"),
        "bunfig.toml must not duplicate vitest runner:\n{snap_vitest}"
    );

    // Filenames/arguments containing `bun` must not trigger Bun runner detection.
    let tmp_arg = tempfile::tempdir()?;
    fs::write(
        tmp_arg.path().join("package.json"),
        r#"{"name":"sample","scripts":{"test":"sh scripts/test/bun.sh"}}"#,
    )?;
    let snap_arg =
        agy_fast::utils::snapshot::build_workspace_snapshot(tmp_arg.path(), 1500).await?;
    assert!(
        snap_arg.contains("test: node:test") && !snap_arg.contains("test: bun"),
        "argument containing bun must not match bun runner:\n{snap_arg}"
    );

    // Env-prefixed or path-qualified `bun` command in command position is detected.
    let tmp_env_bun = tempfile::tempdir()?;
    fs::write(
        tmp_env_bun.path().join("package.json"),
        r#"{"name":"sample","scripts":{"test":"CI=1 /opt/homebrew/bin/bun test"}}"#,
    )?;
    let snap_env_bun =
        agy_fast::utils::snapshot::build_workspace_snapshot(tmp_env_bun.path(), 1500).await?;
    assert!(
        snap_env_bun.contains("test: bun"),
        "env-prefixed path-qualified bun command must detect bun:\n{snap_env_bun}"
    );

    // Install-only `bunfig.toml` with a root lockfile must not add root `test: bun` or hide subproject runners.
    let tmp_mono = tempfile::tempdir()?;
    fs::write(
        tmp_mono.path().join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\n",
    )?;
    fs::write(
        tmp_mono.path().join("bunfig.toml"),
        "[install]\nexact = true\n",
    )?;
    fs::create_dir_all(tmp_mono.path().join("web"))?;
    fs::write(
        tmp_mono.path().join("web/package.json"),
        r#"{"name":"web","scripts":{"test":"vitest run"}}"#,
    )?;
    let snap_mono =
        agy_fast::utils::snapshot::build_workspace_snapshot(tmp_mono.path(), 1500).await?;
    assert!(
        !snap_mono.contains("test: bun"),
        "install-only bunfig.toml must not infer root bun test runner:\n{snap_mono}"
    );
    assert!(
        snap_mono.contains("web(vitest)"),
        "install-only bunfig.toml must preserve subproject cues:\n{snap_mono}"
    );

    // `bunfig.toml` with an explicit `[test]` (or quoted `["test"]` / `['test']`) detects `test: bun`
    // only as a fallback when no other runner was configured.
    for header in ["[test]", "[\"test\"]", "['test']"] {
        let tmp_bunfig = tempfile::tempdir()?;
        fs::write(
            tmp_bunfig.path().join("bunfig.toml"),
            format!("{header}\npreload = [\"./setup.ts\"]\n"),
        )?;
        let snap_bunfig =
            agy_fast::utils::snapshot::build_workspace_snapshot(tmp_bunfig.path(), 1500).await?;
        assert!(
            snap_bunfig.contains("test: bun"),
            "bunfig.toml with {header} must detect bun:\n{snap_bunfig}"
        );
    }

    // Explicit `vitest` with `[test]` in `bunfig.toml` must not duplicate `bun`.
    let tmp_vitest_bunfig = tempfile::tempdir()?;
    fs::write(
        tmp_vitest_bunfig.path().join("package.json"),
        r#"{"name":"sample","scripts":{"test":"vitest run"}}"#,
    )?;
    fs::write(tmp_vitest_bunfig.path().join("bunfig.toml"), "[test]\n")?;
    let snap_vb =
        agy_fast::utils::snapshot::build_workspace_snapshot(tmp_vitest_bunfig.path(), 1500).await?;
    assert!(
        snap_vb.contains("test: vitest") && !snap_vb.contains("vitest, bun"),
        "bunfig.toml [test] must be fallback-only:\n{snap_vb}"
    );

    // Explicit `pytest` after `bun install` must still detect `pytest`.
    let tmp_pytest = tempfile::tempdir()?;
    fs::write(
        tmp_pytest.path().join("package.json"),
        r#"{"name":"sample","scripts":{"test":"bun install && pytest"}}"#,
    )?;
    let snap_py =
        agy_fast::utils::snapshot::build_workspace_snapshot(tmp_pytest.path(), 1500).await?;
    assert!(
        snap_py.contains("test: pytest") && !snap_py.contains("test: bun"),
        "bun install && pytest must detect pytest:\n{snap_py}"
    );
    Ok(())
}

#[tokio::test]
async fn mixed_endings_keep_literal_carriage_returns() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("text.txt");
    fs::write(&path, "a\nb\r\nc\r\nz")?;
    let request = args(json!({"edits":[{"path":"text.txt","hunks":[
        {"target":"a\nb\nc","replacement":"\r\r\n"}
    ]}]}));
    let edit = run_apply_edits(&request, tmp.path()).await;
    assert!(!edit.is_error, "{}", edit.text);
    assert_eq!(fs::read_to_string(path)?, "\r\r\n\r\nz");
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
fn utf16_ranges_are_read_only() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("wide.txt"), b"\xff\xfew\0i\0d\0e\0")?;
    let request = args(json!({"lineRanges":["wide.txt:1-1"]}));
    let result = run_read_slices(&request, tmp.path());
    assert!(
        result.text.contains("wide")
            && result.text.contains("[read-only]")
            && !result.text.contains("[rev:"),
        "{}",
        result.text
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn rollback_skips_identical_replacements() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let request = args(json!({"edits":[{"path":"item","create":"planned"}],
        "verify":"mv item first && printf planned > item && exit 1","rollbackOnVerifyFail":true}));
    let result = run_apply_edits(&request, tmp.path()).await;
    assert!(
        result.is_error && result.text.contains("#1 skipped") && result.text.contains("#1 item"),
        "{}",
        result.text
    );
    assert_eq!(fs::read_to_string(tmp.path().join("item"))?, "planned");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_reply_during_verify_still_recovers() -> TestResult {
    use std::time::Duration;
    let tmp = tempfile::tempdir()?;
    let cwd = tmp.path().to_owned();
    fs::write(cwd.join("item"), "old")?;
    let reply = tokio::spawn(async move {
        let request = args(
            json!({"edits":[{"path":"item","create":"new","overwrite":true}],
            "verify":{"command":"touch ready; while [ ! -e finish ]; do sleep 0.02; done; exit 1","timeoutSec":8},
            "rollbackOnVerifyFail":true}),
        );
        run_apply_edits(&request, &cwd).await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !tmp.path().join("ready").exists() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    reply.abort();
    assert!(reply.await.is_err_and(|err| err.is_cancelled()));
    assert_eq!(fs::read_to_string(tmp.path().join("item"))?, "new");
    fs::write(tmp.path().join("finish"), "")?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while fs::read_to_string(tmp.path().join("item")).as_deref().ok() != Some("old") {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}

#[test]
fn long_signature_keeps_replay_range_and_leading_space() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join(" example.rs"),
        format!(
            "pub fn huge({}: i32) {{\n    compute();\n}}\n",
            "x".repeat(1100)
        ),
    )?;
    let request =
        args(json!({"symbols":["./ example.rs::huge"],"maxChars":1000,"skeletonFallback":true}));
    let result = run_read_slices(&request, tmp.path());
    let hint = result
        .text
        .lines()
        .find_map(|line| line.strip_prefix("lineRanges: "))
        .ok_or("missing symbol continuation")?;
    assert!(hint.ends_with(" example.rs:1-3"));
    fs::write(tmp.path().join("example.rs"), "wrong file")?;
    let other = tempfile::tempdir()?;
    fs::write(other.path().join(" example.rs"), "wrong workspace")?;
    let replay = args(json!({"lineRanges":[hint]}));
    for root in [tmp.path(), other.path()] {
        let output = run_read_slices(&replay, root);
        assert!(!output.is_error && output.text.contains("compute();"));
        assert!(!output.text.contains("wrong"));
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn rollback_keeps_recreated_directory() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let request = args(json!({"edits":[{"path":"new/item.txt","create":"planned"}],
        "verify":"mv new saved && mkdir new && exit 1","rollbackOnVerifyFail":true}));
    let result = run_apply_edits(&request, tmp.path()).await;
    assert!(result.is_error && result.text.contains("Rollback incomplete"));
    assert!(tmp.path().join("new").is_dir());
    assert_eq!(
        fs::read_to_string(tmp.path().join("saved/item.txt"))?,
        "planned"
    );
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
    let hint = output
        .text
        .lines()
        .find_map(|line| line.strip_prefix("lineRanges: "))
        .ok_or("missing symbol continuation")?;
    assert!(hint.ends_with("lib.rs:1-102"));
    let replay = args(json!({"lineRanges":[hint]}));
    let full = run_read_slices(&replay, tmp.path());
    assert!(!full.is_error);
    assert_eq!(full.text.matches("compute();").count(), 100);
    assert!(!full.text.contains("ok();"));
    assert!(output.text.contains("ok();"));
    assert!(!output.text.contains("compute();"));
    Ok(())
}

#[tokio::test]
async fn warm_search_tracks_external_writes_across_metadata_batches() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    for n in 0..521 {
        fs::write(root.join(format!("{n:03}.txt")), "absent")?;
    }
    let red = json!({"type":"text","pattern":"redfox"});
    let blue = json!({"type":"text","pattern":"blueox"});
    let fused = args(json!({"queries":[red,blue]}));
    let cold = run_batch_search(&fused, root).await;
    assert!(
        !cold.is_error && !cold.text.contains(".txt"),
        "{}",
        cold.text
    );

    for (path, value) in [
        ("000.txt", "redfox"),
        ("260.txt", "blueox"),
        ("520.txt", "redfox"),
    ] {
        fs::write(root.join(path), value)?;
    }
    let warm = run_batch_search(&fused, root).await;
    let hits: Vec<_> = warm
        .text
        .lines()
        .filter(|line| line.contains(".txt"))
        .collect();
    assert_eq!(hits, ["000.txt", "520.txt", "260.txt"], "{}", warm.text);
    fs::write(root.join("520.txt"), "blueox")?;
    let single = run_batch_search(&args(json!({"queries":[blue]})), root).await;
    assert_eq!(
        single
            .text
            .lines()
            .filter(|line| line.contains(".txt"))
            .collect::<Vec<_>>(),
        ["260.txt", "520.txt"],
        "{}",
        single.text
    );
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
fn mixed_outline_batch_reloads_changed_files_and_reports_missing_files() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let request = args(json!({"outlines":["a.py","b.py","c.py"]}));
    for path in ["a.py", "b.py", "c.py"] {
        fs::write(root.join(path), "def original():\n    pass\n")?;
    }
    let initial = run_read_slices(&request, root);
    assert_eq!(
        initial.text.matches("original").count(),
        3,
        "{}",
        initial.text
    );
    fs::write(root.join("b.py"), "def changed_name():\n    pass\n")?;
    fs::remove_file(root.join("c.py"))?;
    let mixed = run_read_slices(&request, root);
    assert_eq!(mixed.text.matches("original").count(), 1, "{}", mixed.text);
    assert!(mixed.text.contains("changed_name"), "{}", mixed.text);
    assert!(
        mixed.text.contains("c.py") && mixed.text.contains("ENOENT"),
        "{}",
        mixed.text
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
            .output_busy_retry()?;
        assert!(out.status.success(), "{out:?}");
        Ok(String::from_utf8(out.stdout)?)
    };
    assert!(!search()?.contains("item.txt"));
    let slot = fs::read_dir(cache.join("index-cache"))?
        .next()
        .ok_or("no catalog")??;
    assert_eq!(slot.metadata()?.permissions().mode() & 0o077, 0);
    let second = root.join("next.txt");
    fs::write(&second, "second")?;
    fs::File::open(&second)?
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(1500))?;
    assert!(!search()?.contains("next.txt"));
    let catalog = fs::read(slot.path())?;
    let entries: Vec<Value> = serde_json::from_slice(&catalog[64..])?;
    assert_eq!(entries.len(), 2);
    fs::write(file, "needle")?;
    assert!(search()?.contains("item.txt"));
    assert!(search()?.contains("item.txt"));
    Ok(())
}

#[test]
fn terminal_frames_and_template_folding_preserve_diagnostics() {
    use agy_fast::utils::output_filter::strip_ansi;
    for end in ["\x07", "\x1b\\"] {
        assert_eq!(
            strip_ansi(&format!("before\x1b]title\ncontinued{end}after")),
            "beforeafter"
        );
    }
    assert_eq!(strip_ansi("before\x1b]title\nafter"), "before\nafter");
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

#[test]
fn template_folding_distinguishes_timestamps_and_diagnostics() {
    let fold = |head: Vec<String>| {
        let mut lines = head;
        lines.extend((0..15).map(|i| format!("line {i}")));
        fold_repetitive_log_templates(lines).1
    };
    assert_eq!(fold(vec!["処理中".to_owned(); 4]), 0);
    assert_eq!(
        fold((0..4).map(|i| format!("● callback returns {i}")).collect()),
        0
    );
    assert_eq!(
        fold(
            (0..5)
                .map(|i| format!("12:34:5{i} processing records"))
                .collect()
        ),
        4
    );
    assert_eq!(
        fold(
            (0..5)
                .map(|i| format!("12:34:5{i} processing worker.rs:34:56"))
                .collect()
        ),
        0
    );
}

/// The system error of a failed write has no file name, and a batch has many files.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_write_names_its_file_and_restores_the_others() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let locked = tmp.path().join("locked");
    fs::create_dir(&locked)?;
    fs::write(tmp.path().join("open.txt"), "before\n")?;
    fs::write(locked.join("timeout.txt"), "before\n")?;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555))?;
    if fs::write(locked.join("probe"), "").is_ok() {
        return Ok(()); // The permissions do not apply to root.
    }
    let hunk = json!([{"target":"before","replacement":"after"}]);
    let request = args(json!({"edits":[
        {"path":"open.txt","hunks":hunk.clone()},
        {"path":"locked/timeout.txt","hunks":hunk}
    ]}));
    let failed = run_apply_edits(&request, tmp.path()).await;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755))?;
    assert!(
        failed.is_error
            && failed
                .text
                .contains("rolled back): locked/timeout.txt: Permission denied"),
        "{}",
        failed.text
    );
    assert_eq!(fs::read_to_string(tmp.path().join("open.txt"))?, "before\n");
    Ok(())
}

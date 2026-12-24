use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;

use agy_fast::tools::batch_search::run_batch_search;
use serde_json::json;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn git(root: &Path, args: &[&str]) -> TestResult {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .current_dir(root)
        .output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn repository(source: &str, callers: &str) -> TestResult<tempfile::TempDir> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "--quiet"])?;
    fs::write(root.join("lib.rs"), source)?;
    fs::write(root.join("callers.rs"), callers)?;
    git(root, &["add", "--", "lib.rs", "callers.rs"])?;
    git(root, &["commit", "--quiet", "-m", "base"])?;
    Ok(tmp)
}

async fn query(root: &Path, pattern: &str, max_chars: usize) -> TestResult<String> {
    let args = serde_json::from_value(json!({
        "queries": [{"type":"impact", "pattern":pattern}],
        "maxChars":max_chars
    }))?;
    let res = run_batch_search(&args, root).await;
    assert!(!res.is_error, "{}", res.text);
    Ok(res.text)
}

#[tokio::test]
async fn impact_reads_text_hunks_despite_binary_git_attributes() -> TestResult {
    let tmp = repository("pub fn cost() -> i32 { 1 }\n", "fn invoice() { cost(); }\n")?;
    let root = tmp.path();
    fs::write(root.join("lib.rs"), "pub fn cost() -> i32 { 2 }\n")?;
    // This unstaged attribute affects Git's default rendering even for --cached.
    fs::write(root.join(".gitattributes"), "*.rs -diff\n")?;
    for pattern in ["@changed", "@staged"] {
        if pattern == "@staged" {
            git(root, &["add", "--", "lib.rs"])?;
        }
        let text = query(root, pattern, 4000).await?;
        assert!(
            text.contains("cost (function) lib.rs:1"),
            "{pattern}: {text}"
        );
        assert!(
            text.contains("invoice (function) callers.rs:1"),
            "{pattern}: {text}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn changed_reports_preserve_diffusion_truncation_even_when_condensed() -> TestResult {
    let mut callers = String::new();
    let name = "long_symbol_for_condensed_output_".repeat(5);
    for i in 0..600 {
        writeln!(callers, "fn {name}{i}() {{ cost(); }}")?;
    }
    let tmp = repository("pub fn cost() -> i32 { 1 }\nfn zero() {}\n", &callers)?;
    let root = tmp.path();
    fs::write(
        root.join("lib.rs"),
        "pub fn cost() -> i32 { 2 }\nfn zero() { }\n",
    )?;
    for pattern in ["@changed", "@staged"] {
        if pattern == "@staged" {
            git(root, &["add", "--", "lib.rs"])?;
        }
        let full = query(root, pattern, 2000).await?;
        assert!(full.contains("impacted callers (600)"), "{full}");
        let compact = query(root, pattern, 500).await?;
        for text in [&full, &compact] {
            assert!(text.contains("diffusion truncated"), "{pattern}: {text}");
            assert!(
                text.contains("Git diff and graph read separately"),
                "{text}"
            );
            assert!(
                text.contains("removed symbols and their callers are not assessed"),
                "{text}"
            );
            assert!(!text.contains("call graph incomplete"), "{text}");
            assert!(!text.contains("git diff output truncated"), "{text}");
        }
        assert!(compact.contains("600 caller(s)"), "{compact}");
    }
    Ok(())
}

#[tokio::test]
async fn impact_discloses_separate_snapshot_reads() -> TestResult {
    let tmp = repository("fn total() {}\n", "fn invoice() { total(); }\n")?;
    let root = tmp.path();
    fs::write(root.join("lib.rs"), "fn total() { }\n")?;
    let changed = query(root, "@changed", 4000).await?;
    assert!(
        changed.contains("concurrent working tree edits"),
        "{changed}"
    );
    git(root, &["add", "--", "lib.rs"])?;
    let staged = query(root, "@staged", 4000).await?;
    assert!(staged.contains("concurrent index changes"), "{staged}");
    Ok(())
}

#[tokio::test]
async fn impact_discloses_unassessed_dependents_for_file_and_symbol_removals() -> TestResult {
    for delete_file in [true, false] {
        let tmp = repository(
            "fn removed() {}\nfn kept() {}\n",
            "fn caller() { removed(); }\n",
        )?;
        let root = tmp.path();
        if delete_file {
            fs::remove_file(root.join("lib.rs"))?;
        } else {
            fs::write(root.join("lib.rs"), "fn kept() {}\n")?;
        }
        for pattern in ["@changed", "@staged"] {
            if pattern == "@staged" {
                git(root, &["add", "--", "lib.rs"])?;
            }
            let text = query(root, pattern, 4000).await?;
            assert!(text.contains("touched symbols (0)"), "{text}");
            assert!(!text.contains("missing from call graph"), "{text}");
            assert!(
                text.contains("removed symbols and their callers are not assessed"),
                "{pattern}: {text}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn changed_contracts_combine_both_signatures_without_duplicates() -> TestResult {
    let tmp = repository(
        "pub fn first() {}\npub fn second() {}\n",
        "pub struct Shared;\npub struct Extra;\npub struct Unrelated;\n",
    )?;
    let root = tmp.path();
    fs::write(
        root.join("lib.rs"),
        "pub fn first(input: Shared) {}\npub fn second(input: Shared, more: Extra) {}\n",
    )?;
    let text = query(root, "@changed", 4000).await?;
    assert!(text.contains("contracts (4)"), "{text}");
    assert_eq!(
        text.matches("type_declaration callers.rs:1").count(),
        1,
        "{text}"
    );
    assert!(text.contains("type_declaration callers.rs:2"), "{text}");
    assert!(!text.contains("Unrelated"), "{text}");
    Ok(())
}

#[tokio::test]
async fn staged_impact_preserves_raw_utf16_blob_boundaries() -> TestResult {
    let tmp = repository("pub fn cost() -> i32 { 1 }\n", "fn invoice() { cost(); }\n")?;
    let root = tmp.path();
    let utf16 = "\u{feff}fn receipt() { cost(); }\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    fs::write(root.join("a.rs"), utf16)?;
    fs::write(root.join("lib.rs"), "pub fn cost() -> i32 { 2 }\n")?;
    git(root, &["add", "--", "lib.rs", "a.rs"])?;
    fs::remove_file(root.join("a.rs"))?;
    let text = query(root, "@staged", 4000).await?;
    assert!(text.contains("receipt (function) a.rs:1"), "{text}");
    assert!(text.contains("invoice (function) callers.rs:1"), "{text}");
    assert!(!text.contains("graph incomplete"), "{text}");
    Ok(())
}

#[tokio::test]
async fn impact_ignores_git_inter_hunk_context() -> TestResult {
    let tmp = repository(
        "fn first() {}\n\nfn unchanged() {}\n\nfn last() {}\n",
        "fn unrelated() { unchanged(); }\n",
    )?;
    let root = tmp.path();
    git(root, &["config", "--local", "diff.interHunkContext", "5"])?;
    fs::write(
        root.join("lib.rs"),
        "fn first() { }\n\nfn unchanged() {}\n\nfn last() { }\n",
    )?;
    for pattern in ["@changed", "@staged"] {
        if pattern == "@staged" {
            git(root, &["add", "--", "lib.rs"])?;
        }
        let text = query(root, pattern, 4000).await?;
        assert!(text.contains("touched symbols (2)"), "{pattern}: {text}");
        assert!(text.contains("first (function) lib.rs:1"), "{text}");
        assert!(text.contains("last (function) lib.rs:5"), "{text}");
        assert!(!text.contains("unchanged"), "{text}");
        assert!(!text.contains("unrelated"), "{text}");
    }
    Ok(())
}

#[tokio::test]
async fn impact_discloses_paths_missing_from_graph_in_full_and_condensed_reports() -> TestResult {
    let tmp = repository("// no symbols\n", "fn existing() {}\n")?;
    let root = tmp.path();
    fs::create_dir(root.join(".hidden"))?;
    let hidden = ".hidden/source.rs";
    fs::write(root.join(hidden), "fn hidden() {}\n")?;
    git(root, &["add", "--", hidden])?;
    let added = query(root, "@staged", 4000).await?;
    assert!(added.contains("touched symbols (0)"), "{added}");
    assert!(
        added.contains(".hidden/source.rs (new:1) [impact not assessed]"),
        "{added}"
    );
    git(root, &["commit", "--quiet", "-m", "tracked hidden source"])?;
    fs::write(root.join(hidden), "fn hidden() {}\nfn unindexed() {}\n")?;
    // An indexed file with no symbols must not count as an unassessed path.
    fs::write(root.join("lib.rs"), "// no symbols\n// added comment\n")?;
    let name = "force_condensed_report_".repeat(12);
    fs::write(
        root.join("callers.rs"),
        format!("fn existing() {{}}\nfn {name}() {{}}\n"),
    )?;
    for pattern in ["@changed", "@staged"] {
        if pattern == "@staged" {
            git(root, &["add", "--", hidden, "lib.rs", "callers.rs"])?;
        }
        let full = query(root, pattern, 4000).await?;
        let compact = query(root, pattern, 500).await?;
        for text in [&full, &compact] {
            assert!(
                text.contains("1 path missing from call graph"),
                "{pattern}: {text}"
            );
            assert!(text.contains("impact not assessed"), "{text}");
            assert!(text.contains(hidden), "{text}");
            assert!(!text.contains("removed symbols"), "{text}");
        }
        assert!(full.contains("touched symbols (1)"), "{full}");
        assert!(compact.contains("3 file(s), 1 symbol(s)"), "{compact}");
    }
    Ok(())
}

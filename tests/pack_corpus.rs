use std::fs;
use std::path::Path;

use agy_fast::tools::read_slices::run_read_slices;
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn pack(cwd: &Path, path: &str, query: &str) -> Result<String, Box<dyn std::error::Error>> {
    let request = json!({"pack": {"path": path, "query": query}});
    let result = run_read_slices(request.as_object().ok_or("bad request")?, cwd);
    assert!(!result.is_error, "{}", result.text);
    Ok(result.text)
}

#[test]
fn pack_decodes_utf16_and_marks_full_bodies_read_only() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let content = "pub fn billing_total(price: usize) -> usize {\n    price + 17\n}\n";
    for little in [true, false] {
        let bytes: Vec<_> = std::iter::once(0xfeffu16)
            .chain(content.encode_utf16())
            .flat_map(|c| {
                if little {
                    c.to_le_bytes()
                } else {
                    c.to_be_bytes()
                }
            })
            .collect();
        fs::write(tmp.path().join("billing.rs"), bytes)?;
        let text = pack(tmp.path(), "billing.rs", "billing total")?;
        assert!(text.contains("[read-only]"), "{text}");
        assert!(!text.contains("[rev:"), "{text}");
        assert!(text.contains("price + 17"), "{text}");
    }
    Ok(())
}

#[test]
fn pack_labels_outside_files_relative_to_the_callers_directory() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let cwd = tmp.path().join("active");
    let sibling = tmp.path().join("sibling");
    for dir in [&cwd, &sibling] {
        fs::create_dir(dir)?;
        fs::write(
            dir.join("billing.rs"),
            "pub fn billing_total(price: usize) -> usize { price + 17 }\n",
        )?;
        fs::write(
            dir.join("service.txt"),
            "billing total uses different base charges for each zone\n",
        )?;
    }
    for path in [
        "../sibling",
        "../sibling/billing.rs",
        "../sibling/service.txt",
    ] {
        let text = pack(&cwd, path, "billing total")?;
        if !path.ends_with("txt") {
            assert!(text.contains("--- ../sibling/billing.rs:"), "{text}");
        }
        if !path.ends_with("rs") {
            assert!(text.contains("--- ../sibling/service.txt:"), "{text}");
        }
    }
    Ok(())
}

#[test]
fn pack_reports_capped_lexical_scan_even_without_matches() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let long_line = ".".repeat(1024 * 1024);
    for i in 0..9 {
        fs::write(tmp.path().join(format!("{i}.txt")), &long_line)?;
    }
    let text = pack(tmp.path(), ".", "missingkeyword")?;
    assert!(text.contains("scan capped"), "{text}");
    Ok(())
}

#[test]
fn pack_reports_dropped_boilerplate_even_when_all_hits_are_filtered() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::write(root.join("notes.txt"), "billing ".repeat(8))?;

    let filtered = pack(root, "notes.txt", "billing")?;
    assert!(filtered.contains("1 boilerplate dropped"), "{filtered}");
    assert!(
        !filtered.contains("no matching code snippets"),
        "{filtered}"
    );
    let absent = pack(root, "notes.txt", "unrelated")?;
    assert!(absent.contains("no matching code snippets"), "{absent}");
    assert!(!absent.contains("boilerplate"), "{absent}");

    fs::write(
        root.join("service.rs"),
        "pub fn billing_total(price: usize) -> usize { price + 17 }\n",
    )?;
    let mixed = pack(root, ".", "billing")?;
    assert_eq!(mixed.matches("1 boilerplate dropped").count(), 1, "{mixed}");
    assert!(mixed.contains("billing_total"), "{mixed}");
    Ok(())
}

#[test]
fn pack_reports_skipped_files_with_and_without_matches() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::write(
        root.join("notes.txt"),
        format!("billing total {}", ".".repeat(2 * 1024 * 1024)),
    )?;
    fs::write(
        root.join("service.rs"),
        "pub fn billing_total(price: usize) -> usize { price + 17 }\n",
    )?;

    let single = pack(root, "notes.txt", "billing total")?;
    assert!(single.contains("skipped 1"), "{single}");
    assert!(!single.contains("billing_total"), "{single}");
    let partial = pack(root, ".", "billing total")?;
    assert!(partial.contains("skipped 1"), "{partial}");
    assert!(partial.contains("billing_total"), "{partial}");
    let complete = pack(root, "service.rs", "billing total")?;
    assert!(!complete.contains("skipped"), "{complete}");
    Ok(())
}

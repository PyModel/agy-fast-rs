//! An answer of `batch_search` must not claim something about files that nobody read, and a path
//! suggestion must name a path that the user can mean. Both failed in live v0.12.1 sessions.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;

use agy_fast::tools::batch_search::run_batch_search;
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const MIB: usize = 1024 * 1024;

// Cargo's test harness runs these in one process. Keep independent fixtures
// from consuming the process-wide large-file slot during another test's scan.
// Concurrent queries and searches within each test still share the real slot.
static LARGE_FILE_FIXTURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn search(cwd: &Path, query: Value) -> String {
    let mut args = Map::new();
    args.insert("queries".to_owned(), Value::Array(vec![query]));
    run_batch_search(&args, cwd).await.text
}

/// A SQL file of at least `bytes` that ends with `tail`.
fn write_sql(path: &Path, bytes: usize, tail: &str) -> std::io::Result<()> {
    let row = "INSERT INTO filler VALUES (1, 'some ordinary row of a baseline dump');\n";
    let mut text = row.repeat(bytes / row.len() + 1);
    text.push_str(tail);
    fs::write(path, text)
}

#[tokio::test]
async fn every_query_type_finds_a_match_at_the_end_of_a_large_file() -> TestResult {
    let _fixture = LARGE_FILE_FIXTURE.lock().await;
    let tmp = tempfile::tempdir()?;
    write_sql(
        &tmp.path().join("baseline.sql"),
        3 * MIB,
        "CREATE TABLE needle_table (id int);\n",
    )?;
    fs::write(tmp.path().join("small.sql"), "SELECT 1;\n")?;
    for query in [
        json!({"type": "text", "pattern": "needle_table"}),
        json!({"type": "regex", "pattern": "needle_t[a-z]+"}),
        json!({"type": "symbol", "pattern": "needle_table"}),
        json!({"type": "text", "pattern": "needle_table", "outputMode": "count"}),
        json!({"type": "text", "pattern": "needle_table", "outputMode": "files_with_matches"}),
        json!({"type": "text", "pattern": "needle_table", "path": "baseline.sql"}),
        json!({"type": "text", "pattern": "needle_table", "enclosing": true}),
    ] {
        let text = search(tmp.path(), query.clone()).await;
        assert!(text.contains("baseline.sql"), "{query}: {text}");
        assert!(!text.contains("no matches"), "{query}: {text}");
        assert!(!text.contains("not searched"), "{query}: {text}");
    }
    Ok(())
}

#[tokio::test]
async fn an_answer_names_the_files_that_it_does_not_cover() -> TestResult {
    let tmp = tempfile::tempdir()?;
    write_sql(&tmp.path().join("huge.sql"), 33 * MIB, "")?;
    let video = fs::File::create(tmp.path().join("video.mp4"))?;
    video.set_len(33 * MIB as u64)?;
    let mut utf16 = vec![0xff, 0xfe];
    utf16.extend("needle".encode_utf16().flat_map(u16::to_le_bytes));
    fs::write(tmp.path().join("wide.txt"), utf16)?;
    fs::write(tmp.path().join("image.bin"), [0u8, 1, 2, 3, 0, 0])?;
    fs::write(tmp.path().join("found.txt"), "present\n")?;

    for query in [
        json!({"type": "text", "pattern": "needle"}),
        json!({"type": "symbol", "pattern": "needle"}),
        json!({"type": "text", "pattern": "needle", "outputMode": "count"}),
    ] {
        let text = search(tmp.path(), query.clone()).await;
        for part in [
            "(no matches in the files that were searched)",
            "2 file(s) not searched",
            "huge.sql (larger than 32 MiB)",
            "wide.txt (unsupported text encoding)",
        ] {
            assert!(text.contains(part), "{query}: no {part:?} in {text}");
        }
        // A directory search passes over binaries, as `rg` does.
        for binary in ["image.bin", "video.mp4"] {
            assert!(!text.contains(binary), "{query}: {text}");
        }
    }

    for query in [
        json!({"type": "text", "pattern": "present"}),
        json!({"type": "symbol", "pattern": "present"}),
        json!({"type": "text", "pattern": "present", "outputMode": "count"}),
        json!({"type": "text", "pattern": "present", "enclosing": true}),
    ] {
        let text = search(tmp.path(), query.clone()).await;
        assert!(text.contains("found.txt"), "{query}: {text}");
        assert!(text.contains("2 file(s) not searched"), "{query}: {text}");
    }

    let named = json!({"type": "text", "pattern": "needle", "path": "image.bin"});
    let text = search(tmp.path(), named).await;
    assert!(text.contains("image.bin (binary)"), "{text}");
    Ok(())
}

#[tokio::test]
async fn a_long_list_of_unsearched_files_is_counted() -> TestResult {
    let tmp = tempfile::tempdir()?;
    for n in 0..5 {
        let mut utf16 = vec![0xff, 0xfe];
        utf16.extend("text".encode_utf16().flat_map(u16::to_le_bytes));
        fs::write(tmp.path().join(format!("w{n}.txt")), utf16)?;
    }
    let text = search(tmp.path(), json!({"type": "text", "pattern": "needle"})).await;
    assert!(text.contains("5 file(s) not searched"), "{text}");
    assert!(text.contains("+2 more"), "{text}");
    Ok(())
}

/// Many large files must neither fill the memory nor use up the time of the call silently.
#[tokio::test]
async fn a_scan_reads_a_bounded_amount_from_large_files() -> TestResult {
    let _fixture = LARGE_FILE_FIXTURE.lock().await;
    let tmp = tempfile::tempdir()?;
    for n in 0..6 {
        write_sql(&tmp.path().join(format!("dump{n}.sql")), 24 * MIB, "")?;
    }
    fs::write(tmp.path().join("source.rs"), "fn needle() {}\n")?;
    let text = search(tmp.path(), json!({"type": "text", "pattern": "needle"})).await;
    assert!(text.contains("source.rs"), "{text}");
    assert!(text.contains("limit for large files reached"), "{text}");
    Ok(())
}

/// Binaries need no search, so they must not use up the limit for large files.
#[tokio::test]
async fn large_binaries_do_not_hide_a_large_text_file() -> TestResult {
    let _fixture = LARGE_FILE_FIXTURE.lock().await;
    let tmp = tempfile::tempdir()?;
    for n in 0..6 {
        let file = fs::File::create(tmp.path().join(format!("a{n}.dat")))?;
        file.set_len(25 * MIB as u64)?;
    }
    write_sql(&tmp.path().join("z.sql"), 3 * MIB, "needle\n")?;
    let text = search(tmp.path(), json!({"type": "text", "pattern": "needle"})).await;
    assert!(text.contains("z.sql"), "{text}");
    assert!(!text.contains("warning"), "{text}");
    Ok(())
}

/// A slow pattern on one large file must not take the time of the other files and searches.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_large_file_does_not_hold_back_the_rest() -> TestResult {
    let _fixture = LARGE_FILE_FIXTURE.lock().await;
    let tmp = tempfile::tempdir()?;
    write_sql(&tmp.path().join("dump.sql"), 24 * MIB, "")?;
    fs::write(tmp.path().join("source.rs"), "fn needle() {}\n")?;
    let other = tempfile::tempdir()?;
    write_sql(&other.path().join("other.sql"), 3 * MIB, "")?;
    fs::write(other.path().join("other.rs"), "fn needle() {}\n")?;

    let start = std::time::Instant::now();
    let slow = json!({
        "type": "regex",
        "pattern": r"(\w|\s){20,200}ZZZ\d|needle",
        "outputMode": "count",
    });
    let (slow, quick) = tokio::join!(
        search(tmp.path(), slow),
        search(other.path(), json!({"type": "text", "pattern": "needle"})),
    );
    assert!(slow.contains("source.rs"), "{slow}");
    assert!(quick.contains("other.rs"), "{quick}");
    // The limits are 3 seconds each. A call may take 60 seconds.
    assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
    Ok(())
}

/// Each query of a call has its own time for a large file.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_query_does_not_hide_the_match_of_a_quick_one() -> TestResult {
    let _fixture = LARGE_FILE_FIXTURE.lock().await;
    let tmp = tempfile::tempdir()?;
    write_sql(&tmp.path().join("dump.sql"), 24 * MIB, "needle\n")?;
    write_sql(&tmp.path().join("later.sql"), 3 * MIB, "needle\n")?;
    let mut args = Map::new();
    args.insert(
        "queries".to_owned(),
        json!([
            {"type": "regex", "pattern": r"(\w|\s){20,200}ZZZ\d"},
            {"type": "text", "pattern": "needle"},
            {"type": "text", "pattern": "NEEDLE", "caseSensitive": false},
        ]),
    );
    let text = run_batch_search(&args, tmp.path()).await.text;
    let quick: Vec<&str> = text.split("## Query ").skip(2).collect();
    assert_eq!(quick.len(), 2, "{text}");
    for answer in quick {
        assert!(
            answer.contains("dump.sql") && answer.contains("later.sql"),
            "{text}"
        );
        assert!(!answer.contains("warning"), "{text}");
    }
    Ok(())
}

/// A slow query before it does not make a quick one skip files.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_that_had_to_wait_is_not_slow() -> TestResult {
    let _fixture = LARGE_FILE_FIXTURE.lock().await;
    let tmp = tempfile::tempdir()?;
    write_sql(&tmp.path().join("a.sql"), 24 * MIB, "")?;
    write_sql(&tmp.path().join("b.sql"), 3 * MIB, "needle\n")?;
    let mut args = Map::new();
    args.insert(
        "queries".to_owned(),
        json!([
            {"type": "regex", "pattern": r"(\w|\s){20,200}ZZZ\d"},
            {"type": "regex", "pattern": "need[a-z]+"},
        ]),
    );
    let text = run_batch_search(&args, tmp.path()).await.text;
    let quick = text.split("## Query 2").nth(1).ok_or("no second answer")?;
    assert!(quick.contains(": needle"), "{text}");
    Ok(())
}

/// Several workers of one scan can each have a large file, and none may give up its file for that.
#[tokio::test(flavor = "multi_thread")]
async fn large_files_far_apart_do_not_compete() -> TestResult {
    let _fixture = LARGE_FILE_FIXTURE.lock().await;
    let tmp = tempfile::tempdir()?;
    for n in 0..6 {
        write_sql(&tmp.path().join(format!("{n}.sql")), 5 * MIB, "needle\n")?;
        for small in 0..70 {
            fs::write(tmp.path().join(format!("{n}_{small}.txt")), "x\n")?;
        }
    }
    let mut args = Map::new();
    args.insert(
        "queries".to_owned(),
        json!([
            {"type": "regex", "pattern": r"(\w|\s){20,200}ZZZ\d"},
            {"type": "text", "pattern": "needle", "outputMode": "count"},
        ]),
    );
    let text = run_batch_search(&args, tmp.path()).await.text;
    let quick = text.split("## Query 2").nth(1).ok_or("no second answer")?;
    for n in 0..6 {
        assert!(quick.contains(&format!("{n}.sql")), "{text}");
    }
    assert!(!quick.contains("warning"), "{text}");
    Ok(())
}

#[tokio::test]
async fn a_folder_with_too_many_files_gets_a_warning() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir(tmp.path().join("d"))?;
    for n in 0..8_001 {
        fs::write(tmp.path().join(format!("f{n:05}.txt")), "x\n")?;
    }
    fs::write(tmp.path().join("d/zz.txt"), "needle\n")?;
    for query in [
        json!({"type": "text", "pattern": "absent"}),
        json!({"type": "symbol", "pattern": "absent"}),
        json!({"type": "text", "pattern": "absent", "outputMode": "count"}),
    ] {
        let text = search(tmp.path(), query.clone()).await;
        assert!(
            text.contains("only the first 8000 files were searched"),
            "{query}: {text}"
        );
    }
    let narrow = json!({"type": "text", "pattern": "needle", "path": "d"});
    let text = search(tmp.path(), narrow).await;
    assert!(
        text.contains("zz.txt") && !text.contains("warning"),
        "{text}"
    );
    Ok(())
}

#[tokio::test]
async fn a_related_query_names_the_files_that_it_does_not_cover() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("util.ts"), "export const a = 1;\n")?;
    fs::write(tmp.path().join("other.ts"), "export const b = 1;\n")?;
    let mut utf16 = vec![0xff, 0xfe];
    utf16.extend(
        "import { a } from './util';"
            .encode_utf16()
            .flat_map(u16::to_le_bytes),
    );
    fs::write(tmp.path().join("wide.ts"), utf16)?;
    let text = search(tmp.path(), json!({"type": "related", "pattern": "util.ts"})).await;
    assert!(
        text.contains("wide.ts (unsupported text encoding)"),
        "{text}"
    );

    let mut args = Map::new();
    args.insert(
        "queries".to_owned(),
        json!([
            {"type": "related", "pattern": "util.ts"},
            {"type": "related", "pattern": "other.ts"},
        ]),
    );
    let fused = run_batch_search(&args, tmp.path()).await.text;
    assert_eq!(fused.matches("wide.ts (unsupported").count(), 2, "{fused}");
    Ok(())
}

#[tokio::test]
async fn a_misspelled_path_without_an_extension_gets_its_file() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src/tools"))?;
    fs::write(tmp.path().join("src/tools/batch_search.rs"), "x\n")?;
    let query = json!({"type": "text", "pattern": "x", "path": "src/batch_serch"});
    let text = search(tmp.path(), query).await;
    assert!(text.contains("src/tools/batch_search.rs"), "{text}");
    Ok(())
}

#[tokio::test]
async fn a_missing_directory_gets_the_directory_with_the_same_path() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let write = |rel: &str| -> TestResult {
        let path = tmp.path().join(rel);
        fs::create_dir_all(path.parent().ok_or("no parent")?)?;
        fs::write(path, "x\n")?;
        Ok(())
    };
    write("services/backend/tests/integration/orders_test.go")?;
    write(".agents/skills/api/INTEGRATION.md")?;
    write(".agents/skills/web/references/INTEGRATION.md")?;
    write("docs/integration-guide.md")?;
    let query = json!({"type": "text", "pattern": "x", "path": "tests/integration"});
    let text = search(tmp.path(), query).await;
    assert!(
        text.contains("services/backend/tests/integration"),
        "{text}"
    );
    assert!(!text.contains("INTEGRATION.md"), "{text}");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_linked_agents_folder_gives_no_suggestions() -> TestResult {
    let outside = tempfile::tempdir()?;
    fs::write(outside.path().join("PRIVATE.md"), "x\n")?;
    let tmp = tempfile::tempdir()?;
    std::os::unix::fs::symlink(outside.path(), tmp.path().join(".agents"))?;
    let query = json!({"type": "text", "pattern": "x", "path": "missing/PRIVATE.md"});
    let text = search(tmp.path(), query).await;
    assert!(text.contains("does not exist"), "{text}");
    assert!(!text.contains(".agents"), "{text}");
    Ok(())
}

/// Twenty queries share one answer, so the long file names of a warning do not always fit.
#[tokio::test]
async fn a_warning_that_does_not_fit_gets_a_short_form() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut utf16 = vec![0xff, 0xfe];
    utf16.extend("text".encode_utf16().flat_map(u16::to_le_bytes));
    for n in 0..3 {
        let name = format!("{n}{}.txt", "long_name_".repeat(20));
        fs::write(tmp.path().join(name), &utf16)?;
    }
    let source: Vec<String> = (0..60)
        .map(|n| format!("fn needle_{n}() {{ needle(); }}"))
        .collect();
    let source = source.join("\n");
    fs::write(tmp.path().join("source.rs"), source)?;
    let query = json!({"type": "symbol", "pattern": "needle"});
    let mut args = Map::new();
    args.insert("queries".to_owned(), Value::Array(vec![query; 20]));
    let text = run_batch_search(&args, tmp.path()).await.text;
    assert!(text.contains("some files were not searched"), "{text}");
    for answer in text.split("## Query ").skip(1) {
        assert!(answer.contains("not searched"), "{answer}");
    }
    Ok(())
}

//! A reply of `batch_search` loses detail before it loses an answer.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use agy_fast::tools::batch_search::run_batch_search;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const MAX_REPLY_BYTES: usize = 9_600;

async fn search(cwd: &Path, query: Value) -> Result<String, Box<dyn std::error::Error>> {
    let args = json!({ "cwd": cwd, "queries": [query] });
    let args = args.as_object().ok_or("arguments")?;
    let result = run_batch_search(args, cwd).await;
    assert!(!result.is_error, "{}", result.text);
    assert!(result.text.len() <= MAX_REPLY_BYTES, "{}", result.text);
    Ok(result.text)
}

/// Every number in `text` that stands alone between separators.
fn numbers(text: &str) -> BTreeSet<usize> {
    text.split(|c: char| c.is_whitespace() || c == ',' || c == ':')
        .filter_map(|word| word.parse().ok())
        .collect()
}

#[tokio::test]
async fn a_broad_search_locates_every_match() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut source = String::new();
    for line in 1..=600 {
        if line % 5 == 0 {
            writeln!(
                source,
                "let total_{line} = needle(\"{}\");",
                "x".repeat(150)
            )?;
        } else {
            source.push_str("// filler\n");
        }
    }
    std::fs::write(tmp.path().join("big.rs"), source)?;
    std::fs::write(tmp.path().join("small.rs"), "fn small() { needle(1) }\n")?;

    let text = search(tmp.path(), json!({ "type": "text", "pattern": "needle" })).await?;
    assert!(!text.contains("truncated"), "{text}");
    assert!(text.contains("small.rs\n  1: fn small() { needle(1) }"));
    let found = numbers(&text);
    for line in (5..=600).step_by(5) {
        assert!(found.contains(&line), "line {line} is missing:\n{text}");
    }
    Ok(())
}

#[tokio::test]
async fn a_broad_glob_names_every_file() -> TestResult {
    let tmp = tempfile::tempdir()?;
    for dir in ["alpha", "beta/nested"] {
        std::fs::create_dir_all(tmp.path().join(dir))?;
        for file in 0..120 {
            std::fs::write(tmp.path().join(dir).join(format!("part_{file}.rs")), "")?;
        }
    }
    let text = search(tmp.path(), json!({ "type": "glob", "pattern": "**/*.rs" })).await?;
    assert!(!text.contains("truncated"), "{text}");
    assert_eq!(text.matches("part_119.rs").count(), 2);
    assert_eq!(
        text.matches(".rs").count(),
        241,
        "the header has one: {text}"
    );
    Ok(())
}

#[tokio::test]
async fn every_match_outside_the_shown_blocks_has_a_line_number() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut source = String::new();
    let mut hits = Vec::new();
    let mut line = 0;
    for function in 0..20 {
        writeln!(source, "fn function_{function}() {{")?;
        for _ in 0..30 {
            source.push_str("    let filler = \"a line of ordinary code\";\n");
        }
        source.push_str("    needle();\n}\n\n");
        hits.push(line + 32);
        line += 34;
    }
    std::fs::write(tmp.path().join("lib.rs"), source)?;

    let query = json!({ "type": "text", "pattern": "needle", "enclosing": true });
    let text = search(tmp.path(), query).await?;
    assert!(!text.contains("truncated"), "{text}");
    assert!(text.contains("[fn function_0 L1-L33]"), "{text}");
    let found = numbers(&text);
    for line in hits {
        assert!(found.contains(&line), "line {line} is missing:\n{text}");
    }
    Ok(())
}

#[tokio::test]
async fn a_requested_maximum_still_limits_the_matches() -> TestResult {
    let tmp = tempfile::tempdir()?;
    std::fs::write(tmp.path().join("a.txt"), "needle\n".repeat(30))?;
    let query = json!({ "type": "text", "pattern": "needle", "maxResults": 5 });
    let text = search(tmp.path(), query).await?;
    assert_eq!(text.matches(": needle").count(), 5);
    assert!(text.ends_with("\n... [truncated at 5 matches]"), "{text}");
    Ok(())
}

#[tokio::test]
async fn an_answer_that_cannot_fit_says_what_is_missing() -> TestResult {
    let tmp = tempfile::tempdir()?;
    for file in 0..400 {
        let name = format!("a_rather_long_file_name_for_this_test_{file}.txt");
        std::fs::write(tmp.path().join(name), "needle\n")?;
    }
    let text = search(tmp.path(), json!({ "type": "text", "pattern": "needle" })).await?;
    assert!(text.contains("... [truncated: showed "), "{text}");
    assert!(text.contains(" of 400 matches across "), "{text}");
    Ok(())
}

#[tokio::test]
async fn multi_query_batch_scales_text_and_enclosing_budgets_without_truncating() -> TestResult {
    let tmp = tempfile::tempdir()?;
    for idx in 0..5usize {
        let mut source = String::new();
        for fn_idx in 0..16usize {
            writeln!(source, "fn target_{idx}_{fn_idx}() {{")?;
            writeln!(
                source,
                "    let payload = batch_needle_{idx}(\"{}\");",
                "x".repeat(60)
            )?;
            source.push_str("}\n");
        }
        std::fs::write(tmp.path().join(format!("mod_{idx}.rs")), source)?;
    }

    let args = json!({
        "cwd": tmp.path(),
        "queries": [
            { "type": "text", "pattern": "batch_needle_0", "contextLines": 1 },
            { "type": "text", "pattern": "batch_needle_1", "contextLines": 1 },
            { "type": "text", "pattern": "batch_needle_2", "enclosing": true },
            { "type": "text", "pattern": "batch_needle_3", "enclosing": true },
            { "type": "text", "pattern": "batch_needle_4" }
        ]
    });
    let args = args.as_object().ok_or("arguments")?;
    let result = run_batch_search(args, tmp.path()).await;
    assert!(!result.is_error, "{}", result.text);
    assert!(result.text.len() <= MAX_REPLY_BYTES, "{}", result.text);
    assert!(!result.text.contains("truncated"), "{}", result.text);
    for q in 1..=5 {
        assert!(
            result.text.contains(&format!("## Query {q}")),
            "missing Query {q}:\n{}",
            result.text
        );
    }
    Ok(())
}

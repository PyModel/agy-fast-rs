//! A `glob` query can hold its pattern in `glob`, where models often put it.

#![forbid(unsafe_code)]

use std::fs;

use agy_fast::tools::batch_search::run_batch_search;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Ten sessions in three days sent the pattern of a glob query in `glob`, and got an error.
#[tokio::test]
async fn a_glob_query_takes_its_pattern_from_glob_when_it_has_none() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src"))?;
    fs::write(tmp.path().join("src/lib.rs"), "fn a() {}\n")?;
    fs::write(tmp.path().join("src/notes.md"), "a\n")?;
    let search = async |query: Value| -> Result<(bool, String), Box<dyn std::error::Error>> {
        let args = json!({"cwd": tmp.path(), "queries": [query]});
        let args = args.as_object().ok_or("arguments")?;
        let result = run_batch_search(args, tmp.path()).await;
        let text = result.text;
        Ok((result.is_error, text))
    };
    for query in [
        json!({"type": "glob", "glob": "*.rs", "path": "src"}),
        json!({"type": "glob", "glob": "*.rs", "path": "src", "pattern": null}),
        json!({"type": "glob", "glob": "*.rs", "path": "src", "pattern": ""}),
    ] {
        let (is_error, text) = search(query).await?;
        assert!(!is_error, "{text}");
        assert!(
            text.contains("[glob] *.rs") && text.contains("lib.rs"),
            "{text}"
        );
        assert!(!text.contains("notes.md"), "{text}");
    }
    let (_, text) = search(json!({"type": "glob", "glob": "*.md", "pattern": "**/*.rs"})).await?;
    assert!(
        text.contains("[glob] **/*.rs"),
        "an own pattern stays: {text}"
    );
    for query in [
        json!({"type": "text", "glob": "*.rs"}),
        json!({"type": "glob", "glob": " "}),
        json!({"type": "glob", "glob": 7}),
        json!({"type": "glob"}),
    ] {
        let (is_error, text) = search(query).await?;
        assert!(is_error && text.contains("non-empty string"), "{text}");
    }
    Ok(())
}

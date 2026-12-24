use std::fs;
use std::path::Path;

use agy_fast::tools::batch_search::run_batch_search;
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn impact(root: &Path, target: &str) -> Result<String, Box<dyn std::error::Error>> {
    let args = json!({"queries": [{"type": "impact", "pattern": target}]});
    let result = run_batch_search(args.as_object().ok_or("invalid fixture")?, root).await;
    assert!(!result.is_error, "{}", result.text);
    Ok(result.text)
}

#[tokio::test]
async fn rust_multiline_strings_hide_phantom_calls_but_keep_code_after_closing_quote() -> TestResult
{
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("lib.rs"),
        r#"fn target() {}
fn message() {
    let _ = "begin
        \"target()\"
        target()
        end";
}
fn actual() {
    let _ = "first
        last"; target();
}
"#,
    )?;
    let text = impact(tmp.path(), "target").await?;
    assert!(
        text.contains("direct callers (1):") && text.contains("actual (function)"),
        "{text}"
    );
    assert!(!text.contains("message (function)"), "{text}");
    Ok(())
}

#[tokio::test]
async fn sql_multiline_literals_hide_references_and_resume_after_doubled_quotes() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("views.sql"),
        "CREATE TABLE ledger (id INTEGER);\nCREATE VIEW message AS SELECT 'first\n  it''s ledger\n  last' AS label;\nCREATE VIEW actual AS SELECT 'first\n  last' AS label FROM ledger;\n",
    )?;
    let text = impact(tmp.path(), "ledger").await?;
    assert!(
        text.contains("direct callers (1):") && text.contains("  actual ("),
        "{text}"
    );
    assert!(!text.contains("  message ("), "{text}");
    Ok(())
}

#[tokio::test]
async fn impact_keeps_single_character_calls() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("lib.rs"),
        "fn f() {}\nfn caller() { f(); }\n",
    )?;
    let text = impact(tmp.path(), "f").await?;
    assert!(text.contains("caller (function) lib.rs:2 d=1"), "{text}");
    Ok(())
}

#[tokio::test]
async fn impact_links_rust_test_attributes_without_marking_neighbors() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir(tmp.path().join("src"))?;
    fs::write(
        tmp.path().join("src/lib.rs"),
        r#"fn target() {}
#[test]
// Comment before another attribute.
#[ignore = "long test"]
fn direct() { target(); }
fn helper() { target(); }
#[tokio::test(flavor = "current_thread")]
async fn indirect() { helper(); }
#[test] fn same_line() { target(); }
// #[test]
fn ordinary() { target(); }
"#,
    )?;
    let text = impact(tmp.path(), "target").await?;
    let linked = text
        .split_once("linked tests (1):")
        .ok_or_else(|| text.clone())?
        .1
        .split_once("contracts (")
        .ok_or("missing contracts")?
        .0;
    assert!(linked.contains("direct (function) L5 d=1 direct"), "{text}");
    assert!(
        linked.contains("indirect (function) L8 d=2 indirect"),
        "{text}"
    );
    assert!(
        linked.contains("same_line (function) L9 d=1 direct"),
        "{text}"
    );
    assert!(
        !linked.contains("ordinary") && !linked.contains("helper"),
        "{text}"
    );
    Ok(())
}

#[tokio::test]
async fn impact_resolves_type_even_with_multiple_impl_blocks() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("lib.rs"),
        "pub struct Widget;\nimpl Widget {\n fn first() {}\n}\nimpl Widget {\n fn second() {}\n}\n",
    )?;
    for target in ["Widget", "lib.rs::Widget"] {
        let text = impact(tmp.path(), target).await?;
        assert!(
            text.contains("impact: Widget (struct) lib.rs:1-1"),
            "{text}"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn impact_distinguishes_literal_backslashes_from_directories() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir(tmp.path().join("back"))?;
    for name in [r"back\slash.rs", "back/slash.rs"] {
        fs::write(tmp.path().join(name), "fn target() {}\n")?;
    }
    let text = impact(tmp.path(), r"back\slash.rs::target").await?;
    assert!(
        text.contains(r"impact: target (function) back\slash.rs:1-1"),
        "{text}"
    );
    Ok(())
}

#[tokio::test]
async fn rust_literal_prefixes_and_lifetimes_are_not_single_letter_calls() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("lib.rs"),
        r#"fn a() {}
fn b() {}
fn c() {}
fn r() {}
fn bytes() { let _ = b"hi"; }
fn byte() { let _ = b'x'; }
fn cstr() { let _ = c"hi"; }
fn borrow<'a>(value: &'a str) -> &'a str { value }
fn raw_ident() { let r#type = 0; }
fn actual() { a(); b(); c(); r(); }
"#,
    )?;
    for target in ["b", "c", "a", "r"] {
        let text = impact(tmp.path(), target).await?;
        assert!(
            text.contains("direct callers (1):") && text.contains("actual (function)"),
            "{text}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn python_literal_prefixes_do_not_hide_real_single_letter_calls() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("calls.py"),
        r#"def f():
    return 42
def fr():
    return 43
def b():
    return 44
def literals():
    return f"hello", fr'''world''', b"quoted"
def actual():
    return f(), fr(), b()
"#,
    )?;
    for target in ["f", "fr", "b"] {
        let text = impact(tmp.path(), target).await?;
        assert!(
            text.contains("direct callers (1):") && text.contains("actual (function)"),
            "{text}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn raw_rust_calls_resolve_ordinary_declarations() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("lib.rs"),
        "fn target() {}\nfn caller() { r#target(); }\n",
    )?;
    for query in ["target", "r#target", "lib.rs::r#target"] {
        let text = impact(tmp.path(), query).await?;
        assert!(
            text.contains("direct callers (1):") && text.contains("caller (function) lib.rs:2"),
            "{query}: {text}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn raw_rust_declarations_resolve_ordinary_calls_but_not_foreign_aliases() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("lib.rs"), "pub fn r#target() {}\n")?;
    fs::write(tmp.path().join("other.rs"), "fn caller() { target(); }\n")?;
    fs::write(
        tmp.path().join("other.py"),
        "def unrelated():\n    target()\n",
    )?;
    for query in ["r#target", "target", "lib.rs::target"] {
        let text = impact(tmp.path(), query).await?;
        assert!(
            text.contains("direct callers (1):") && text.contains("caller (function) other.rs:1"),
            "{query}: {text}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn raw_rust_keywords_remain_callable_and_aliases_stay_local_to_rust() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("lib.rs"),
        "fn r#type() {}\nfn unrelated() { type Alias = u8; }\n",
    )?;
    fs::write(tmp.path().join("other.rs"), "fn caller() { r#type(); }\n")?;
    fs::write(tmp.path().join("other.py"), "def type():\n    pass\n")?;
    for query in ["r#type", "lib.rs::type"] {
        let text = impact(tmp.path(), query).await?;
        assert!(
            text.contains("direct callers (1):") && text.contains("caller (function) other.rs:1"),
            "{query}: {text}"
        );
    }
    let text = impact(tmp.path(), "other.py::r#type").await?;
    assert!(text.contains("Symbol 'r#type' not found"), "{text}");
    let text = impact(tmp.path(), "other.py::type").await?;
    assert!(text.contains("direct callers (0):"), "{text}");
    Ok(())
}

#[tokio::test]
async fn raw_rust_declarations_match_imports_without_aliasing_foreign_references() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("lib.rs"), "pub fn r#target() {}\n")?;
    fs::write(
        tmp.path().join("consumer.rs"),
        "use crate::target;\nfn caller() { target(); }\n",
    )?;
    fs::write(tmp.path().join("raw.rs"), "use crate::r#target;\n")?;
    fs::write(tmp.path().join("other.py"), "from other import target\n")?;
    let text = impact(tmp.path(), "target").await?;
    assert!(text.contains("caller (function) consumer.rs:2"), "{text}");
    assert!(
        text.contains("import consumer.rs:1 use crate::target;"),
        "{text}"
    );
    assert!(
        text.contains("import raw.rs:1 use crate::r#target;"),
        "{text}"
    );
    assert!(!text.contains("other.py"), "{text}");
    Ok(())
}

#[tokio::test]
async fn raw_rust_imports_and_signatures_do_not_reference_the_prefix() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("lib.rs"),
        "pub struct r;\npub struct Item;\n",
    )?;
    fs::write(
        tmp.path().join("consumer.rs"),
        "use crate::r#Item;\npub fn build() -> r#Item { r#Item }\n",
    )?;
    let text = impact(tmp.path(), "r").await?;
    assert!(text.contains("impact: r (struct)"), "{text}");
    assert!(!text.contains("consumer.rs"), "{text}");
    let text = impact(tmp.path(), "Item").await?;
    assert!(
        text.contains("import consumer.rs:1 use crate::r#Item;"),
        "{text}"
    );
    assert!(text.contains("public_api consumer.rs:2 build "), "{text}");
    let text = impact(tmp.path(), "build").await?;
    assert!(text.contains("type_declaration lib.rs:2 Item "), "{text}");
    assert!(!text.contains("type_declaration lib.rs:1 r "), "{text}");
    Ok(())
}

#[tokio::test]
async fn raw_rust_keywords_in_contracts_are_distinct_from_syntax() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("lib.rs"), "pub fn r#use() {}\n")?;
    fs::write(
        tmp.path().join("consumer.rs"),
        "use crate::r#use;\nuse crate::other;\n",
    )?;
    let text = impact(tmp.path(), "r#use").await?;
    assert!(
        text.contains("import consumer.rs:1 use crate::r#use;"),
        "{text}"
    );
    assert!(!text.contains("import consumer.rs:2"), "{text}");
    Ok(())
}

#[tokio::test]
async fn raw_rust_pub_identifier_does_not_publish_a_private_function() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("lib.rs"), "fn r#pub() {}\n")?;
    let text = impact(tmp.path(), "r#pub").await?;
    assert!(
        text.contains("impact: r#pub (function) lib.rs:1-1"),
        "{text}"
    );
    assert!(!text.contains("public_api"), "{text}");
    Ok(())
}

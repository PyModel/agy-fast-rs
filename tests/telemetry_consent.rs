//! The user can turn local telemetry off at any time, also while a server runs.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use agy_fast::runtime::mcp_server_core::{AgyFastServerOptions, create_agy_fast_server};
use agy_fast::utils::telemetry::{
    flush_background, is_telemetry_enabled, read_events, resolve_telemetry_paths,
};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn env_of(cache: &Path) -> HashMap<String, String> {
    let home = cache.join("home").to_string_lossy().into_owned();
    HashMap::from([
        (
            "AGY_FAST_CACHE_DIR".to_owned(),
            cache.to_string_lossy().into_owned(),
        ),
        ("HOME".to_owned(), home.clone()),
        ("USERPROFILE".to_owned(), home),
    ])
}

#[tokio::test]
async fn a_running_server_follows_the_saved_setting() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let workspace = tmp.path().join("workspace");
    let cache = tmp.path().join("cache");
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&cache)?;
    fs::write(workspace.join("a.rs"), "pub fn ok_fn() -> u32 { 7 }\n")?;
    let env = env_of(&cache);
    let paths = resolve_telemetry_paths(Some(&env)).ok_or("no telemetry paths")?;
    let server = create_agy_fast_server(AgyFastServerOptions {
        env: Some(env),
        ..AgyFastServerOptions::default()
    })?;
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "quick_outline", "arguments": { "cwd": workspace, "paths": ["a.rs"] } }
    })
    .to_string()
        + "\n";

    let steps = [("true", 1), ("false", 1), ("\"off\"", 1), ("true", 2)];
    for (saved, expected) in steps {
        let config = format!("{{\"telemetry\":{saved}}}");
        fs::write(cache.join("config.json"), config)?;
        let mut out = Vec::new();
        server.listen(request.as_bytes(), &mut out).await;
        assert!(String::from_utf8(out)?.contains("ok_fn"), "{saved}");
        flush_background(Duration::from_secs(5));
        let read = read_events(&paths);
        assert_eq!(read.events.len(), expected, "after {saved}");
        let dropped: u64 = read.events.iter().map(|event| event.dropped).sum();
        assert_eq!(dropped, 0, "an event that the user refused is not a loss");
    }
    Ok(())
}

/// `agy-fast config` shows the saved value for these, so recording must follow it too.
#[test]
fn a_value_that_is_not_a_flag_does_not_override_the_saved_setting() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut env = env_of(tmp.path());
    for (raw, saved, expected) in [
        ("disabled", "false", false),
        ("disabled", "true", true),
        ("on", "false", true),
        ("off", "true", false),
        ("", "false", false),
    ] {
        env.insert("AGY_FAST_TELEMETRY".to_owned(), raw.to_owned());
        let config = format!("{{\"telemetry\":{saved}}}");
        fs::write(tmp.path().join("config.json"), config)?;
        assert_eq!(
            is_telemetry_enabled(Some(&env)),
            expected,
            "variable {raw:?}, saved {saved}"
        );
    }
    Ok(())
}

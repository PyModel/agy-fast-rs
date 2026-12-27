//! `doctor` signals for `agy` CLI sessions that lose their MCP tools: large skill descriptions in
//! `<gemini>/antigravity-cli/skills`, and sessions that use `--cli` in place of MCP.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;

use agy_fast::phase2::benchmark::suggest::generate_tuning_recommendations_with_telemetry;
use agy_fast::phase2::installer::hygiene::{
    inspect_host_context_hygiene, inspect_host_context_hygiene_with_agy_version,
};
use agy_fast::phase2::telemetry::{
    SourceEvents, TelemetryFilter, TelemetrySource, summarize_sources,
};
use agy_fast::utils::telemetry::{
    ReadEventsResult, TELEMETRY_SCHEMA_VERSION, TelemetryEvent, resolve_telemetry_paths,
};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Writes skills below `store` and links them into `dir`, the way skill managers install them.
/// Windows needs a privilege for symlinks, so it gets plain directories.
fn install_skills(
    store: &Path,
    dir: &Path,
    count: usize,
    front_matter: &dyn Fn(usize) -> String,
) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    for i in 0..count {
        let name = format!("skill-{i:03}");
        let real = if cfg!(unix) {
            store.join(&name)
        } else {
            dir.join(&name)
        };
        fs::create_dir_all(&real)?;
        let body = "body text ".repeat(400);
        fs::write(
            real.join("SKILL.md"),
            format!("---\nname: {name}\n{}\n---\n\n{body}", front_matter(i)),
        )?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, dir.join(&name))?;
    }
    Ok(())
}

fn cli_skills(home: &Path) -> Value {
    inspect_host_context_hygiene(None, home, None)
        .get("cliSkills")
        .cloned()
        .unwrap_or(Value::Null)
}

fn cli_dir(home: &Path) -> std::path::PathBuf {
    home.join(".gemini").join("antigravity-cli").join("skills")
}

#[test]
fn description_size_decides_not_the_number_of_skills() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let line = |bytes: usize| move |_: usize| format!("description: {}", "d".repeat(bytes));

    let many_small = tmp.path().join("many-small");
    install_skills(
        &many_small.join("store"),
        &cli_dir(&many_small),
        300,
        &line(100),
    )?;
    let got = cli_skills(&many_small);
    assert_eq!(got["skills"], 300, "linked skills are seen: {got}");
    assert_eq!(got["descriptionBytes"], 30_000, "{got}");
    assert_eq!(got["mayHideMcpTools"], false, "{got}");

    let few_large = tmp.path().join("few-large");
    install_skills(
        &few_large.join("store"),
        &cli_dir(&few_large),
        60,
        &line(1_000),
    )?;
    let got = cli_skills(&few_large);
    assert_eq!(got["skills"], 60, "{got}");
    assert_eq!(got["descriptionBytes"], 60_000, "{got}");
    assert_eq!(got["mayHideMcpTools"], true, "{got}");

    // The same skills in `config/skills` leave the MCP tools alone.
    let shared = tmp.path().join("shared");
    install_skills(
        &shared.join("store"),
        &shared.join(".gemini").join("config").join("skills"),
        60,
        &line(1_000),
    )?;
    assert_eq!(cli_skills(&shared), Value::Null);
    Ok(())
}

#[test]
fn description_size_covers_folded_text_and_skips_other_keys_and_the_body() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let folded = |_: usize| {
        "description: >-\n  first line\n  second line\nlicense: MIT and a long text".to_owned()
    };
    install_skills(&home.join("store"), &cli_dir(&home), 1, &folded)?;
    let dir = cli_dir(&home);
    fs::create_dir_all(dir.join("no-front-matter"))?;
    fs::write(
        dir.join("no-front-matter").join("SKILL.md"),
        "# Title\n\ndescription: this is body text\n",
    )?;
    fs::create_dir_all(dir.join("not-a-skill"))?;
    let got = cli_skills(&home);
    assert_eq!(got["skills"], 2, "{got}");
    assert_eq!(
        got["descriptionBytes"],
        "first line".len() + "second line".len(),
        "{got}"
    );
    Ok(())
}

#[test]
fn a_scan_that_misses_description_text_reports_partial() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let long = tmp.path().join("long");
    let huge = |_: usize| format!("description: {}", "d".repeat(30_000));
    install_skills(&long.join("store"), &cli_dir(&long), 1, &huge)?;
    let got = cli_skills(&long);
    assert_eq!(got["partial"], true, "the front matter is cut: {got}");

    let plain = tmp.path().join("plain");
    install_skills(&plain.join("store"), &cli_dir(&plain), 1, &|_| {
        "description: short".to_owned()
    })?;
    fs::create_dir_all(cli_dir(&plain).join("no-skill-file"))?;
    fs::write(cli_dir(&plain).join("README.md"), "text")?;
    let got = cli_skills(&plain);
    assert_eq!(got["partial"], false, "other entries are normal: {got}");

    // The scan does not follow a linked `SKILL.md`, so it must say that it skipped one.
    #[cfg(unix)]
    {
        let linked = cli_dir(&plain).join("linked-file");
        fs::create_dir_all(&linked)?;
        std::os::unix::fs::symlink(
            plain.join("store").join("skill-000").join("SKILL.md"),
            linked.join("SKILL.md"),
        )?;
        let got = cli_skills(&plain);
        assert_eq!(got["skills"], 1, "{got}");
        assert_eq!(got["partial"], true, "{got}");
    }
    Ok(())
}

fn recommendation_ids(report: &Value) -> Vec<String> {
    generate_tuning_recommendations_with_telemetry(None, Some(report), None)
        .into_iter()
        .map(|r| r.id)
        .collect()
}

#[test]
fn doctor_recommends_a_fix_only_when_the_descriptions_are_too_large() {
    let report = |hides: bool| {
        json!({
            "targetDir": "/tmp/plugin",
            "hostHygiene": { "cliSkills": {
                "dir": "/tmp/gemini/antigravity-cli/skills", "skills": 60,
                "descriptionBytes": 60_000, "mayHideMcpTools": hides
            }}
        })
    };
    let id = "cli-skills-hide-mcp".to_owned();
    assert!(recommendation_ids(&report(true)).contains(&id));
    assert!(!recommendation_ids(&report(false)).contains(&id));
}

fn events(counts: &[(&str, &str, usize)]) -> Result<Vec<TelemetryEvent>, serde_json::Error> {
    counts
        .iter()
        .flat_map(|&(surface, tool, n)| std::iter::repeat_n((surface, tool), n))
        .map(|(surface, tool)| {
            serde_json::from_value(json!({
                "v": TELEMETRY_SCHEMA_VERSION, "ts_ms": 1_000, "surface": surface, "tool": tool, "ws": "w",
                "total_us": 5, "ok": true
            }))
        })
        .collect()
}

#[test]
fn a_store_with_cli_calls_but_hardly_any_mcp_calls_is_flagged() -> TestResult {
    let paths = resolve_telemetry_paths(None).ok_or("no telemetry paths")?;
    let flagged = |counts: &[(&str, &str, usize)]| -> Result<bool, Box<dyn std::error::Error>> {
        let store = SourceEvents {
            source: TelemetrySource {
                label: "~/.gemini".to_owned(),
                paths: paths.clone(),
            },
            read: ReadEventsResult {
                events: events(counts)?,
                ..ReadEventsResult::default()
            },
        };
        let sources = summarize_sources(&[store], &TelemetryFilter::default());
        let report = json!({ "targetDir": "/tmp/plugin", "telemetry": { "sources": sources } });
        Ok(recommendation_ids(&report).contains(&"mcp-tools-unused".to_owned()))
    };
    let starts = ("hook", "session_start", 50);
    assert!(flagged(&[
        starts,
        ("cli", "batch_search", 100),
        ("mcp", "batch_search", 2)
    ])?);
    assert!(flagged(&[starts, ("cli", "batch_search", 20)])?);
    assert!(
        !flagged(&[
            starts,
            ("cli", "batch_search", 20),
            ("mcp", "batch_search", 30)
        ])?,
        "a healthy mix"
    );
    assert!(!flagged(&[starts])?, "agy-fast was not used at all");
    assert!(
        !flagged(&[("hook", "session_start", 2), ("cli", "batch_search", 100)])?,
        "a few sessions, such as one swarm run, prove nothing"
    );
    Ok(())
}

#[test]
fn agy_1_6_2_clears_cli_skills_may_hide_mcp_tools_warning() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    install_skills(&home.join("store"), &cli_dir(&home), 60, &|_| {
        format!("description: {}", "d".repeat(1_000))
    })?;

    let got_161 = inspect_host_context_hygiene_with_agy_version(None, &home, None, Some("1.6.1"));
    assert_eq!(got_161["cliSkills"]["skills"], 60);
    assert_eq!(got_161["cliSkills"]["mayHideMcpTools"], true);

    let got_162 = inspect_host_context_hygiene_with_agy_version(None, &home, None, Some("1.6.2"));
    assert_eq!(got_162["cliSkills"]["skills"], 60);
    assert_eq!(got_162["cliSkills"]["descriptionBytes"], 60_000);
    assert_eq!(got_162["cliSkills"]["mayHideMcpTools"], false);
    Ok(())
}

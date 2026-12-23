//! Guards for earlier fixes. Each test fails when its fix is removed from the source.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use agy_fast::outliners::brace_scanner::is_regex_start_context;
use agy_fast::outliners::extract_symbols;
use agy_fast::phase2::benchmark::suggest::{
    TuningRecommendation, format_recommendations_markdown,
    generate_tuning_recommendations_with_telemetry,
};
use agy_fast::tools::batch_search::git::{tokenize_args, validate_readonly_git_args};
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::utils::error_hydrate::hydrate_error_context;
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use agy_fast::utils::exec_utils::parse_windows_code_page;
use agy_fast::utils::fuzzy_match::subsequence_cost;
use agy_fast::utils::output_filter::{
    FormatCompactCommandOutputParams, format_compact_command_output,
};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// An error message can name any file, and the context of that line goes to the model.
#[test]
fn the_context_of_an_error_never_shows_a_secret_file() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let context = |name: &str| -> Result<String, Box<dyn std::error::Error>> {
        fs::write(tmp.path().join(name), "MARKER_LINE\n")?;
        let log = format!("{name}:1:1: error: x\n");
        let shown = hydrate_error_context(&log, tmp.path(), 4000, None, None, None);
        Ok(shown.unwrap_or_default())
    };
    assert!(context("demo.rs")?.contains("MARKER_LINE"), "control");
    for name in [
        ".env",
        ".env.local",
        ".npmrc",
        ".netrc",
        ".pypirc",
        ".pgpass",
        ".git-credentials",
        "credentials.json",
        "Credentials.json",
        "id_rsa.txt",
        "id_ed25519.bak",
        "id_ecdsa.old",
        "server.pem",
        "server.key",
        "server.p12",
        "server.pfx",
    ] {
        let shown = context(name)?;
        assert!(!shown.contains("MARKER_LINE"), "{name}: {shown}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(tmp.path().join(".env"), tmp.path().join("linked.rs"))?;
        let shown = context("linked.rs")?;
        assert!(!shown.contains("MARKER_LINE"), "a link to .env: {shown}");
    }
    Ok(())
}

#[test]
fn a_git_query_keeps_an_empty_argument_and_paths_after_the_separator() -> TestResult {
    assert_eq!(
        tokenize_args("log --grep '' -n 1")?,
        ["log", "--grep", "", "-n", "1"]
    );
    assert_eq!(tokenize_args(r#"log --author="""#)?, ["log", "--author="]);
    assert_eq!(tokenize_args("  status   --short ")?, ["status", "--short"]);

    // After `--` an argument is a path, also when it looks like a forbidden flag.
    let args = validate_readonly_git_args("log -- --output=notes.txt")?;
    assert_eq!(args.last().map(String::as_str), Some("--output=notes.txt"));
    assert!(validate_readonly_git_args("log --output=notes.txt").is_err());
    assert!(validate_readonly_git_args("log -- a ; rm b").is_err());
    Ok(())
}

#[test]
fn a_slash_after_a_property_named_like_a_keyword_divides() {
    for (line, is_regex) in [
        ("obj.await / 2", false),
        ("1..await / 2", false),
        ("[...await /re/]", true),
        ("await /re/", true),
    ] {
        let slash = line.find('/').unwrap_or_default();
        assert_eq!(is_regex_start_context(line, slash, 0), is_regex, "{line}");
    }

    // A division that is read as a regex hides the brace before the next slash.
    let source =
        "function first() {\n  if (x) { y = 1..await / 2; } z = 3 / 4;\n}\nfunction second() {}\n";
    let ends: Vec<_> = extract_symbols("a.js", source)
        .iter()
        .map(|s| (s.name.clone(), s.end_line))
        .collect();
    assert_eq!(ends, [("first".to_string(), 3), ("second".to_string(), 4)]);
}

/// A pattern applies to each line, but the search reads whole files for speed. There, `\A` and
/// `\z` would match only at the start and at the end of the file.
#[tokio::test]
async fn a_text_anchor_matches_in_every_line() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("a.txt"), "other\nneedle two\nother\n")?;
    for pattern in [r"\Aneedle", r"two\z"] {
        let query = json!({"queries": [{"type": "regex", "pattern": pattern}]});
        let args = query.as_object().ok_or("no object")?.clone();
        let result = run_batch_search(&args, tmp.path()).await;
        assert!(result.text.contains("needle two"), "{pattern}: {result:?}");
    }
    Ok(())
}

#[test]
fn a_word_of_one_letter_counts_as_a_word_start() {
    let cost = |path| subsequence_cost("fc", path);
    assert!(cost("foo_c").is_some());
    assert!(cost("foo_c") < cost("fooxc"));
    assert!(cost("foo_c.rs") < cost("fooxc.rs"));
}

/// A non-ASCII letter directly before the number does not hide it.
#[test]
fn a_code_page_is_found_after_a_non_ascii_letter() {
    assert_eq!(
        parse_windows_code_page("Active code page: 1252"),
        Some("windows-1252")
    );
    assert_eq!(
        parse_windows_code_page("\u{6d3b}\u{52a8}\u{4ee3}\u{7801}\u{9875}936"),
        Some("gb18030")
    );
    assert_eq!(parse_windows_code_page("Active code page: 65001"), None);
}

#[test]
fn the_advisor_does_not_suggest_what_is_already_set() {
    let has_advice = |loading: &str| {
        let report = json!({"toolLoading": {"effective": loading, "acpEagerRisk": true}});
        generate_tuning_recommendations_with_telemetry(None, Some(&report), None)
            .iter()
            .any(|r| r.id == "acp-tool-loading-lazy")
    };
    assert!(has_advice("eager"));
    assert!(!has_advice("lazy"));
}

#[test]
fn the_advisor_says_which_shell_a_quoted_target_needs() {
    let shown = |command: &str| {
        format_recommendations_markdown(&[TuningRecommendation {
            id: "x".into(),
            severity: "info".into(),
            evidence: "x".into(),
            command: command.into(),
            rationale: "x".into(),
        }])
    };
    assert!(shown("agy-fast install --target 'C:/a b'").contains("PowerShell"));
    assert!(!shown("agy-fast install --target \"/a b\"").contains("PowerShell"));
}

#[test]
fn a_failed_command_folds_repeated_log_lines() {
    use std::fmt::Write as _;
    let mut stdout = String::new();
    for i in 0..60 {
        let _ = writeln!(stdout, "[worker] processed job {i} in {}ms", i + 7);
    }
    stdout.push_str("error: the last job failed\n");
    let shown = format_compact_command_output(&FormatCompactCommandOutputParams {
        stdout,
        stderr: String::new(),
        exit_code: Some(1),
        signal: None,
        timed_out: false,
        error: None,
        max_chars: 20_000,
    });
    assert!(shown.contains("similar lines)"), "{shown}");
    assert!(shown.contains("the last job failed"), "{shown}");
    assert!(shown.matches("processed job").count() < 30, "{shown}");
}

/// A script that reads the version must not take a lost line for success.
#[test]
fn a_version_that_nobody_can_read_is_an_error() -> TestResult {
    let run = |stdout: Stdio| {
        Command::new(Path::new(env!("CARGO_BIN_EXE_agy-fast-mcp")))
            .arg("--version")
            .stdout(stdout)
            .stderr(Stdio::null())
            .status_busy_retry()
    };
    assert!(run(Stdio::null())?.success(), "control");
    let (reader, writer) = std::io::pipe()?;
    drop(reader);
    assert!(!run(writer.into())?.success());
    Ok(())
}

/// A search leaves out the files that `git status` leaves out.
#[test]
fn a_search_uses_the_global_ignore_file_of_the_git_configuration() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let (home, repo) = (tmp.path().join("home"), tmp.path().join("repo"));
    fs::create_dir_all(repo.join(".git").join("info"))?;
    fs::create_dir_all(&home)?;
    fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/main\n")?;
    fs::write(repo.join("a.bak"), "needle_x\n")?;
    fs::write(repo.join("a.txt"), "needle_x\n")?;
    fs::write(home.join("global-ignore"), "*.bak\n")?;
    let search = || -> Result<String, Box<dyn std::error::Error>> {
        let out = Command::new(Path::new(env!("CARGO_BIN_EXE_agy-fast-mcp")))
            .args(["--cli", "search", "--text", "needle_x"])
            .current_dir(&repo)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("AGY_FAST_TELEMETRY", "0")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("GIT_CONFIG_GLOBAL")
            .output()?;
        assert!(out.status.success(), "{:?}", out.status);
        Ok(String::from_utf8(out.stdout)?)
    };
    let before = search()?;
    assert!(
        before.contains("a.bak") && before.contains("a.txt"),
        "{before}"
    );
    fs::write(
        home.join(".gitconfig"),
        "[core]\n\texcludesFile = ~/global-ignore\n",
    )?;
    let after = search()?;
    assert!(
        !after.contains("a.bak") && after.contains("a.txt"),
        "{after}"
    );
    // Git uses the default file when an optional file is missing, and only then.
    let default = home.join(".config").join("git");
    fs::create_dir_all(&default)?;
    fs::write(default.join("ignore"), "*.txt\n")?;
    for (value, hidden, shown) in [
        (":(optional)~/global-ignore", "a.bak", "a.txt"),
        (":(optional)~/missing", "a.txt", "a.bak"),
        (":(optional)", "a.txt", "a.bak"),
    ] {
        fs::write(
            home.join(".gitconfig"),
            format!("[core]\n\texcludesFile = {value}\n"),
        )?;
        let found = search()?;
        assert!(
            !found.contains(hidden) && found.contains(shown),
            "{value}: {found}"
        );
    }
    fs::write(
        home.join(".gitconfig"),
        "[core]\n\texcludesFile = ~/missing\n",
    )?;
    let found = search()?;
    assert!(
        found.contains("a.bak") && found.contains("a.txt"),
        "{found}"
    );
    fs::write(
        home.join(".gitconfig"),
        "[core]\n\texcludesFile = ~/global-ignore\n",
    )?;
    #[cfg(unix)]
    {
        fs::rename(home.join("global-ignore"), home.join("real-ignore"))?;
        std::os::unix::fs::symlink(home.join("real-ignore"), home.join("global-ignore"))?;
        let linked = search()?;
        assert!(
            !linked.contains("a.bak") && linked.contains("a.txt"),
            "{linked}"
        );
    }
    Ok(())
}

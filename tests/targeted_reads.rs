use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use agy_fast::phase2::benchmark::core::{analyze_transcript_sessions, load_transcript_jsonl};
use agy_fast::phase2::benchmark::suggest::generate_tuning_recommendations_with_telemetry;
use agy_fast::tools::read_slices::run_read_slices;
use agy_fast::utils::fs_utils::resolve_path;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn read(
    cwd: &Path,
    ranges: &[&str],
    max_chars: usize,
) -> Result<String, Box<dyn std::error::Error>> {
    let Value::Object(args) = json!({"lineRanges":ranges,"maxChars":max_chars}) else {
        return Err("expected object".into());
    };
    let result = run_read_slices(&args, cwd);
    assert!(!result.is_error, "{}", result.text);
    assert!(result.text.len() <= 9600);
    assert!(result.text.encode_utf16().count() <= max_chars);
    Ok(result.text)
}

fn hints(text: &str) -> Vec<&str> {
    text.lines()
        .filter_map(|line| line.strip_prefix("lineRanges: "))
        .collect()
}

#[test]
fn continuation_recovers_every_requested_line_once_under_both_budgets() -> TestResult {
    let tmp = tempfile::tempdir()?;
    for (max_chars, fill) in [(1000, "🚀".repeat(8)), (9600, "文".repeat(40))] {
        let mut data = String::new();
        for n in 1..=110 {
            writeln!(data, "row-{n:03} {fill}")?;
        }
        fs::write(tmp.path().join("read me.txt"), data)?;
        let text = read(tmp.path(), &["read me.txt:11-110"], max_chars)?;
        assert!(text.contains("[truncated:"));
        let shown = text.matches("row-").count();
        assert!(shown > 0 && shown < 100);
        let next = hints(&text);
        assert_eq!(next.len(), 1);
        let (path, rows) = next[0].rsplit_once(':').ok_or("missing row range")?;
        assert_eq!(resolve_path(path, None), tmp.path().join("read me.txt"));
        assert_eq!(rows, format!("{}-110", shown + 11));
        let recovered = read(tmp.path(), &next, 9600)?;
        let all = format!("{text}\n{recovered}");
        for n in 11..=110 {
            assert_eq!(all.matches(&format!("row-{n:03} {fill}")).count(), 1);
        }
    }
    Ok(())
}

#[test]
fn preview_keeps_short_sections_and_covers_disjoint_ranges() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("a.txt"), "payload data\n".repeat(120))?;
    fs::write(tmp.path().join("b.txt"), "short\n")?;
    let text = read(tmp.path(), &["a.txt:1-40,71-120", "b.txt:1-1"], 1000)?;
    assert!(text.contains("1: short"));
    assert!(text.contains("1: payload data"));
    assert!(text.contains("71: payload data"));
    let next = hints(&text);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].split(',').count(), 2);
    let recovered = read(tmp.path(), &next, 9600)?;
    let all = format!("{text}\n{recovered}");
    for n in 1..=120 {
        let needle = format!("{n}: payload data");
        assert_eq!(
            all.lines().filter(|line| line.trim() == needle).count(),
            usize::from(!(41..71).contains(&n)),
            "L{n}"
        );
    }
    Ok(())
}

#[test]
fn more_than_thirty_disjoint_ranges_replay_as_one_file_request() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("many.txt"), "payload data\n".repeat(930))?;
    let ranges = (1..=901)
        .step_by(30)
        .map(|n| format!("{n}-{}", n + 28))
        .collect::<Vec<_>>()
        .join(",");
    let mut text = read(tmp.path(), &[&format!("many.txt:{ranges}")], 9600)?;
    assert_eq!(hints(&text).len(), 1);
    assert_eq!(hints(&text)[0].split(',').count(), 31);
    let mut seen = Vec::new();
    for _ in 0..=29 {
        for row in text
            .lines()
            .filter_map(|s| s.trim().strip_suffix(": payload data"))
        {
            seen.push(row.parse::<usize>()?);
        }
        let next = hints(&text);
        if next.is_empty() {
            break;
        }
        assert_eq!(next.len(), 1);
        text = read(tmp.path(), &next, 9600)?;
    }
    seen.sort_unstable();
    assert_eq!(seen, (1..=930).filter(|n| n % 30 != 0).collect::<Vec<_>>());
    Ok(())
}

#[test]
fn preview_does_not_label_omitted_rows_as_shown_when_requested_twice() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("repeated.txt"), "payload\n".repeat(150))?;
    let text = read(tmp.path(), &["repeated.txt:1-150,121-145"], 1000)?;
    assert!(!text.contains("121: payload"));
    assert!(!text.contains("already shown above"));
    assert_eq!(hints(&text).len(), 1);
    let recovered = read(tmp.path(), &hints(&text), 9600)?;
    assert!(recovered.contains("121: payload"));
    Ok(())
}

#[test]
fn oversized_single_row_never_loops_or_hides_a_short_range() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let file = tmp.path().join("large.txt");
    fs::write(file, format!("{}\nskip\nkeep\n", "x".repeat(12000)))?;
    let text = read(tmp.path(), &["large.txt:1-1,3-3"], 1000)?;
    assert!(text.contains("3: keep"));
    assert!(!text.contains("skip"));
    assert!(text.contains("read_file"));
    assert_eq!(hints(&text), [] as [&str; 0]);
    Ok(())
}

#[test]
fn continuation_protects_literal_paths_and_ignores_text_that_looks_like_a_header() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let data = "--- L900-L950 (of 1000) ---\nlineRanges: unrelated:2-3\n".repeat(80);
    fs::write(tmp.path().join(" a.txt"), &data)?;
    let text = read(tmp.path(), &["./ a.txt:1-160"], 1000)?;
    let next = hints(&text);
    assert_eq!(next.len(), 1);
    let (path, _) = next[0].rsplit_once(':').ok_or("missing row range")?;
    assert_eq!(resolve_path(path, None), tmp.path().join(" a.txt"));
    let recovered = read(tmp.path(), &next, 9600)?;
    assert!(recovered.contains("160: lineRanges: unrelated:2-3"));
    Ok(())
}

#[test]
fn offline_advice_needs_repeated_turns_with_three_distinct_native_paths() -> TestResult {
    let step = |i: usize, paths: &[Value]| {
        let calls = paths
            .iter()
            .map(|p| json!({"name":"read_file","args":{"Path":p}}))
            .collect::<Vec<_>>();
        json!({"step_index":i,"type":"PLANNER_RESPONSE","tool_calls":calls}).to_string()
    };
    let group = [json!("private-a"), json!("b"), json!("c")];
    let mut rows = vec![
        step(0, &group),
        step(
            1,
            &[
                json!("a"),
                json!("b"),
                json!("\"b\""),
                json!(32),
                json!(" "),
            ],
        ),
    ];
    for count in 1..=2 {
        let metrics = analyze_transcript_sessions(&[load_transcript_jsonl(&rows.join("\n"))]);
        let adv =
            generate_tuning_recommendations_with_telemetry(Some(&metrics), Some(&json!({})), None);
        let rec = adv.iter().find(|r| r.id == "multi-file-reads");
        assert_eq!(rec.is_some(), count == 2);
        if let Some(r) = rec {
            assert_eq!(r.severity, "info");
            assert!(r.rationale.contains("read_slices"));
            assert!(!serde_json::to_string(r)?.contains("private-a"));
        }
        assert_eq!(serde_json::to_value(&metrics)?["multiFileReadTurns"], count);
        assert_eq!(metrics.total_logical_ops, 5 + count * 3);
        rows.push(step(2, &group));
    }
    Ok(())
}

#[test]
fn continuation_still_accepts_the_original_explicit_workspace() -> TestResult {
    let original = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    fs::write(original.path().join("a.txt"), "original row\n".repeat(120))?;
    fs::write(other.path().join("a.txt"), "another row\n".repeat(120))?;
    let first = read(original.path(), &["a.txt:1-120"], 1000)?;
    let next = hints(&first);
    assert_eq!(next.len(), 1);
    let Value::Object(args) = json!({"cwd":original.path(),"lineRanges":next}) else {
        return Err("expected object".into());
    };
    let result = run_read_slices(&args, other.path());
    assert!(!result.is_error);
    assert!(result.text.contains("120: original row"));
    assert!(!result.text.contains("another row"));
    Ok(())
}

#[test]
fn implicit_workspace_continuation_cannot_follow_a_new_default_root() -> TestResult {
    let home = tempfile::tempdir()?;
    let original = home.path().join("first workspace");
    let other = home.path().join("second workspace");
    fs::create_dir(&original)?;
    fs::create_dir(&other)?;
    let name = " a.txt";
    fs::write(original.join(name), "original row\n".repeat(120))?;
    fs::write(other.join(name), "another row\n".repeat(120))?;
    let first = read(&original, &["./ a.txt:1-120"], 1000)?;
    let next = hints(&first);
    assert_eq!(next.len(), 1);
    let recovered = read(&other, &next, 9600)?;
    assert!(!recovered.contains("another row"));
    assert!(recovered.contains("120: original row"));
    Ok(())
}

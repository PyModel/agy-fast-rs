use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{
    CorpusRefreshResult, DashboardTimeWindow, RACY_WINDOW, TranscriptCorpusCache,
    system_time_to_epoch_ns,
};

/// Fixed file mtime; every scan below states its own clock relative to it.
const MTIME_SECS: u64 = 1_700_000_000;

fn planner_line(input_tokens: u64) -> String {
    format!(
        "{{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\
         \"created_at\":\"2026-12-19T12:00:00Z\",\"input_tokens\":{input_tokens},\
         \"cache_read_tokens\":0,\"output_tokens\":1}}\n"
    )
}

fn write_at_fixed_mtime(path: &Path, body: &str) -> std::io::Result<()> {
    fs::write(path, body)?;
    File::options()
        .write(true)
        .open(path)?
        .set_modified(UNIX_EPOCH + Duration::from_secs(MTIME_SECS))
}

/// Scan with the clock at the fixed mtime plus `offset_ns` (negative: mtime in the future).
fn refresh_at(
    cache: &mut TranscriptCorpusCache,
    roots: &[PathBuf],
    offset_ns: i128,
) -> CorpusRefreshResult {
    let mtime_ns = i128::from(MTIME_SECS) * 1_000_000_000;
    let now_ns = u128::try_from(mtime_ns + offset_ns).unwrap_or(0);
    cache.refresh_corpus_with_clock(roots, DashboardTimeWindow::default(), None, &|| now_ns)
}

fn one_transcript() -> std::io::Result<(tempfile::TempDir, PathBuf, Vec<PathBuf>)> {
    let dir = tempfile::tempdir()?;
    let sdir = dir.path().join("sess-a");
    fs::create_dir_all(&sdir)?;
    let path = sdir.join("transcript.jsonl");
    let roots = vec![dir.path().to_path_buf()];
    Ok((dir, path, roots))
}

fn racy_window_ns() -> i128 {
    i128::try_from(RACY_WINDOW.as_nanos()).unwrap_or(i128::MAX)
}

/// A refresh can read a file while a writer is still filling it, yet see
/// the metadata the finished write leaves behind (seen on Windows CI). The
/// cache must not trust that read: a later refresh has to parse the file
/// again even though its length and mtime have not changed since.
#[test]
fn recently_modified_file_is_parsed_again_with_unchanged_metadata() -> std::io::Result<()> {
    let (_dir, path, roots) = one_transcript()?;
    let mut cache = TranscriptCorpusCache::new();
    let just_written = racy_window_ns() - 1;

    write_at_fixed_mtime(&path, &planner_line(100))?;
    let first = refresh_at(&mut cache, &roots, just_written);
    assert_eq!(first.sessions.len(), 1);

    // Same length, same mtime, different content: what a torn read leaves.
    write_at_fixed_mtime(&path, &planner_line(200))?;
    let second = refresh_at(&mut cache, &roots, just_written);
    let expected = refresh_at(&mut TranscriptCorpusCache::new(), &roots, just_written);
    assert_eq!(second.progress.files_parsed, 1);
    assert_eq!(second.sessions, expected.sessions);
    assert_ne!(second.sessions, first.sessions);
    assert!(second.changed);
    Ok(())
}

/// An mtime later than the scan clock (a write during a slow scan, or clock
/// skew) is never proof that the file has been quiet.
#[test]
fn mtime_later_than_the_scan_clock_is_not_trusted() -> std::io::Result<()> {
    let (_dir, path, roots) = one_transcript()?;
    let mut cache = TranscriptCorpusCache::new();
    let far_future = -10 * racy_window_ns();

    write_at_fixed_mtime(&path, &planner_line(100))?;
    let first = refresh_at(&mut cache, &roots, far_future);
    write_at_fixed_mtime(&path, &planner_line(200))?;
    let second = refresh_at(&mut cache, &roots, far_future);
    assert_eq!(second.progress.files_parsed, 1);
    assert_ne!(second.sessions, first.sessions);
    Ok(())
}

/// A file read at least `RACY_WINDOW` after its mtime is trusted on length
/// and mtime alone, and parsing a file again without a different result is
/// not a change.
#[test]
fn settled_file_is_cached_and_reparse_without_new_content_is_not_a_change() -> std::io::Result<()> {
    let (_dir, path, roots) = one_transcript()?;
    let mut cache = TranscriptCorpusCache::new();
    let just_written = racy_window_ns() - 1;

    write_at_fixed_mtime(&path, &planner_line(100))?;
    let first = refresh_at(&mut cache, &roots, just_written);
    assert!(first.changed);
    let again = refresh_at(&mut cache, &roots, just_written);
    assert_eq!(again.progress.files_parsed, 1);
    assert!(!again.changed);

    let settled = refresh_at(&mut cache, &roots, racy_window_ns());
    assert_eq!(settled.progress.files_parsed, 1);
    assert!(!settled.changed);
    let cached = refresh_at(&mut cache, &roots, racy_window_ns());
    assert_eq!(cached.progress.files_parsed, 0);
    assert_eq!(cached.progress.files_cached, 1);
    assert!(!cached.changed);
    assert_eq!(cached.sessions, first.sessions);
    Ok(())
}

#[test]
fn public_refresh_uses_the_system_clock() -> std::io::Result<()> {
    let (_dir, path, roots) = one_transcript()?;
    write_at_fixed_mtime(&path, &planner_line(100))?;
    let mut cache = TranscriptCorpusCache::new();
    let window = DashboardTimeWindow::default();
    assert!(SystemTime::now() > UNIX_EPOCH + Duration::from_secs(MTIME_SECS + 2));
    assert_eq!(
        cache
            .refresh_corpus(&roots, window, None)
            .progress
            .files_parsed,
        1
    );
    assert_eq!(
        cache
            .refresh_corpus(&roots, window, None)
            .progress
            .files_cached,
        1
    );
    Ok(())
}

#[test]
fn brain_root_discovery_cache_skips_rewalk_and_tracks_live_changes() -> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let brain = tmp.path().join("brain");
    let s1 = brain.join("sess-1");
    fs::create_dir_all(&s1)?;
    let tx1 = s1.join("transcript.jsonl");
    write_at_fixed_mtime(&tx1, &planner_line(100))?;

    let roots = vec![brain.clone()];
    let mut discovery = super::CorpusDiscoveryCache::default();
    let mut cache = TranscriptCorpusCache::new();
    let now_settled = u128::from(MTIME_SECS + 100) * 1_000_000_000;
    // Ensure brain dir mtime is settled relative to now_settled.
    let brain_mtime_ns = fs::metadata(&brain)?
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let clock = brain_mtime_ns.max(now_settled) + RACY_WINDOW.as_nanos() + 1_000_000_000;

    let d1 = discovery.discover(&roots, clock);
    assert!(!d1.used_cache, "initial walk must populate cache");
    assert_eq!(d1.files.len(), 1);
    let (r1, stale1) =
        cache.refresh_from_discovered(&d1, DashboardTimeWindow::default(), None, true, &|| clock);
    assert!(!stale1);
    assert!(r1.changed);
    assert_eq!(r1.sessions.len(), 1);

    // Second discovery hits cache and unchanged refresh skips session cloning.
    let d2 = discovery.discover(&roots, clock);
    assert!(d2.used_cache, "settled brain root should hit cache");
    let (r2, stale2) =
        cache.refresh_from_discovered(&d2, DashboardTimeWindow::default(), None, false, &|| clock);
    assert!(!stale2);
    assert!(!r2.changed);
    assert!(
        r2.sessions.is_empty(),
        "unchanged poll with build_sessions_if_unchanged=false must skip cloning"
    );

    // Appending to an existing transcript is detected immediately despite cached walk.
    fs::write(&tx1, format!("{}{}", planner_line(100), planner_line(250)))?;
    let (r3, stale3) =
        cache.refresh_from_discovered(&d2, DashboardTimeWindow::default(), None, false, &|| clock);
    assert!(!stale3);
    assert!(r3.changed);
    assert_eq!(r3.sessions.len(), 1);

    // Creating an empty session dir changes brain mtime (or resyncs), and adding a transcript
    // inside that pending dir later is discovered without a full re-walk.
    let s2 = brain.join("sess-2");
    fs::create_dir_all(&s2)?;
    discovery.invalidate();
    let clock2 = fs::metadata(&brain)?
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(clock, |d| d.as_nanos())
        + RACY_WINDOW.as_nanos()
        + 1_000_000_000;
    let d3 = discovery.discover(&roots, clock2);
    assert!(!d3.used_cache);
    assert_eq!(d3.files.len(), 1);

    // Now add transcript inside pending sess-2 without modifying brain's mtime.
    let logs2 = s2.join(".system_generated").join("logs");
    fs::create_dir_all(&logs2)?;
    fs::write(logs2.join("transcript.jsonl"), planner_line(300))?;
    let d4 = discovery.discover(&roots, clock2);
    assert!(d4.used_cache, "pending session dir probed on cache hit");
    assert_eq!(d4.files.len(), 2, "newly created transcript discovered");

    // Deleting a cached transcript flags discovery_stale so caller invalidates immediately.
    fs::remove_file(&tx1)?;
    let (_, stale5) =
        cache.refresh_from_discovered(&d4, DashboardTimeWindow::default(), None, false, &|| clock2);
    assert!(
        stale5,
        "deleted cached transcript must flag discovery_stale"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn cached_discovery_rejects_out_of_root_symlink_redirect_even_with_same_len_and_mtime()
-> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let brain = tmp.path().join("brain");
    let s1 = brain.join("sess-1");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&s1)?;
    fs::create_dir_all(&outside)?;

    let tx1 = s1.join("transcript.jsonl");
    let secret = outside.join("secret.jsonl");
    // Same byte length and same fixed mtime to prove inode/containment catches redirect.
    write_at_fixed_mtime(&tx1, &planner_line(100))?;
    write_at_fixed_mtime(&secret, &planner_line(999))?;

    let roots = vec![brain.clone()];
    let mut discovery = super::CorpusDiscoveryCache::default();
    let mut cache = TranscriptCorpusCache::new();
    let brain_mtime_ns = fs::metadata(&brain)?
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let clock = brain_mtime_ns.max(u128::from(MTIME_SECS + 100) * 1_000_000_000)
        + RACY_WINDOW.as_nanos()
        + 1_000_000_000;

    let d1 = discovery.discover(&roots, clock);
    let (r1, stale1) =
        cache.refresh_from_discovered(&d1, DashboardTimeWindow::default(), None, true, &|| clock);
    assert!(!stale1);
    assert_eq!(r1.sessions.len(), 1);
    assert_eq!(r1.sessions[0].turns[0].input_tokens, 100);

    // Redirect tx1 outside brain without modifying brain's directory mtime.
    fs::remove_file(&tx1)?;
    std::os::unix::fs::symlink(&secret, &tx1)?;

    let d2 = discovery.discover(&roots, clock);
    assert!(d2.used_cache, "brain mtime unchanged -> cached listing hit");
    let (r2, stale2) =
        cache.refresh_from_discovered(&d2, DashboardTimeWindow::default(), None, true, &|| clock);
    assert!(
        stale2,
        "out-of-root symlink redirect must invalidate cached discovery"
    );
    assert!(
        r2.sessions.is_empty(),
        "out-of-root symlink target must never be parsed or served: {:?}",
        r2.sessions
    );

    // Cross-root redirect (into a second configured root's excluded scratch dir) and
    // in-root symlink alias to another session must also invalidate cached discovery.
    let brain2 = tmp.path().join("host2").join("brain");
    let scratch2 = brain2.join("scratch");
    let s2 = brain.join("sess-2");
    fs::create_dir_all(&scratch2)?;
    fs::create_dir_all(&s2)?;
    let tx2 = s2.join("transcript.jsonl");
    write_at_fixed_mtime(&scratch2.join("hidden.jsonl"), &planner_line(555))?;
    write_at_fixed_mtime(&tx2, &planner_line(222))?;
    fs::remove_file(&tx1)?;
    write_at_fixed_mtime(&tx1, &planner_line(100))?;

    let mut disc2 = super::CorpusDiscoveryCache::default();
    let mut cache2 = TranscriptCorpusCache::new();
    let multi_roots = vec![brain.clone(), brain2];
    let clock_m = fs::metadata(&brain)?
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(clock, |d| d.as_nanos())
        + RACY_WINDOW.as_nanos()
        + 1_000_000_000;
    let dm1 = disc2.discover(&multi_roots, clock_m);
    let _ =
        cache2.refresh_from_discovered(&dm1, DashboardTimeWindow::default(), None, true, &|| {
            clock_m
        });
    fs::remove_file(&tx1)?;
    std::os::unix::fs::symlink(scratch2.join("hidden.jsonl"), &tx1)?;
    let dm2 = disc2.discover(&multi_roots, clock_m);
    assert!(dm2.used_cache);
    let (rm2, stale_cross) =
        cache2.refresh_from_discovered(&dm2, DashboardTimeWindow::default(), None, true, &|| {
            clock_m
        });
    assert!(
        stale_cross,
        "cross-root redirect must invalidate cached discovery"
    );
    assert!(
        rm2.sessions
            .iter()
            .all(|s| s.turns.iter().all(|t| t.input_tokens != 555)),
        "excluded cross-root target must never be parsed"
    );

    // In-root symlink alias to another session must also invalidate cached discovery without
    // double-counting the aliased session's tokens.
    fs::remove_file(&tx1)?;
    std::os::unix::fs::symlink(&tx2, &tx1)?;
    let (rm_alias, stale_alias) =
        cache2.refresh_from_discovered(&dm2, DashboardTimeWindow::default(), None, true, &|| {
            clock_m
        });
    assert!(
        stale_alias,
        "in-root symlink alias to another session must invalidate cached discovery"
    );
    let turns_222: usize = rm_alias
        .sessions
        .iter()
        .flat_map(|s| s.turns.iter())
        .filter(|t| t.input_tokens == 222)
        .count();
    assert_eq!(
        turns_222, 1,
        "aliased transcript must not double-count session tokens"
    );

    // Replacing a cached regular file with a directory (non-regular) must be skipped and
    // flag discovery_stale without attempting to open it.
    fs::remove_file(&tx1)?;
    fs::create_dir(&tx1)?;
    let (_, stale_dir) =
        cache2.refresh_from_discovered(&dm2, DashboardTimeWindow::default(), None, true, &|| {
            clock_m
        });
    assert!(
        stale_dir,
        "non-regular replacement must invalidate cached discovery"
    );
    Ok(())
}

#[test]
fn monotonic_since_narrowing_reuses_empty_and_non_straddling_sessions() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let make_sess = |name: &str, body: &str| -> std::io::Result<()> {
        let sdir = dir.path().join(name);
        fs::create_dir_all(&sdir)?;
        write_at_fixed_mtime(&sdir.join("transcript.jsonl"), body)
    };

    // t0 = 2026-12-19T12:00:00Z (1_797_681_600_000 ms)
    // t1 = 2026-12-19T12:01:00Z (+60s)
    // t2 = 2026-12-19T12:05:00Z (+5m)
    let t0 = 1_797_681_600_000_i64;
    let t1 = t0 + 60_000;

    // 1) Old session strictly before t0 -> Empty at t0 and still Empty at t1.
    make_sess(
        "sess-old",
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
         \"created_at\":\"2026-12-19T11:00:00Z\",\"input_tokens\":50,\"cache_read_tokens\":0,\"output_tokens\":5}\n",
    )?;
    // 2) Recent session whose earliest step (including USER_INPUT) is at t2 >= t1.
    make_sess(
        "sess-new",
        "{\"step_index\":0,\"type\":\"USER_INPUT\",\"content\":\"hi\",\"created_at\":\"2026-12-19T12:05:00Z\"}\n\
         {\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
         \"created_at\":\"2026-12-19T12:05:02Z\",\"input_tokens\":100,\"cache_read_tokens\":0,\"output_tokens\":10}\n",
    )?;
    // 3) Straddling session: USER_INPUT at t0+10s (< t1), PLANNER_RESPONSE at t2 (>= t1).
    //    Narrowing to t1 drops that USER_INPUT, so it MUST re-parse instead of hitting cache.
    make_sess(
        "sess-straddle",
        "{\"step_index\":0,\"type\":\"USER_INPUT\",\"content\":\"early\",\"created_at\":\"2026-12-19T12:00:10Z\"}\n\
         {\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-hydrogen-high\",\
         \"created_at\":\"2026-12-19T12:05:10Z\",\"input_tokens\":200,\"cache_read_tokens\":0,\"output_tokens\":20}\n",
    )?;

    let roots = vec![dir.path().to_path_buf()];
    let settled_clock = u128::from(MTIME_SECS) * 1_000_000_000 + RACY_WINDOW.as_nanos() + 1_000;
    let mut cache = TranscriptCorpusCache::new();

    let w0 = DashboardTimeWindow {
        since_ms: Some(t0),
        until_ms: None,
        days: Some(7),
    };
    let r0 = cache.refresh_corpus_with_clock(&roots, w0, None, &|| settled_clock);
    assert_eq!(r0.progress.files_parsed, 3);
    assert_eq!(r0.progress.files_cached, 0);
    assert_eq!(r0.sessions.len(), 2);
    let new_arc_before = r0
        .sessions
        .iter()
        .find(|s| s.session_id == "sess-new")
        .cloned();
    assert!(new_arc_before.is_some());

    // Advance since_ms by 1 minute (t0 -> t1): sess-old (Empty) and sess-new (min_step >= t1)
    // must hit cache without disk reads; only sess-straddle re-parses.
    let w1 = DashboardTimeWindow {
        since_ms: Some(t1),
        until_ms: None,
        days: Some(7),
    };
    let r1 = cache.refresh_corpus_with_clock(&roots, w1, None, &|| settled_clock);
    assert_eq!(r1.progress.files_cached, 2);
    assert_eq!(r1.progress.files_parsed, 1);
    assert_eq!(r1.sessions.len(), 2);
    let new_arc_after = r1
        .sessions
        .iter()
        .find(|s| s.session_id == "sess-new")
        .cloned();
    assert!(
        new_arc_before
            .as_ref()
            .zip(new_arc_after.as_ref())
            .is_some_and(|(a, b)| std::sync::Arc::ptr_eq(a, b)),
        "unchanged session must share the exact same Arc without deep-cloning"
    );

    // Differential check against a brand-new cold cache at w1.
    let cold_w1 =
        TranscriptCorpusCache::new().refresh_corpus_with_clock(&roots, w1, None, &|| settled_clock);
    assert_eq!(r1.sessions, cold_w1.sessions);

    // Widening backward (t0 - 60s): sess-new and sess-straddle already have whole-file spans
    // covered by t0 - 60s so they reuse full_outcome; only fast-skipped sess-old re-parses.
    let w_back = DashboardTimeWindow {
        since_ms: Some(t0 - 60_000),
        until_ms: None,
        days: Some(7),
    };
    let r_back = cache.refresh_corpus_with_clock(&roots, w_back, None, &|| settled_clock);
    assert_eq!(r_back.progress.files_parsed, 1);
    assert_eq!(r_back.progress.files_cached, 2);
    let cold_back =
        TranscriptCorpusCache::new()
            .refresh_corpus_with_clock(&roots, w_back, None, &|| settled_clock);
    assert_eq!(r_back.sessions, cold_back.sessions);

    // Unbounded -> bounded transition reuses all 3 fixed-dated sessions via whole-file spans.
    let mut unbounded_cache = TranscriptCorpusCache::new();
    let _ = unbounded_cache.refresh_corpus_with_clock(
        &roots,
        DashboardTimeWindow::default(),
        None,
        &|| settled_clock,
    );
    let r_bounded = unbounded_cache.refresh_corpus_with_clock(&roots, w0, None, &|| settled_clock);
    assert_eq!(r_bounded.progress.files_parsed, 0);
    assert_eq!(r_bounded.progress.files_cached, 3);
    assert_eq!(r_bounded.sessions, r0.sessions);
    Ok(())
}

#[test]
fn cross_window_span_reuse_shares_arcs_across_7d_1d_all_and_30d() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let make_sess = |name: &str, body: &str| -> std::io::Result<()> {
        let sdir = dir.path().join(name);
        fs::create_dir_all(&sdir)?;
        write_at_fixed_mtime(&sdir.join("transcript.jsonl"), body)
    };

    // Anchor: 2026-12-20T00:00:00Z = 1_797_724_800_000 ms
    let now_ms = 1_797_724_800_000_i64;
    let day_ms = 86_400_000_i64;

    make_sess(
        "sess-40d",
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
         \"created_at\":\"2026-11-10T00:00:00Z\",\"input_tokens\":10,\"cache_read_tokens\":0,\"output_tokens\":1}\n",
    )?;
    make_sess(
        "sess-15d",
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
         \"created_at\":\"2026-12-05T00:00:00Z\",\"input_tokens\":20,\"cache_read_tokens\":0,\"output_tokens\":2}\n",
    )?;
    make_sess(
        "sess-3d",
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
         \"created_at\":\"2026-12-17T00:00:00Z\",\"input_tokens\":30,\"cache_read_tokens\":0,\"output_tokens\":3}\n",
    )?;
    make_sess(
        "sess-today",
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-hydrogen-high\",\
         \"created_at\":\"2026-12-19T23:00:00Z\",\"input_tokens\":40,\"cache_read_tokens\":0,\"output_tokens\":4}\n",
    )?;
    make_sess(
        "sess-user-only",
        "{\"step_index\":0,\"type\":\"USER_INPUT\",\"content\":\"ping\",\"created_at\":\"2026-12-19T23:30:00Z\"}\n",
    )?;

    let roots = vec![dir.path().to_path_buf()];
    let settled_clock = u128::from(MTIME_SECS) * 1_000_000_000 + RACY_WINDOW.as_nanos() + 1_000;
    let mut cache = TranscriptCorpusCache::new();

    let w7 = DashboardTimeWindow {
        since_ms: Some(now_ms - 7 * day_ms),
        until_ms: None,
        days: Some(7),
    };
    let w1 = DashboardTimeWindow {
        since_ms: Some(now_ms - day_ms),
        until_ms: None,
        days: Some(1),
    };
    let w30 = DashboardTimeWindow {
        since_ms: Some(now_ms - 30 * day_ms),
        until_ms: None,
        days: Some(30),
    };
    let wall = DashboardTimeWindow::default();

    let r7 = cache.refresh_corpus_with_clock(&roots, w7, None, &|| settled_clock);
    assert_eq!(r7.progress.files_parsed, 5);
    assert_eq!(r7.sessions.len(), 2);

    // 7d -> 1d: 0 disk parses (old files fast-empty, sess-3d disjoint by span, sess-today & user-only covered).
    let r1 = cache.refresh_corpus_with_clock(&roots, w1, None, &|| settled_clock);
    assert_eq!(r1.progress.files_parsed, 0);
    assert_eq!(r1.progress.files_cached, 5);
    assert_eq!(r1.sessions.len(), 1);
    let today_7 = r7.sessions.iter().find(|s| s.session_id == "sess-today");
    assert!(
        today_7.is_some_and(|a| std::sync::Arc::ptr_eq(a, &r1.sessions[0])),
        "7d and 1d must share the exact same Arc<AnalyzedSession>"
    );

    // 1d -> all: only the 2 fast-skipped old files parse; recent + user-only are reused.
    let rall = cache.refresh_corpus_with_clock(&roots, wall, None, &|| settled_clock);
    assert_eq!(rall.progress.files_parsed, 2);
    assert_eq!(rall.progress.files_cached, 3);
    assert_eq!(rall.sessions.len(), 4);
    let today_all = rall.sessions.iter().find(|s| s.session_id == "sess-today");
    assert!(
        today_7
            .zip(today_all)
            .is_some_and(|(a, b)| std::sync::Arc::ptr_eq(a, b)),
        "all must reuse the exact same Arc<AnalyzedSession> as 7d"
    );

    // all -> 30d: 0 disk parses; every file resolves directly from whole-file spans.
    let r30 = cache.refresh_corpus_with_clock(&roots, w30, None, &|| settled_clock);
    assert_eq!(r30.progress.files_parsed, 0);
    assert_eq!(r30.progress.files_cached, 5);
    assert_eq!(r30.sessions.len(), 3);

    for (win, got) in [(w7, r7), (w1, r1), (wall, rall), (w30, r30)] {
        let cold =
            TranscriptCorpusCache::new()
                .refresh_corpus_with_clock(&roots, win, None, &|| settled_clock);
        assert_eq!(got.sessions, cold.sessions);
    }
    Ok(())
}

#[test]
fn undated_steps_never_cross_unbounded_and_bounded_cache_reuse() -> std::io::Result<()> {
    let (_dir, path, roots) = one_transcript()?;
    write_at_fixed_mtime(
        &path,
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\
         \"input_tokens\":50,\"cache_read_tokens\":0,\"output_tokens\":5}\n\
         {\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\
         \"created_at\":\"2026-12-19T12:00:00Z\",\"input_tokens\":100,\"cache_read_tokens\":0,\"output_tokens\":10}\n",
    )?;
    let settled_clock = u128::from(MTIME_SECS) * 1_000_000_000 + RACY_WINDOW.as_nanos() + 1_000;
    let mut cache = TranscriptCorpusCache::new();
    let bounded = DashboardTimeWindow {
        since_ms: Some(1_797_680_000_000),
        until_ms: None,
        days: Some(7),
    };

    let r_all =
        cache.refresh_corpus_with_clock(&roots, DashboardTimeWindow::default(), None, &|| {
            settled_clock
        });
    assert_eq!(r_all.progress.files_parsed, 1);
    assert_eq!(r_all.sessions[0].turns.len(), 2);

    // Bounded window drops the undated step -> MUST re-parse, not reuse full_outcome.
    let r_bound = cache.refresh_corpus_with_clock(&roots, bounded, None, &|| settled_clock);
    assert_eq!(r_bound.progress.files_parsed, 1);
    assert_eq!(r_bound.sessions[0].turns.len(), 1);
    assert_eq!(r_bound.sessions[0].turns[0].input_tokens, 100);

    // Switching back to unbounded hits full_outcome; switching back to bounded hits slices.
    let r_all2 =
        cache.refresh_corpus_with_clock(&roots, DashboardTimeWindow::default(), None, &|| {
            settled_clock
        });
    assert_eq!(r_all2.progress.files_parsed, 0);
    assert_eq!(r_all2.sessions[0].turns.len(), 2);

    let r_bound2 = cache.refresh_corpus_with_clock(&roots, bounded, None, &|| settled_clock);
    assert_eq!(r_bound2.progress.files_parsed, 0);
    assert_eq!(r_bound2.sessions[0].turns.len(), 1);
    Ok(())
}

#[test]
fn refresh_windows_batch_parses_unsettled_file_once_per_tick_and_reparses_next_tick()
-> std::io::Result<()> {
    let (_dir, path, roots) = one_transcript()?;
    write_at_fixed_mtime(&path, &planner_line(100))?;
    let mut cache = TranscriptCorpusCache::new();
    let unsettled_clock =
        u128::try_from(i128::from(MTIME_SECS) * 1_000_000_000 + racy_window_ns() - 1).unwrap_or(0);

    let t_base = 1_797_600_000_000_i64;
    let windows = [
        (
            DashboardTimeWindow {
                since_ms: Some(t_base),
                until_ms: None,
                days: Some(7),
            },
            0,
        ),
        (
            DashboardTimeWindow {
                since_ms: Some(t_base + 1_000),
                until_ms: None,
                days: Some(1),
            },
            0,
        ),
        (
            DashboardTimeWindow {
                since_ms: Some(t_base - 86_400_000),
                until_ms: None,
                days: Some(30),
            },
            0,
        ),
        (DashboardTimeWindow::default(), 0),
    ];

    let batch1 = cache.refresh_windows_batch(&roots, &windows, &|| unsettled_clock);
    let Some((r0, _)) = batch1[0].as_ref() else {
        return Err(std::io::Error::other("window 0 not materialized"));
    };
    assert_eq!(r0.progress.files_parsed, 1);
    assert_eq!(r0.sessions[0].turns[0].input_tokens, 100);
    for res in batch1.iter().skip(1) {
        let Some((r, _)) = res.as_ref() else {
            return Err(std::io::Error::other("sibling window not materialized"));
        };
        assert_eq!(
            r.progress.files_parsed, 0,
            "sibling windows in the same batch must reuse the unsettled parse"
        );
        assert_eq!(r.progress.files_cached, 1);
        assert!(std::sync::Arc::ptr_eq(&r0.sessions[0], &r.sessions[0]));
    }

    // Torn-read simulation: overwrite with identical length + mtime while still unsettled.
    write_at_fixed_mtime(&path, &planner_line(200))?;
    let corpus_gen = cache.generation();
    let windows_gen: Vec<_> = windows.iter().map(|(w, _)| (*w, corpus_gen)).collect();
    let batch2 = cache.refresh_windows_batch(&roots, &windows_gen, &|| unsettled_clock);
    let Some((r0_next, _)) = batch2[0].as_ref() else {
        return Err(std::io::Error::other("window 0 not re-materialized"));
    };
    assert_eq!(
        r0_next.progress.files_parsed, 1,
        "next tick must re-parse unsettled file once"
    );
    assert_eq!(r0_next.sessions[0].turns[0].input_tokens, 200);
    for res in batch2.iter().skip(1) {
        let Some((r, _)) = res.as_ref() else {
            return Err(std::io::Error::other("sibling window not updated"));
        };
        assert_eq!(r.progress.files_parsed, 0);
        assert_eq!(r.sessions[0].turns[0].input_tokens, 200);
        assert!(std::sync::Arc::ptr_eq(&r0_next.sessions[0], &r.sessions[0]));
    }
    Ok(())
}

#[test]
fn relative_time_filter_strings_in_created_at_are_treated_as_undated() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let rel_dir = dir.path().join("sess-relative");
    fs::create_dir_all(&rel_dir)?;
    write_at_fixed_mtime(
        &rel_dir.join("transcript.jsonl"),
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
         \"created_at\":\"1d\",\"input_tokens\":100,\"cache_read_tokens\":0,\"output_tokens\":10}\n",
    )?;

    let roots = vec![dir.path().to_path_buf()];
    let settled_clock = u128::from(MTIME_SECS) * 1_000_000_000 + RACY_WINDOW.as_nanos() + 1_000;
    let mut cache = TranscriptCorpusCache::new();

    // Bounded windows exclude non-ISO relative strings (they are CLI filter expressions, not
    // event timestamps) and reuse settled Empty safely as cutoffs advance.
    let w0 = DashboardTimeWindow {
        since_ms: Some(1_700_000_000_000),
        until_ms: None,
        days: Some(2),
    };
    let r0 = cache.refresh_corpus_with_clock(&roots, w0, None, &|| settled_clock);
    assert_eq!(r0.progress.files_parsed, 1);
    assert_eq!(r0.sessions.len(), 0);

    let w1 = DashboardTimeWindow {
        since_ms: Some(1_700_000_060_000),
        until_ms: None,
        days: Some(2),
    };
    let r1 = cache.refresh_corpus_with_clock(&roots, w1, None, &|| settled_clock);
    assert_eq!(r1.progress.files_cached, 1);
    assert_eq!(r1.progress.files_parsed, 0);
    assert_eq!(r1.sessions.len(), 0);

    // Unbounded window still includes the session with undated turn timestamp (`None`).
    let r_all =
        cache.refresh_corpus_with_clock(&roots, DashboardTimeWindow::default(), None, &|| {
            settled_clock
        });
    assert_eq!(r_all.sessions.len(), 1);
    assert_eq!(r_all.sessions[0].turns[0].ts_ms, None);
    Ok(())
}

#[test]
fn pre_epoch_mtime_changes_invalidate_cache_entry() -> std::io::Result<()> {
    let Some(t_minus_2) = UNIX_EPOCH.checked_sub(Duration::from_secs(2)) else {
        return Ok(());
    };
    let Some(t_minus_1) = UNIX_EPOCH.checked_sub(Duration::from_secs(1)) else {
        return Ok(());
    };
    assert_eq!(system_time_to_epoch_ns(t_minus_2), -2_000_000_000_i128);
    assert_eq!(system_time_to_epoch_ns(t_minus_1), -1_000_000_000_i128);

    let (_dir, path, roots) = one_transcript()?;
    fs::write(&path, planner_line(100))?;
    File::options()
        .write(true)
        .open(&path)?
        .set_modified(t_minus_2)?;

    let settled_clock = u128::from(MTIME_SECS) * 1_000_000_000;
    let mut cache = TranscriptCorpusCache::new();
    let r0 = cache.refresh_corpus_with_clock(&roots, DashboardTimeWindow::default(), None, &|| {
        settled_clock
    });
    assert_eq!(r0.sessions[0].turns[0].input_tokens, 100);

    // Same-length rewrite moving mtime from UNIX_EPOCH - 2s to UNIX_EPOCH - 1s must invalidate.
    fs::write(&path, planner_line(200))?;
    File::options()
        .write(true)
        .open(&path)?
        .set_modified(t_minus_1)?;
    let r1 = cache.refresh_corpus_with_clock(&roots, DashboardTimeWindow::default(), None, &|| {
        settled_clock
    });
    assert_eq!(r1.progress.files_parsed, 1);
    assert_eq!(r1.sessions[0].turns[0].input_tokens, 200);
    Ok(())
}

#[test]
fn modified_file_unchanged_in_one_window_still_bumps_generation_for_sibling_windows()
-> std::io::Result<()> {
    let (_dir, path, roots) = one_transcript()?;
    // Step at 2026-12-17T00:00:00Z (inside 7d, outside 1d anchored at 2026-12-20T00:00:00Z).
    let step_3d = |tokens: u64| {
        format!(
            "{{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
             \"created_at\":\"2026-12-17T00:00:00Z\",\"input_tokens\":{tokens},\
             \"cache_read_tokens\":0,\"output_tokens\":1}}\n"
        )
    };
    write_at_fixed_mtime(&path, &step_3d(100))?;

    let now_ms = 1_797_724_800_000_i64;
    let w7 = DashboardTimeWindow {
        since_ms: Some(now_ms - 7 * 86_400_000),
        until_ms: None,
        days: Some(7),
    };
    let w1 = DashboardTimeWindow {
        since_ms: Some(now_ms - 86_400_000),
        until_ms: None,
        days: Some(1),
    };
    let settled_clock = u128::from(MTIME_SECS) * 1_000_000_000 + RACY_WINDOW.as_nanos() + 1_000;
    let mut cache = TranscriptCorpusCache::new();

    let _ = cache.refresh_corpus_with_clock(&roots, w7, None, &|| settled_clock);
    let _ = cache.refresh_corpus_with_clock(&roots, w1, None, &|| settled_clock);
    let gen_before = cache.generation();

    // Modify file with a newer mtime so 7d changes (100 -> 250) while 1d stays Empty.
    fs::write(&path, format!("{}{}", step_3d(100), step_3d(250)))?;
    File::options()
        .write(true)
        .open(&path)?
        .set_modified(UNIX_EPOCH + Duration::from_secs(MTIME_SECS + 1))?;
    let settled_clock2 =
        u128::from(MTIME_SECS + 1) * 1_000_000_000 + RACY_WINDOW.as_nanos() + 1_000;

    // Single-window refresh on 1d sees Empty == Empty, yet must still bump corpus_generation.
    let r1 = cache.refresh_corpus_with_clock(&roots, w1, None, &|| settled_clock2);
    assert_eq!(r1.sessions.len(), 0);
    assert!(
        cache.generation() > gen_before,
        "replacing entry metadata must bump corpus_generation for sibling windows"
    );

    // Watcher batch must now materialize 7d with the updated session instead of returning None.
    let batch = cache.refresh_windows_batch(
        &roots,
        &[(w7, gen_before), (w1, cache.generation())],
        &|| settled_clock2,
    );
    let Some((r7, _)) = batch[0].as_ref() else {
        return Err(std::io::Error::other("7d window must be materialized"));
    };
    assert_eq!(r7.sessions.len(), 1);
    assert_eq!(r7.sessions[0].turns.len(), 2);
    if let Some((r1_sync, _)) = batch[1].as_ref() {
        assert_eq!(r1_sync.progress.files_parsed, 0);
        assert_eq!(r1_sync.sessions.len(), 0);
    }
    let gen_after = cache.generation();
    let idle = cache.refresh_windows_batch(&roots, &[(w7, gen_after), (w1, gen_after)], &|| {
        settled_clock2
    });
    assert!(idle.iter().all(Option::is_none));
    Ok(())
}

#[test]
fn deleting_corrupted_parse_skipped_file_clears_skipped_files_in_watcher_batch()
-> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let brain = dir.path().join("brain");
    let s_ok = brain.join("sess-ok");
    let s_bad = brain.join("sess-bad");
    fs::create_dir_all(&s_ok)?;
    fs::create_dir_all(&s_bad)?;
    write_at_fixed_mtime(&s_ok.join("transcript.jsonl"), &planner_line(100))?;
    let bad_path = s_bad.join("transcript.jsonl");
    write_at_fixed_mtime(&bad_path, "not valid jsonl\n")?;

    let roots = vec![brain.clone()];
    let brain_mtime = fs::metadata(&brain)?
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let clock = brain_mtime.max(u128::from(MTIME_SECS) * 1_000_000_000)
        + RACY_WINDOW.as_nanos()
        + 1_000_000_000;
    let mut cache = TranscriptCorpusCache::new();
    let win = DashboardTimeWindow::default();

    let r0 = cache.refresh_corpus_with_clock(&roots, win, None, &|| clock);
    assert_eq!(r0.skipped_files.len(), 1);
    let gen0 = cache.generation();

    // Deleting the corrupted file must cause the next watcher batch to emit cleared skipped_files.
    fs::remove_file(&bad_path)?;
    let batch = cache.refresh_windows_batch(&roots, &[(win, gen0)], &|| clock);
    let Some((r1, _)) = batch[0].as_ref() else {
        return Err(std::io::Error::other(
            "deleting parse-skipped file must materialize watcher update",
        ));
    };
    assert_eq!(r1.skipped_files.len(), 0);
    assert_eq!(r1.sessions.len(), 1);

    // Subsequent idle tick with no parse-skipped files must return None.
    let idle = cache.refresh_windows_batch(&roots, &[(win, cache.generation())], &|| clock);
    assert!(idle[0].is_none());
    Ok(())
}

#[test]
fn settled_merge_discards_prior_unsettled_full_outcome_in_same_epoch() -> std::io::Result<()> {
    let (_dir, path, roots) = one_transcript()?;
    // Two steps: t1 = 12:00:00Z (1_797_681_600_000), t2 = 12:05:00Z (1_797_681_900_000).
    let body = |t2_tokens: u64| {
        format!(
            "{{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\
             \"created_at\":\"2026-12-19T12:00:00Z\",\"input_tokens\":100,\"cache_read_tokens\":0,\"output_tokens\":1}}\n\
             {{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\
             \"created_at\":\"2026-12-19T12:05:00Z\",\"input_tokens\":{t2_tokens},\"cache_read_tokens\":0,\"output_tokens\":1}}\n"
        )
    };
    write_at_fixed_mtime(&path, &body(100))?;

    let mtime_ns = u128::from(MTIME_SECS) * 1_000_000_000;
    let unsettled_ns = mtime_ns + RACY_WINDOW.as_nanos() - 1;
    let settled_ns = mtime_ns + RACY_WINDOW.as_nanos() + 1_000;

    let mut cache = TranscriptCorpusCache::new();
    let w_all = DashboardTimeWindow::default();
    let w_partial = DashboardTimeWindow {
        since_ms: Some(1_797_681_700_000),
        until_ms: None,
        days: Some(1),
    };

    // Pass 1 (unbounded, unsettled): stores unsettled full_outcome (total input_tokens = 200).
    // Simulate a torn-read overwrite (same len, same mtime) and clock crossing RACY_WINDOW
    // before the sibling partial window parses in the same watcher batch.
    let call_num = std::sync::atomic::AtomicUsize::new(0);
    let body_200 = body(200);
    let stepping_clock = || -> u128 {
        let n = call_num.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n <= 1 {
            unsettled_ns
        } else {
            if n == 2 {
                let _ = write_at_fixed_mtime(&path, &body_200);
            }
            settled_ns
        }
    };
    let batch = cache.refresh_windows_batch(&roots, &[(w_all, 0), (w_partial, 0)], &stepping_clock);
    let Some((_, all_gen)) = batch[0].as_ref() else {
        return Err(std::io::Error::other("w_all must be materialized"));
    };
    let Some((_, partial_gen)) = batch[1].as_ref() else {
        return Err(std::io::Error::other("w_partial must be materialized"));
    };
    assert!(
        all_gen < partial_gen,
        "w_all must retain its pre-sibling generation so the next watcher tick re-materializes it"
    );

    // Next watcher batch using each window's stamped generation must re-materialize w_all
    // (100 + 200 = 300) instead of stranding it on the torn read (200).
    let batch2 = cache.refresh_windows_batch(
        &roots,
        &[(w_all, *all_gen), (w_partial, *partial_gen)],
        &|| settled_ns,
    );
    let Some((fresh, _)) = batch2[0].as_ref() else {
        return Err(std::io::Error::other(
            "w_all must be re-materialized on the next watcher batch",
        ));
    };
    assert_eq!(fresh.progress.files_parsed, 1);
    let total_in: u64 = fresh.sessions[0].turns.iter().map(|t| t.input_tokens).sum();
    assert_eq!(total_in, 300);
    Ok(())
}

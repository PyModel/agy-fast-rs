use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{CorpusRefreshResult, DashboardTimeWindow, RACY_WINDOW, TranscriptCorpusCache};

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

#[test]
fn discovery_cache_excludes_scratch_dedups_symlinks_and_clears_recovered_probe_errors()
-> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let brain = tmp.path().join("brain");
    let s1 = brain.join("sess-1");
    let scratch = brain.join("scratch");
    fs::create_dir_all(&s1)?;
    fs::create_dir_all(&scratch)?;
    write_at_fixed_mtime(&s1.join("transcript.jsonl"), &planner_line(100))?;

    let brain_mtime_ns = fs::metadata(&brain)?
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let clock = brain_mtime_ns + RACY_WINDOW.as_nanos() + 1_000_000_000;

    // F7: `brain/scratch` must never be queued as a pending session dir or probed as a root.
    let mut discovery = super::CorpusDiscoveryCache::default();
    let d1 = discovery.discover(std::slice::from_ref(&brain), clock);
    assert_eq!(d1.files.len(), 1);
    fs::write(scratch.join("transcript.jsonl"), planner_line(999))?;
    let d2 = discovery.discover(std::slice::from_ref(&brain), clock);
    assert!(d2.used_cache);
    assert_eq!(
        d2.files.len(),
        1,
        "brain/scratch transcript must stay excluded on cache hit: {:?}",
        d2.files
    );

    // F5: symlink-aliased brain roots must deduplicate by canonical physical file.
    #[cfg(unix)]
    {
        let alias_parent = tmp.path().join("alias-host");
        fs::create_dir_all(&alias_parent)?;
        let alias_brain = alias_parent.join("brain");
        std::os::unix::fs::symlink(&brain, &alias_brain)?;
        let mut multi = super::CorpusDiscoveryCache::default();
        let dm = multi.discover(&[brain.clone(), alias_brain], clock);
        assert_eq!(
            dm.files.len(),
            1,
            "symlink-aliased brain roots must not double-count transcripts: {:?}",
            dm.files
        );
    }

    // F6: pending-dir probe permission errors are returned and cleared on recovery.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let pending = brain.join("sess-pending");
        fs::create_dir_all(&pending)?;
        let clock_p = fs::metadata(&brain)?
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_or(clock, |d| d.as_nanos())
            + RACY_WINDOW.as_nanos()
            + 1_000_000_000;
        let mut probe_cache = super::CorpusDiscoveryCache::default();
        let _ = probe_cache.discover(std::slice::from_ref(&brain), clock_p);

        fs::set_permissions(&pending, fs::Permissions::from_mode(0o000))?;
        let blocked_enforced = fs::read_dir(&pending).is_err();
        if blocked_enforced {
            let d_err = probe_cache.discover(std::slice::from_ref(&brain), clock_p);
            assert!(d_err.used_cache);
            assert!(
                d_err
                    .skipped
                    .iter()
                    .any(|sk| Path::new(&sk.path).starts_with(&pending)),
                "unreadable pending dir must report skipped error: {:?}",
                d_err.skipped
            );

            fs::set_permissions(&pending, fs::Permissions::from_mode(0o755))?;
            let d_ok = probe_cache.discover(std::slice::from_ref(&brain), clock_p);
            assert!(d_ok.used_cache);
            assert!(
                !d_ok
                    .skipped
                    .iter()
                    .any(|sk| Path::new(&sk.path).starts_with(&pending)),
                "recovered pending dir must clear prior probe error: {:?}",
                d_ok.skipped
            );
        } else {
            fs::set_permissions(&pending, fs::Permissions::from_mode(0o755))?;
        }
    }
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

    // Widening backward (t0 - 60s) must safely re-parse all 3 files.
    let w_back = DashboardTimeWindow {
        since_ms: Some(t0 - 60_000),
        until_ms: None,
        days: Some(7),
    };
    let r_back = cache.refresh_corpus_with_clock(&roots, w_back, None, &|| settled_clock);
    assert_eq!(r_back.progress.files_parsed, 3);
    assert_eq!(r_back.progress.files_cached, 0);

    // Unbounded -> bounded transition must NOT assume monotonic reuse (undated steps differ).
    let mut unbounded_cache = TranscriptCorpusCache::new();
    let _ = unbounded_cache.refresh_corpus_with_clock(
        &roots,
        DashboardTimeWindow::default(),
        None,
        &|| settled_clock,
    );
    let r_bounded = unbounded_cache.refresh_corpus_with_clock(&roots, w0, None, &|| settled_clock);
    assert_eq!(r_bounded.progress.files_parsed, 3);
    assert_eq!(r_bounded.progress.files_cached, 0);
    Ok(())
}

#[test]
fn clock_dependent_relative_timestamps_are_excluded_from_monotonic_reuse() -> std::io::Result<()> {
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
    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis()),
    )
    .unwrap_or(i64::MAX);
    let mut cache = TranscriptCorpusCache::new();

    // Two-day window includes "1d" relative step.
    let w0 = DashboardTimeWindow {
        since_ms: Some(now_ms.saturating_sub(2 * 86_400_000)),
        until_ms: None,
        days: Some(2),
    };
    let r0 = cache.refresh_corpus_with_clock(&roots, w0, None, &|| settled_clock);
    assert_eq!(r0.progress.files_parsed, 1);
    assert_eq!(r0.sessions.len(), 1);

    // Even with identical bounds, clock-dependent entries must reparse instead of serving stale ts_ms.
    let r_same = cache.refresh_corpus_with_clock(&roots, w0, None, &|| settled_clock);
    assert_eq!(r_same.progress.files_cached, 0);
    assert_eq!(r_same.progress.files_parsed, 1);

    // Advancing cutoff by 1 minute MUST NOT reuse the clock-dependent "1d" entry.
    let w1 = DashboardTimeWindow {
        since_ms: Some(now_ms.saturating_sub(2 * 86_400_000) + 60_000),
        until_ms: None,
        days: Some(2),
    };
    let r1 = cache.refresh_corpus_with_clock(&roots, w1, None, &|| settled_clock);
    assert_eq!(r1.progress.files_cached, 0);
    assert_eq!(r1.progress.files_parsed, 1);
    assert_eq!(r1.sessions.len(), 1);
    Ok(())
}

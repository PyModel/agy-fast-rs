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
    cache.refresh_corpus_with_clock(
        roots,
        DashboardTimeWindow::default(),
        None,
        &|| now_ns,
        None,
    )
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
fn shared_incremental_and_tick_cache_reuses_single_parse_across_windows() -> std::io::Result<()> {
    use std::fmt::Write as _;
    use std::io::Write as _;

    use crate::phase2::benchmark::{IncrementalTranscriptCache, TickParsedCache, parse_time_ms};

    let tmp = tempfile::tempdir()?;
    let brain = tmp.path().join("brain");
    let s1 = brain.join("sess-active");
    fs::create_dir_all(&s1)?;
    let tx = s1.join("transcript.jsonl");

    let mut body = String::new();
    let pad = "p".repeat(400);
    for i in 0..45usize {
        let day = if i < 10 { 20 } else { 25 };
        let _ = writeln!(
            body,
            "{{\"step_index\":{i},\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
             \"created_at\":\"2026-12-{day:02}T10:{:02}:00.000Z\",\"input_tokens\":{},\"cache_read_tokens\":1000,\
             \"output_tokens\":20,\"response\":\"{pad}\"}}",
            i % 60,
            100 + i
        );
    }
    fs::write(&tx, &body)?;

    let roots = vec![brain];
    let windows = [
        DashboardTimeWindow::default(),
        DashboardTimeWindow {
            since_ms: parse_time_ms(Some("2026-12-01T00:00:00.000Z")),
            until_ms: None,
            ..DashboardTimeWindow::default()
        },
        DashboardTimeWindow {
            since_ms: parse_time_ms(Some("2026-12-24T00:00:00.000Z")),
            until_ms: None,
            ..DashboardTimeWindow::default()
        },
    ];

    let mut discovery = super::CorpusDiscoveryCache::default();
    let mut caches = [
        TranscriptCorpusCache::new(),
        TranscriptCorpusCache::new(),
        TranscriptCorpusCache::new(),
    ];
    let mut incremental = IncrementalTranscriptCache::new();

    // Tick 1: active transcript (mtime near now) is parsed once and shared across all 3 windows.
    let mtime_ns = fs::metadata(&tx)?
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let now_tick1 = mtime_ns + 5_000_000_000; // 5s after mtime -> settled & within active window
    let disc1 = discovery.discover(&roots, now_tick1);
    let mut tick1 = TickParsedCache::default();
    for (cache, &win) in caches.iter_mut().zip(&windows) {
        let (res, stale) = cache.refresh_from_discovered_shared(
            &disc1,
            win,
            None,
            true,
            &|| now_tick1,
            Some(super::SharedRefreshCaches {
                incremental: &mut incremental,
                tick: Some(&mut tick1),
            }),
        );
        assert!(!stale);
        let cold = TranscriptCorpusCache::new().refresh_corpus(&roots, win, None);
        assert_eq!(res.sessions, cold.sessions);
    }
    assert_eq!(incremental.stats().full_parses, 1);
    assert_eq!(incremental.stats().incremental_hits, 0);
    assert_eq!(incremental.stats().tick_shared_hits, 2);

    // Append one new turn (~180 B) and run Tick 2 across all 3 windows.
    let appended = concat!(
        "{\"step_index\":45,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",",
        "\"created_at\":\"2026-12-25T12:00:00.000Z\",\"input_tokens\":5555,",
        "\"cache_read_tokens\":2000,\"output_tokens\":33}\n"
    );
    {
        let mut f = fs::OpenOptions::new().append(true).open(&tx)?;
        f.write_all(appended.as_bytes())?;
    }
    let mtime_ns2 = fs::metadata(&tx)?
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(mtime_ns + 1_000_000_000, |d| d.as_nanos());
    let now_tick2 = mtime_ns2 + 5_000_000_000;
    let bytes_before = incremental.stats().bytes_read_incremental;
    let mut tick2 = TickParsedCache::default();
    for (cache, &win) in caches.iter_mut().zip(&windows) {
        let (res, stale) = cache.refresh_from_discovered_shared(
            &disc1,
            win,
            None,
            true,
            &|| now_tick2,
            Some(super::SharedRefreshCaches {
                incremental: &mut incremental,
                tick: Some(&mut tick2),
            }),
        );
        assert!(!stale);
        assert!(res.changed);
        let cold = TranscriptCorpusCache::new().refresh_corpus(&roots, win, None);
        assert_eq!(res.sessions, cold.sessions);
    }
    assert_eq!(incremental.stats().full_parses, 1);
    assert_eq!(incremental.stats().incremental_hits, 1);
    assert_eq!(incremental.stats().tick_shared_hits, 4);
    assert_eq!(
        incremental.stats().bytes_read_incremental - bytes_before,
        u64::try_from(appended.len()).unwrap_or(0),
        "tick 2 must read only the newly appended tail bytes once across all 3 windows"
    );
    Ok(())
}

#[test]
fn tick_cache_preserves_unsettled_read_timestamp_across_windows() -> std::io::Result<()> {
    use crate::phase2::benchmark::{IncrementalTranscriptCache, TickParsedCache, parse_time_ms};

    let tmp = tempfile::tempdir()?;
    let brain = tmp.path().join("brain");
    let s1 = brain.join("sess-racy");
    fs::create_dir_all(&s1)?;
    let tx = s1.join("transcript.jsonl");
    let line_a = concat!(
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",",
        "\"created_at\":\"2026-12-25T10:00:00.000Z\",\"input_tokens\":1111,",
        "\"cache_read_tokens\":1000,\"output_tokens\":20}\n"
    );
    let line_b = concat!(
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",",
        "\"created_at\":\"2026-12-25T10:00:00.000Z\",\"input_tokens\":9999,",
        "\"cache_read_tokens\":1000,\"output_tokens\":20}\n"
    );
    assert_eq!(line_a.len(), line_b.len());
    fs::write(&tx, line_a)?;
    let mtime = fs::metadata(&tx)?.modified()?;
    let mtime_ns = mtime.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());

    let roots = vec![brain];
    let win1 = DashboardTimeWindow::default();
    let win2 = DashboardTimeWindow {
        since_ms: parse_time_ms(Some("2026-12-24T00:00:00.000Z")),
        until_ms: None,
        ..DashboardTimeWindow::default()
    };

    let mut discovery = super::CorpusDiscoveryCache::default();
    let disc = discovery.discover(&roots, mtime_ns + 1_500_000_000);
    let mut cache1 = TranscriptCorpusCache::new();
    let mut cache2 = TranscriptCorpusCache::new();
    let mut incremental = IncrementalTranscriptCache::new();
    let mut tick = TickParsedCache::default();

    // Window 1 reads at mtime + 1.5s (inside 2s RACY_WINDOW -> settled = false).
    let (r1, _) = cache1.refresh_from_discovered_shared(
        &disc,
        win1,
        None,
        true,
        &|| mtime_ns + 1_500_000_000,
        Some(super::SharedRefreshCaches {
            incremental: &mut incremental,
            tick: Some(&mut tick),
        }),
    );
    assert_eq!(r1.sessions.len(), 1);
    assert_eq!(
        r1.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(1111)
    );

    // Window 2 hits TickParsedCache later in the same tick at mtime + 2.5s (>= 2s).
    // It MUST inherit Window 1's unsettled read_ns rather than marking settled = true.
    let (r2, _) = cache2.refresh_from_discovered_shared(
        &disc,
        win2,
        None,
        true,
        &|| mtime_ns + 2_500_000_000,
        Some(super::SharedRefreshCaches {
            incremental: &mut incremental,
            tick: Some(&mut tick),
        }),
    );
    assert_eq!(r2.sessions.len(), 1);
    assert_eq!(
        r2.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(1111)
    );
    assert_eq!(incremental.stats().tick_shared_hits, 1);

    // Simulate a same-length, same-mtime flush that finishes right after the racy read.
    fs::write(&tx, line_b)?;
    fs::File::options()
        .write(true)
        .open(&tx)?
        .set_modified(mtime)?;

    // Next tick: Window 2 MUST re-parse (not trust stale cache) because it stayed unsettled.
    let (r2_next, _) = cache2.refresh_from_discovered_shared(
        &disc,
        win2,
        None,
        true,
        &|| mtime_ns + 5_000_000_000,
        Some(super::SharedRefreshCaches {
            incremental: &mut incremental,
            tick: None,
        }),
    );
    assert!(r2_next.changed);
    assert_eq!(
        r2_next.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(9999)
    );
    Ok(())
}

#[test]
fn unsettled_retry_forces_full_parse_on_interior_edit_across_single_and_shared_windows()
-> std::io::Result<()> {
    use std::fmt::Write as _;
    use std::io::{Seek, SeekFrom, Write as _};

    use crate::phase2::benchmark::{IncrementalTranscriptCache, TickParsedCache, parse_time_ms};

    // Build a > 24 KiB transcript so line 25's `"input_tokens":1000` sits strictly outside
    // both 8 KiB header and 8 KiB tail SHA-256 fingerprint windows.
    let make_large_transcript = || -> std::io::Result<(String, u64, u64)> {
        let pad = "p".repeat(400);
        let mut body = String::new();
        let mut edit_pos = None;
        let mut initial_sum = 0u64;
        for i in 0..60usize {
            let tok = if i == 25 { 1000u64 } else { 2000u64 };
            initial_sum += tok;
            let line = format!(
                "{{\"step_index\":{i},\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
                 \"created_at\":\"2026-12-25T10:{:02}:00.000Z\",\"input_tokens\":{tok},\
                 \"cache_read_tokens\":5000,\"output_tokens\":25,\"response\":\"{pad}\"}}\n",
                i % 60
            );
            if i == 25 {
                let needle = line
                    .find("\"input_tokens\":1000")
                    .ok_or_else(|| std::io::Error::other("missing needle"))?;
                edit_pos = Some(
                    u64::try_from(body.len() + needle + "\"input_tokens\":".len())
                        .map_err(std::io::Error::other)?,
                );
            }
            body.push_str(&line);
        }
        let pos = edit_pos.ok_or_else(|| std::io::Error::other("missing edit_pos"))?;
        let total_len = u64::try_from(body.len()).map_err(std::io::Error::other)?;
        assert!(
            pos > 8 * 1024 && pos + 4 < total_len.saturating_sub(8 * 1024),
            "edit offset {pos} must sit strictly inside the unsampled interior (len={total_len})"
        );
        Ok((body, pos, initial_sum))
    };

    let rewrite_interior_same_mtime =
        |path: &Path, pos: u64, mtime: SystemTime| -> std::io::Result<()> {
            let mut f = fs::OpenOptions::new().read(true).write(true).open(path)?;
            f.seek(SeekFrom::Start(pos))?;
            f.write_all(b"9999")?;
            f.flush()?;
            f.set_modified(mtime)
        };

    // Part A: Shared watcher path (TickParsedCache + shared IncrementalTranscriptCache).
    let tmp_shared = tempfile::tempdir()?;
    let brain_shared = tmp_shared.path().join("brain");
    let s_shared = brain_shared.join("sess-racy-interior");
    fs::create_dir_all(&s_shared)?;
    let tx_shared = s_shared.join("transcript.jsonl");
    let (body, edit_pos, initial_sum) = make_large_transcript()?;
    fs::write(&tx_shared, &body)?;
    let mtime = fs::metadata(&tx_shared)?.modified()?;
    let mtime_ns = mtime.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());

    let roots_shared = vec![brain_shared];
    let win1 = DashboardTimeWindow::default();
    let win2 = DashboardTimeWindow {
        since_ms: parse_time_ms(Some("2026-12-24T00:00:00.000Z")),
        until_ms: None,
        ..DashboardTimeWindow::default()
    };
    let mut disc_cache = super::CorpusDiscoveryCache::default();
    let disc = disc_cache.discover(&roots_shared, mtime_ns + 1_500_000_000);
    let mut cache1 = TranscriptCorpusCache::new();
    let mut cache2 = TranscriptCorpusCache::new();
    let mut incremental = IncrementalTranscriptCache::new();
    let mut tick1 = TickParsedCache::default();

    // Tick 1 (unsettled: mtime + 1.5s). Window 2 inherits unsettled status via TickParsedCache.
    let (r1, _) = cache1.refresh_from_discovered_shared(
        &disc,
        win1,
        None,
        true,
        &|| mtime_ns + 1_500_000_000,
        Some(super::SharedRefreshCaches {
            incremental: &mut incremental,
            tick: Some(&mut tick1),
        }),
    );
    let (r2, _) = cache2.refresh_from_discovered_shared(
        &disc,
        win2,
        None,
        true,
        &|| mtime_ns + 2_500_000_000,
        Some(super::SharedRefreshCaches {
            incremental: &mut incremental,
            tick: Some(&mut tick1),
        }),
    );
    assert_eq!(
        r1.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(initial_sum)
    );
    assert_eq!(
        r2.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(initial_sum)
    );
    assert_eq!(incremental.stats().full_parses, 1);
    assert_eq!(incremental.stats().incremental_hits, 0);

    // Finish flushing an interior edit (1000 -> 9999) preserving exact length, inode, head/tail
    // SHA-256 windows, and mtime.
    rewrite_interior_same_mtime(&tx_shared, edit_pos, mtime)?;

    // Tick 2 (settled: mtime + 5s): unsettled retry MUST force a full byte-0 parse.
    let mut tick2 = TickParsedCache::default();
    let (r1_next, _) = cache1.refresh_from_discovered_shared(
        &disc,
        win1,
        None,
        true,
        &|| mtime_ns + 5_000_000_000,
        Some(super::SharedRefreshCaches {
            incremental: &mut incremental,
            tick: Some(&mut tick2),
        }),
    );
    let (r2_next, _) = cache2.refresh_from_discovered_shared(
        &disc,
        win2,
        None,
        true,
        &|| mtime_ns + 5_000_000_000,
        Some(super::SharedRefreshCaches {
            incremental: &mut incremental,
            tick: Some(&mut tick2),
        }),
    );
    let updated_sum = initial_sum + 8999;
    assert!(r1_next.changed);
    assert!(r2_next.changed);
    assert_eq!(
        r1_next.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(updated_sum)
    );
    assert_eq!(
        r2_next.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(updated_sum)
    );
    assert_eq!(incremental.stats().full_parses, 2);
    assert_eq!(incremental.stats().incremental_hits, 0);

    // Tick 3 (settled: mtime + 10s): both windows now hit cache cleanly with 0 parses.
    let (r1_cached, _) = cache1.refresh_from_discovered_shared(
        &disc,
        win1,
        None,
        true,
        &|| mtime_ns + 10_000_000_000,
        Some(super::SharedRefreshCaches {
            incremental: &mut incremental,
            tick: None,
        }),
    );
    let (r2_cached, _) = cache2.refresh_from_discovered_shared(
        &disc,
        win2,
        None,
        true,
        &|| mtime_ns + 10_000_000_000,
        Some(super::SharedRefreshCaches {
            incremental: &mut incremental,
            tick: None,
        }),
    );
    assert!(!r1_cached.changed);
    assert_eq!(r1_cached.progress.files_parsed, 0);
    assert_eq!(r1_cached.progress.files_cached, 1);
    assert!(!r2_cached.changed);
    assert_eq!(r2_cached.progress.files_parsed, 0);
    assert_eq!(r2_cached.progress.files_cached, 1);

    // Part B: Standalone refresh_corpus_with_clock path (no TickParsedCache).
    let tmp_single = tempfile::tempdir()?;
    let s_single = tmp_single.path().join("sess-single");
    fs::create_dir_all(&s_single)?;
    let tx_single = s_single.join("transcript.jsonl");
    fs::write(&tx_single, &body)?;
    let single_mtime = fs::metadata(&tx_single)?.modified()?;
    let single_mtime_ns = single_mtime
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let roots_single = vec![tmp_single.path().to_path_buf()];
    let mut single_cache = TranscriptCorpusCache::new();

    // Unsettled read at mtime + 1.5s.
    let s1 = single_cache.refresh_corpus_with_clock(
        &roots_single,
        win1,
        None,
        &|| single_mtime_ns + 1_500_000_000,
        None,
    );
    assert_eq!(
        s1.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(initial_sum)
    );
    assert_eq!(single_cache.incremental_stats().full_parses, 1);

    // Interior edit with same length and mtime; retry while STILL unsettled (mtime + 1.8s).
    rewrite_interior_same_mtime(&tx_single, edit_pos, single_mtime)?;
    let s2 = single_cache.refresh_corpus_with_clock(
        &roots_single,
        win1,
        None,
        &|| single_mtime_ns + 1_800_000_000,
        None,
    );
    assert!(s2.changed);
    assert_eq!(
        s2.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(updated_sum)
    );
    assert_eq!(single_cache.incremental_stats().full_parses, 2);
    assert_eq!(single_cache.incremental_stats().incremental_hits, 0);

    // Retry once settled (mtime + 5s) -> still forces full parse since s2 was unsettled, then settles.
    let s3 = single_cache.refresh_corpus_with_clock(
        &roots_single,
        win1,
        None,
        &|| single_mtime_ns + 5_000_000_000,
        None,
    );
    assert!(!s3.changed);
    assert_eq!(single_cache.incremental_stats().full_parses, 3);
    assert_eq!(single_cache.incremental_stats().incremental_hits, 0);

    // Next read hits cache with 0 parses.
    let s4 = single_cache.refresh_corpus_with_clock(
        &roots_single,
        win1,
        None,
        &|| single_mtime_ns + 10_000_000_000,
        None,
    );
    assert!(!s4.changed);
    assert_eq!(s4.progress.files_parsed, 0);
    assert_eq!(s4.progress.files_cached, 1);

    // Subsequent settled append takes the fast incremental tail-only path.
    let mut appended = String::new();
    let _ = writeln!(
        appended,
        "{{\"step_index\":60,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
         \"created_at\":\"2026-12-25T11:30:00.000Z\",\"input_tokens\":500,\
         \"cache_read_tokens\":1000,\"output_tokens\":20}}"
    );
    {
        let mut f = fs::OpenOptions::new().append(true).open(&tx_single)?;
        f.write_all(appended.as_bytes())?;
    }
    let appended_mtime_ns = fs::metadata(&tx_single)?
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(single_mtime_ns + 1_000_000_000, |d| d.as_nanos());
    let s5 = single_cache.refresh_corpus_with_clock(
        &roots_single,
        win1,
        None,
        &|| appended_mtime_ns + 5_000_000_000,
        None,
    );
    assert!(s5.changed);
    assert_eq!(
        s5.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(updated_sum + 500)
    );
    assert_eq!(single_cache.incremental_stats().incremental_hits, 1);
    assert_eq!(
        single_cache.incremental_stats().bytes_read_incremental,
        u64::try_from(appended.len()).unwrap_or(0)
    );
    Ok(())
}

//! Regression tests for unified incremental tail parsing, unsettled retry safety, and
//! opened-handle metadata binding inside [`super::TranscriptCorpusCache`].

use std::fmt::Write as _;
use std::fs;
use std::io::{Seek, SeekFrom, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::phase2::benchmark::parse_time_ms;

use super::{DashboardTimeWindow, TranscriptCorpusCache, system_time_to_epoch_ns};

#[test]
fn unified_corpus_and_incremental_cache_shares_single_tail_parse_across_windows()
-> std::io::Result<()> {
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
            days: Some(30),
        },
        DashboardTimeWindow {
            since_ms: parse_time_ms(Some("2026-12-24T00:00:00.000Z")),
            until_ms: None,
            days: Some(1),
        },
    ];

    let mut cache = TranscriptCorpusCache::new();

    // Tick 1: active transcript is parsed once for full-covering windows (and reuses verified
    // 0-byte incremental state for the straddling 1d slice).
    let mtime_ns = fs::metadata(&tx)?
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let now_tick1 = mtime_ns + 5_000_000_000;
    let query1: Vec<_> = windows.iter().map(|&w| (w, 0u64)).collect();
    let batch1 = cache.refresh_windows_batch(&roots, &query1, &|| now_tick1);
    for (idx, (entry, &win)) in batch1.iter().zip(&windows).enumerate() {
        let Some((res, _)) = entry.as_ref() else {
            return Err(std::io::Error::other(format!("window {idx} missing")));
        };
        let cold = TranscriptCorpusCache::new().refresh_corpus(&roots, win, None);
        assert_eq!(res.sessions, cold.sessions);
    }
    let Some((r_all1, g_all1)) = batch1[0].as_ref() else {
        return Err(std::io::Error::other("window 0 missing"));
    };
    let Some((r_30d1, g_30d1)) = batch1[1].as_ref() else {
        return Err(std::io::Error::other("window 1 missing"));
    };
    let Some((_, g_1d1)) = batch1[2].as_ref() else {
        return Err(std::io::Error::other("window 2 missing"));
    };
    assert!(Arc::ptr_eq(&r_all1.sessions[0], &r_30d1.sessions[0]));
    assert_eq!(cache.incremental_stats().full_parses, 1);
    assert_eq!(cache.incremental_stats().incremental_hits, 0);
    assert_eq!(cache.incremental_stats().bytes_read_incremental, 0);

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
    let bytes_before = cache.incremental_stats().bytes_read_incremental;
    let query2 = [
        (windows[0], *g_all1),
        (windows[1], *g_30d1),
        (windows[2], *g_1d1),
    ];
    let batch2 = cache.refresh_windows_batch(&roots, &query2, &|| now_tick2);
    for (idx, (entry, &win)) in batch2.iter().zip(&windows).enumerate() {
        let Some((res, _)) = entry.as_ref() else {
            return Err(std::io::Error::other(format!(
                "tick 2 window {idx} missing"
            )));
        };
        assert!(res.changed);
        let cold = TranscriptCorpusCache::new().refresh_corpus(&roots, win, None);
        assert_eq!(res.sessions, cold.sessions);
    }
    assert_eq!(cache.incremental_stats().full_parses, 1);
    assert_eq!(cache.incremental_stats().incremental_hits, 1);
    assert_eq!(
        cache.incremental_stats().bytes_read_incremental - bytes_before,
        u64::try_from(appended.len()).unwrap_or(0),
        "tick 2 must read only the newly appended tail bytes once across all 3 windows"
    );
    Ok(())
}

#[test]
fn unsettled_retry_forces_full_parse_on_interior_edit_across_single_and_shared_windows()
-> std::io::Result<()> {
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

    // Part A: Shared multi-window watcher batch.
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
        days: Some(1),
    };
    let mut cache = TranscriptCorpusCache::new();

    // Tick 1 (unsettled: mtime + 1.5s). Window 2 shares Window 1's unsettled parse within the
    // batch while leaving the entry unsettled for the next tick.
    let b1 = cache.refresh_windows_batch(&roots_shared, &[(win1, 0), (win2, 0)], &|| {
        mtime_ns + 1_500_000_000
    });
    let Some((r1, g1)) = b1[0].as_ref() else {
        return Err(std::io::Error::other("b1[0] missing"));
    };
    let Some((r2, g2)) = b1[1].as_ref() else {
        return Err(std::io::Error::other("b1[1] missing"));
    };
    assert_eq!(
        r1.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(initial_sum)
    );
    assert_eq!(
        r2.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(initial_sum)
    );
    assert_eq!(cache.incremental_stats().full_parses, 1);
    assert_eq!(cache.incremental_stats().incremental_hits, 0);

    // Finish flushing an interior edit (1000 -> 9999) preserving exact length, inode, head/tail
    // SHA-256 windows, and mtime.
    rewrite_interior_same_mtime(&tx_shared, edit_pos, mtime)?;

    // Tick 2 (settled: mtime + 5s): unsettled retry MUST force a full byte-0 parse.
    let b2 = cache.refresh_windows_batch(&roots_shared, &[(win1, *g1), (win2, *g2)], &|| {
        mtime_ns + 5_000_000_000
    });
    let Some((r1_next, g1_next)) = b2[0].as_ref() else {
        return Err(std::io::Error::other("b2[0] missing"));
    };
    let Some((r2_next, g2_next)) = b2[1].as_ref() else {
        return Err(std::io::Error::other("b2[1] missing"));
    };
    let updated_sum = initial_sum + 8999;
    assert_eq!(
        r1_next.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(updated_sum)
    );
    assert_eq!(
        r2_next.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(updated_sum)
    );
    assert_eq!(cache.incremental_stats().full_parses, 2);
    assert_eq!(cache.incremental_stats().incremental_hits, 0);

    // Tick 3 (settled: mtime + 10s): idle batch returns None for both windows with 0 parses.
    let b3 = cache.refresh_windows_batch(
        &roots_shared,
        &[(win1, *g1_next), (win2, *g2_next)],
        &|| mtime_ns + 10_000_000_000,
    );
    assert!(b3.iter().all(Option::is_none));

    // Part B: Standalone refresh_corpus_with_clock path.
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
    let s1 = single_cache.refresh_corpus_with_clock(&roots_single, win1, None, &|| {
        single_mtime_ns + 1_500_000_000
    });
    assert_eq!(
        s1.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(initial_sum)
    );
    assert_eq!(single_cache.incremental_stats().full_parses, 1);

    // Interior edit with same length and mtime; retry while STILL unsettled (mtime + 1.8s).
    rewrite_interior_same_mtime(&tx_single, edit_pos, single_mtime)?;
    let s2 = single_cache.refresh_corpus_with_clock(&roots_single, win1, None, &|| {
        single_mtime_ns + 1_800_000_000
    });
    assert!(s2.changed);
    assert_eq!(
        s2.sessions.first().map(|s| s.bench.total_input_tokens),
        Some(updated_sum)
    );
    assert_eq!(single_cache.incremental_stats().full_parses, 2);
    assert_eq!(single_cache.incremental_stats().incremental_hits, 0);

    // Retry once settled (mtime + 5s) -> still forces full parse since s2 was unsettled, then settles.
    let s3 = single_cache.refresh_corpus_with_clock(&roots_single, win1, None, &|| {
        single_mtime_ns + 5_000_000_000
    });
    assert!(!s3.changed);
    assert_eq!(single_cache.incremental_stats().full_parses, 3);
    assert_eq!(single_cache.incremental_stats().incremental_hits, 0);

    // Next read hits cache with 0 parses.
    let s4 = single_cache.refresh_corpus_with_clock(&roots_single, win1, None, &|| {
        single_mtime_ns + 10_000_000_000
    });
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
    let s5 = single_cache.refresh_corpus_with_clock(&roots_single, win1, None, &|| {
        appended_mtime_ns + 5_000_000_000
    });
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

#[test]
fn concurrent_replacement_is_stamped_with_opened_handle_metadata_not_pre_open_probe()
-> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let sess = tmp.path().join("sess-toctou");
    fs::create_dir_all(&sess)?;
    let tx = sess.join("transcript.jsonl");

    let original = concat!(
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",",
        "\"created_at\":\"2026-12-25T10:00:00.000Z\",\"input_tokens\":111,",
        "\"cache_read_tokens\":0,\"output_tokens\":10}\n"
    );
    let replacement = concat!(
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",",
        "\"created_at\":\"2026-12-25T10:00:00.000Z\",\"input_tokens\":999999,",
        "\"cache_read_tokens\":0,\"output_tokens\":10}\n"
    );
    #[expect(
        clippy::duration_suboptimal_units,
        reason = "Unix epoch timestamp in seconds matches adjacent t_repl fixture"
    )]
    let t_orig = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_100);
    let t_repl = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_200);
    fs::write(&tx, original)?;
    fs::File::options()
        .write(true)
        .open(&tx)?
        .set_modified(t_orig)?;

    let roots = vec![tmp.path().to_path_buf()];
    let settled_clock = u128::try_from(system_time_to_epoch_ns(t_repl))
        .unwrap_or(0)
        .saturating_add(10_000_000_000);
    let mut cache = TranscriptCorpusCache::new();
    let win = DashboardTimeWindow::default();

    // Swap in `replacement` right after `discover_and_probe` (call 0) and right before the worker
    // opens the file (call 1), simulating a concurrent replacement between stat and File::open.
    let clock_calls = std::sync::atomic::AtomicUsize::new(0);
    let r_swapped = cache.refresh_corpus_with_clock(&roots, win, None, &|| {
        let n = clock_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 1 {
            let _ = fs::write(&tx, replacement);
            if let Ok(f) = fs::File::options().write(true).open(&tx) {
                let _ = f.set_modified(t_repl);
            }
        }
        settled_clock
    });
    assert_eq!(
        r_swapped
            .sessions
            .first()
            .map(|s| s.bench.total_input_tokens),
        Some(999_999)
    );

    // Restore the original file with its original length and mtime. Because the cache entry was
    // stamped with the opened handle's actual metadata (`t_repl`, replacement len) rather than
    // the pre-open probe (`t_orig`, original len), the next refresh MUST detect the mismatch and
    // re-parse `original` instead of serving stale `999_999`.
    fs::write(&tx, original)?;
    fs::File::options()
        .write(true)
        .open(&tx)?
        .set_modified(t_orig)?;

    let r_restored = cache.refresh_corpus_with_clock(&roots, win, None, &|| settled_clock);
    assert_eq!(r_restored.progress.files_parsed, 1);
    assert_eq!(
        r_restored
            .sessions
            .first()
            .map(|s| s.bench.total_input_tokens),
        Some(111),
        "restoring the original file after a concurrent replacement must never inherit the replacement's parse"
    );
    Ok(())
}

#[test]
fn incremental_tail_update_mutates_retained_state_in_place_without_cloning() -> std::io::Result<()>
{
    let tmp = tempfile::tempdir()?;
    let sess = tmp.path().join("sess-in-place");
    fs::create_dir_all(&sess)?;
    let tx = sess.join("transcript.jsonl");

    // 45 steps -> Vec capacity is 64 (strictly > 45), so appending 1 step mutates the existing
    // Vec buffer at the exact same address iff `Arc::try_unwrap` succeeds without cloning.
    let mut body = String::new();
    for i in 0..45usize {
        let _ = writeln!(
            body,
            "{{\"step_index\":{i},\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
             \"created_at\":\"2026-12-25T10:{:02}:00.000Z\",\"input_tokens\":100,\
             \"cache_read_tokens\":500,\"output_tokens\":10}}",
            i % 60
        );
    }
    fs::write(&tx, &body)?;
    #[expect(
        clippy::duration_suboptimal_units,
        reason = "Unix epoch timestamp in seconds matches adjacent t2 fixture"
    )]
    let t1 = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_100);
    let t2 = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_200);
    fs::File::options()
        .write(true)
        .open(&tx)?
        .set_modified(t1)?;

    let roots = vec![tmp.path().to_path_buf()];
    let clock1 = u128::try_from(system_time_to_epoch_ns(t1))
        .unwrap_or(0)
        .saturating_add(5_000_000_000);
    let mut cache = TranscriptCorpusCache::new();
    let win = DashboardTimeWindow::default();
    let _ = cache.refresh_corpus_with_clock(&roots, win, None, &|| clock1);

    let Some((ptr_before, has_spare)) = cache.incremental_steps_buf_ptr_and_spare(&tx) else {
        return Err(std::io::Error::other("missing retained incremental state"));
    };
    assert!(
        has_spare,
        "test fixture requires spare Vec capacity so in-place push does not reallocate"
    );

    {
        let mut f = fs::OpenOptions::new().append(true).open(&tx)?;
        f.write_all(
            b"{\"step_index\":45,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
              \"created_at\":\"2026-12-25T11:00:00.000Z\",\"input_tokens\":250,\
              \"cache_read_tokens\":500,\"output_tokens\":10}\n",
        )?;
    }
    fs::File::options()
        .write(true)
        .open(&tx)?
        .set_modified(t2)?;
    let clock2 = u128::try_from(system_time_to_epoch_ns(t2))
        .unwrap_or(0)
        .saturating_add(5_000_000_000);
    let r2 = cache.refresh_corpus_with_clock(&roots, win, None, &|| clock2);
    assert_eq!(cache.incremental_stats().incremental_hits, 1);
    assert_eq!(r2.sessions[0].turns.len(), 46);

    let Some((ptr_after, _)) = cache.incremental_steps_buf_ptr_and_spare(&tx) else {
        return Err(std::io::Error::other("missing updated incremental state"));
    };
    assert_eq!(
        ptr_after, ptr_before,
        "worker must move Arc<IncrementalFileState> with strong_count == 1 so Arc::try_unwrap mutates in place"
    );
    Ok(())
}

#[test]
fn refresh_windows_batch_marks_sibling_changed_when_earlier_window_replaces_entry_unchanged()
-> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let sess = tmp.path().join("sess-sibling-changed");
    fs::create_dir_all(&sess)?;
    let tx = sess.join("transcript.jsonl");

    // Anchor at 2026-12-20T00:00:00Z: W_1d starts 2026-12-19, W_7d starts 2026-12-13.
    let now_ms = 1_797_724_800_000_i64;
    let w_1d = DashboardTimeWindow {
        since_ms: Some(now_ms - 86_400_000),
        until_ms: None,
        days: Some(1),
    };
    let w_7d = DashboardTimeWindow {
        since_ms: Some(now_ms - 7 * 86_400_000),
        until_ms: None,
        days: Some(7),
    };

    // Initially 3 days old (2026-12-17): inside W_7d, outside W_1d.
    let step_3d = concat!(
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",",
        "\"created_at\":\"2026-12-17T00:00:00Z\",\"input_tokens\":100,",
        "\"cache_read_tokens\":0,\"output_tokens\":10}\n"
    );
    let t1 = UNIX_EPOCH + std::time::Duration::from_secs(1_797_724_000);
    let t2 = UNIX_EPOCH + std::time::Duration::from_secs(1_797_724_100);
    fs::write(&tx, step_3d)?;
    fs::File::options()
        .write(true)
        .open(&tx)?
        .set_modified(t1)?;

    let roots = vec![tmp.path().to_path_buf()];
    let clock1 = u128::try_from(system_time_to_epoch_ns(t1))
        .unwrap_or(0)
        .saturating_add(5_000_000_000);
    let mut cache = TranscriptCorpusCache::new();
    // Warm W_7d then W_1d so both windows start at the exact same settled corpus_generation
    // (steady state after an idle watcher tick): W_7d has [S0], W_1d has [].
    let r_init_7d = cache.refresh_corpus_with_clock(&roots, w_7d, None, &|| clock1);
    let r_init_1d = cache.refresh_corpus_with_clock(&roots, w_1d, None, &|| clock1);
    assert_eq!(r_init_7d.sessions.len(), 1);
    assert_eq!(r_init_1d.sessions.len(), 0);
    let synced_gen = cache.generation();

    // Rewrite to a 10-day-old step (2026-12-10, outside both W_1d and W_7d).
    // W_1d stays Empty (unchanged), replaces the cache entry, and bumps corpus_generation.
    // W_7d hits the freshly replaced entry as Empty (dropping its session) and MUST report changed.
    let step_10d = concat!(
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",",
        "\"created_at\":\"2026-12-10T00:00:00Z\",\"input_tokens\":100,",
        "\"cache_read_tokens\":0,\"output_tokens\":10,\"extra\":\"pad\"}\n"
    );
    fs::write(&tx, step_10d)?;
    fs::File::options()
        .write(true)
        .open(&tx)?
        .set_modified(t2)?;
    let clock2 = u128::try_from(system_time_to_epoch_ns(t2))
        .unwrap_or(0)
        .saturating_add(5_000_000_000);

    let batch2 =
        cache.refresh_windows_batch(&roots, &[(w_1d, synced_gen), (w_7d, synced_gen)], &|| {
            clock2
        });
    let Some((r2_1d, _)) = batch2[0].as_ref() else {
        return Err(std::io::Error::other("batch2 w_1d missing"));
    };
    let Some((r2_7d, _)) = batch2[1].as_ref() else {
        return Err(std::io::Error::other("batch2 w_7d missing"));
    };
    assert_eq!(r2_1d.sessions.len(), 0);
    assert!(!r2_1d.changed);
    assert_eq!(r2_7d.sessions.len(), 0);
    assert!(
        r2_7d.changed,
        "W_7d dropped its session after W_1d replaced the entry and must report changed == true"
    );
    Ok(())
}

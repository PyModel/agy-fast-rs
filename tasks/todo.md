# Live telemetry trace and multi-instance robustness

Branch: `fix/telemetry-drop-accounting` (base: `main`, `32b3565`, v0.8.0). Owner go-ahead: 2026-12-21.

## Live baseline (2026-12-21, read-only)

- 13 `agy-fast-mcp` servers ran at once: 12 under `agy` CLI sessions and 1 under a T3 Code ACP session. Servers started before the 0.8.0 install still run 0.7.2 until their session restarts.
- Auto-update: the last check, 42 min before v0.8.0 was published, saw 0.7.2. Checks run only from `session-start` in non-subagent sessions, at most every 4 h, so none was due yet. The owner applied 0.8.0 with `agy-fast update`. No defect.
- Reconciliation, per call (`call_mcp_tool` and its positional result in the agy transcript) against telemetry events:
  - T3 ACP store, 24 h: 696 calls reached the server, 696 events; 11 `(ws, tool)` buckets, 0 mismatches; server-side errors 11 = 11. 3 calls that agy rejected as INVALID never reached the server and correctly have no event.
  - `~/.gemini` store since telemetry began: Desktop calls match events, except 5 `batch_search` events on the plugin dir. Those were doctor smoke probes of v0.7.0, fixed in v0.7.1 (`e4c5114`).
  - 6 `cli` events: each matches a `--cli` command run from another agent session, to the second.
  - Routing reminders: 3 injected after the 0.8.0 install, 3 events.
  - `session_start`: 20 new Desktop/CLI transcripts in 6.7 h, 16 events. 2 were sandboxed test sessions. 2 real sessions have no event, and nothing records why (D2).
- `agy` CLI sessions: 1 of 173 transcripts in 3 days called any MCP tool (an agy-fast `batch_search`), against 398 read-only shell searches in 6 h. The tools are exposed; the sessions' own large task briefs dominate tool choice. Outside this repo (O1).

## Acceptance

- [x] `D1` `droppedEvents` in `telemetry summary`, `--json` and `doctor` counts events an MCP server failed to record (full queue, failed serialize, unusable dir, failed append). It is read from the store, not the reader's own counter. The next recorded event carries the count (`dropped`); a server with no later event writes one `telemetry_gap` marker at shutdown, which readers keep out of call stats. Red test first.
- [x] `D2` Every `session-start` run with telemetry on leaves exactly one event: `no_payload`, `stdin_timeout` and `no_workspace` record `ok: false`; an empty message records `ok: true` with 0 bytes. Red test first.
- [x] `D3` A short write (full disk) no longer glues the next record onto the fragment: when the file does not end in a newline, the next record starts with one, so the fragment stays one corrupt line. Clean files keep one record per line, no blank lines. Red test first.
- [x] `H1` 110 servers x 90 calls + 110 session-starts + 110 routing conversations + a reader every 200 ms: 9,900 calls = 9,900 events, 110/110 snapshots and events, 110/110 reminders and events, 2 segments (rotation crossed, nothing evicted), 0 torn, 0 oversize, reader 0 corrupt, 0 harness events in the real stores. Same result on 0.8.0.
- [x] `H2` Faults on the candidate, 0 failed tool calls in every one: `kill -9` of 10/30 servers (1,474 = 1,474 events), read-only dir (1,800 = 1,800), symlink swap (1,123 events + 677 dropped = 1,800; nothing written through the link), corrupt `config.json` (exact), held `update.lock` (exact), full disk on a 16 MiB image (211 events + 1,189 dropped = 1,400; 1 corrupt fragment). `rm -rf` of the store: the directory comes back; the deleted events are gone by definition.
- [x] `H3` APFS: concurrent single `O_APPEND` writes stay whole up to 1 MiB with 64 writers (0 torn of 12,800 / 640). Records are capped at 2,050 B. Tearing was seen only from short writes (D3). Network filesystems not measured.
- [x] Full gate `./scripts/check.sh`: all checks passed, 287 tests.
- [x] PR #33 to `main`; required CI passed on `429032f`.
- [x] CodeRabbit review on `429032f` handled (R1–R8 below). Merge authorized by the owner after the review; release and reinstall still wait for the owner.

## Evidence notes

- Baseline 0.8.0 under the same faults, 0 reported as dropped: symlink swap recorded 629 of 1,800 calls (1,171 lost), full disk 210 of 1,400 (1,190 lost), and the short write swallowed the next record.
- First harness runs showed 48/110 snapshots and 39/110 reminders missing. Cause: the harness's busy event loop wrote hook payloads late, so hooks hit their 1.5 s / 1.0 s stdin timeouts. With payloads written at spawn (as a host does) both are 110/110. A late host payload still times out by design; D2 now records it as `stdin_timeout`.
- A first D3 fix that started every record with a newline broke a test that parses each line strictly; the final fix adds the newline only after a fragment.
- `d1_doctor_stops_every_process_of_a_probe_that_hangs` failed once in a gate run at host load average 58 and passed 3/3 on rerun; it does not touch this change.
- The stress harness (Python, sandboxed `HOME`) is not committed.

## Findings

- `D1` confirmed and fixed: `aggregate_events` and `doctor` called `dropped_event_count()` in the reader process; MCP drops and failed appends were never persisted.
- `D2` confirmed and fixed: `run_session_start_with_payload` returned `{}` without telemetry on three paths.
- `D3` confirmed and fixed: a short write left a fragment that swallowed the next record.
- `O1` `agy` CLI sessions rarely use agy-fast; reported to the owner, no change here.
- Accepted limit: a one-shot `--cli` or hook run that cannot write is lost uncounted (seen once: 1 of 30 routing reminders during the symlink window).

## CodeRabbit review (PR #33, `429032f`)

- `R1` fixed: docs said every `session-start` that injected nothing is `ok: false`; an empty message is `ok: true`.
- `R2` fixed: an append that stored complete JSON but not its newline counted the record as lost, and the next carrier counted it again. `write_record` now counts a record as stored once its JSON is complete; unit test covers 8/7/6/0 bytes of room.
- `R3` fixed: `close_background` gave up at once on a full queue. It now retries until the deadline and waits for the ack with the remaining time.
- `R4` fixed: the tail check reopened the path, so after a rotation it could inspect another segment, and it opened without `O_NONBLOCK` or the regular-file check. It now reads through the validated append handle (`open_append_nofollow` opens read-write).
- `R5` documented, not fixed: the carried count keeps no tool, workspace or time of the lost calls, so filtered `droppedEvents` follow the carrier. Recording per-tool loss scope needs a schema change; DECLINED_OPTIONAL for this PR, only the unfiltered total is exact.
- `R6` documented: the shutdown marker is lost if it cannot be written within 200 ms or the process dies first; counts that exist only in memory cannot survive process exit.
- `R7` residual: another writer can leave a fragment between the tail check and the append. Fragments come only from short writes (full disk), when every writer is failing; no lock was added.
- `R9` fixed (CodeRabbit follow-up on `4caf4e1`, pre-existing in `write_all`): a retry after a short write could land after another process's append and split the record while reporting it stored. `write_record` now writes once and treats a short write as final; unit test covers it.
- `R10` fixed (docs): `--tool telemetry_gap` does select gap records, the unfiltered total omits losses that never reached a record, and the 200 ms shutdown wait is approximate.
- `R8` residual: an older reader counts a `telemetry_gap` record as one call; keep readers updated (already stated in the PR).

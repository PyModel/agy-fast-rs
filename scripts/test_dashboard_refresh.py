#!/usr/bin/env python3
"""Runs the refresh code of the dashboard's app.js under Node with a fake clock, fetch and EventSource."""

from __future__ import annotations

import json
import re
import shutil
import subprocess
import unittest
from pathlib import Path

APP_JS = Path(__file__).resolve().parent.parent / "src/phase2/dashboard/assets/app.js"

HARNESS = r"""
let now = 0, timers = [], nextId = 1, latency = 20, failing = false, running = 0, stream = null, visible = null;
let calendarLatency = 20;
const log = {starts: [], ends: [], rendered: 0, overlap: 0, calendars: 0, calendarShown: 0};
const setTimeout = (f, ms) => (timers.push({id: nextId, at: now + (ms || 0), f}), nextId++);
const clearTimeout = id => { timers = timers.filter(t => t.id !== id); };
const Date = {now: () => now};
const D = {hidden: false};
const on = (e, t, f) => { if (e === D && t === "visibilitychange") visible = f; else e.listeners[t] = f; };
const node = {}, $ = () => node, FS = [], qs = w => w ? "days=all" : "days=7", syncDd = () => {}, er = () => {}, st = () => {},
  pg = () => {}, rCal = () => { log.calendarShown++; }, ren = s => { S.snap = s; log.rendered++; };
const AbortSignal = {timeout: ms => ms};
const calendar = () => new Promise(resolve => {
  log.calendars++;
  setTimeout(() => resolve({ok: true, json: () => ({})}), calendarLatency);
});
const fetch = (url, {signal} = {}) => url.includes("days=all") ? calendar() : new Promise((resolve, reject) => {
  log.starts.push(now);
  log.overlap = Math.max(log.overlap, ++running);
  const fails = failing;
  setTimeout(() => {
    running--;
    log.ends.push(now);
    fails || latency > signal ? reject(new Error("offline")) : resolve({ok: true, json: () => ({transcriptStatus: "ready"})});
  }, Math.min(latency, signal ?? Infinity));
});
class EventSource { constructor() { this.listeners = {}; stream = this; } close() {} }
const settle = async () => { for (let i = 0; i < 8; i++) await null; };
const advance = async ms => {
  const end = now + ms;
  for (;;) {
    await settle();
    const due = timers.filter(t => t.at <= end).sort((a, b) => a.at - b.at || a.id - b.id)[0];
    if (!due) break;
    now = due.at;
    clearTimeout(due.id);
    due.f();
  }
  now = end;
  await settle();
};
const version = v => stream.listeners.versions({data: String(v)});
const start = async () => { go(); stream.onopen(); version(1); await advance(2000); log.starts = []; log.ends = []; log.overlap = 0; };
"""

SCENARIOS = {
    # An event every 100 ms never leaves the 150 ms that the debounce waits for.
    "busy": "await start(); for (let v = 2; v < 42; v++) { version(v); await advance(100); }"
    " const during = log.starts.length; await advance(2000); return {during, first: log.starts[0] - 2000, current: S.av === S.lv};",
    "slow": "await start(); latency = 1000; const before = log.rendered;"
    " for (let v = 2; v < 27; v++) { version(v); await advance(200); } const rendered = log.rendered - before; const last = now;"
    " await advance(5000); return {rendered, overlap: log.overlap, current: S.av === S.lv, idle: S.av === S.lv && log.starts.at(-1) >= last - 200};",
    "quiet": "await start(); version(2); await advance(30000); return {starts: log.starts};",
    # A restarted server counts from the same values, so its first event looks like the last one.
    "reconnect": "await start(); stream.onerror(); stream.onopen(); version(1); await advance(5000); return {fetches: log.starts.length};",
    "reconnect_during_fetch": "await start(); latency = 1000; version(2); await advance(300); stream.onerror(); stream.onopen();"
    " version(2); await advance(5000); return {fetches: log.starts.length, overlap: log.overlap};",
    "hidden": "await start(); D.hidden = true; for (let v = 2; v < 9; v++) { version(v); await advance(300); }"
    " stream.onerror(); stream.onopen(); await advance(3000); const hidden = log.starts.length;"
    " D.hidden = false; visible(); await advance(3000); return {hidden, shown: log.starts.length, current: S.av === S.lv};",
    "shown_during_fetch": "await start(); latency = 1000; version(2); await advance(300); D.hidden = true; version(3); await advance(100);"
    " D.hidden = false; visible(); await advance(5000); return {fetches: log.starts.length, overlap: log.overlap, current: S.av === S.lv};",
    "backoff": "await start(); failing = true; version(2); await advance(40000);"
    " return {waits: log.starts.slice(1).map((t, i) => t - log.ends[i])};",
    # The host still sends events while the snapshot fails.
    "backoff_with_events": "await start(); failing = true; for (let v = 2; v < 82; v++) { version(v); await advance(500); }"
    " return {waits: log.starts.slice(1).map((t, i) => t - log.ends[i])};",
    "reconnect_ends_backoff": "await start(); failing = true; version(2); await advance(20000); failing = false; const before = log.starts.length;"
    " stream.onerror(); stream.onopen(); await advance(200); return {fetches: log.starts.length - before, backoff: S.bo};",
    "hung": "await start(); latency = 1e9; version(2); await advance(1000); latency = 20; version(3); await advance(300000);"
    " return {current: S.av === S.lv, idle: timers.length};",
    "calendar": "calendarLatency = 3000; go(); stream.onopen(); for (let v = 1; v < 11; v++) { version(v); await advance(500); }"
    " return {calendars: log.calendars, shown: log.calendarShown};",
    "recovers": "await start(); failing = true; version(2); await advance(9000); failing = false; await advance(12000);"
    " return {current: S.av === S.lv, backoff: S.bo};",
    "new_filters": "await start(); latency = 1000; version(2); await advance(300); const before = log.rendered; go(); stream.onopen();"
    " await advance(900); const stale = log.rendered - before; version(2); await advance(5000); return {stale, current: S.av === S.lv, more: timers.length};",
    "new_filters_after_event": "await start(); latency = 1000; version(2); await advance(50); go(); await advance(900); return {overlap: log.overlap};",
    "old_failure": "await start(); latency = 1000; failing = true; version(2); await advance(300); failing = false; go(); await advance(950);"
    " return {backoff: S.bo, retry: S.rt, running: S.fl};",
    "hidden_before_timer": "await start(); version(2); await advance(50); D.hidden = true; await advance(3000); const hidden = log.starts.length;"
    " D.hidden = false; visible(); await advance(3000); const shown = log.starts.length; D.hidden = true; D.hidden = false; visible(); await advance(3000);"
    " return {hidden, shown, again: log.starts.length};",
    "hidden_during_fetch": "await start(); latency = 1000; version(2); await advance(300); D.hidden = true; visible(); D.hidden = false; visible();"
    " await advance(5000); return {fetches: log.starts.length};",
    "offline": "await start(); S.off = 1; version(2); stream.onopen(); visible(); await advance(5000); return {fetches: log.starts.length};",
}


@unittest.skipUnless(shutil.which("node"), "Node is not installed")
class DashboardRefreshTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        source = APP_JS.read_text(encoding="utf-8")
        state = re.search(r"\bS=\{snap:null.*?\bf:\{\}.*?\}", source)
        refresh = re.search(r"\bfetCal=\(\)=>\{.*?(?=,\s*bind=\(\)=>\{)", source, re.S)
        shown = re.search(r'on\(D,"visibilitychange".*?\}\);', source)
        assert state and refresh and shown, "app.js no longer has the refresh code in the expected form"
        cls.code = f"{HARNESS}\nconst {state[0]},{refresh[0]};\n{shown[0]}\n"

    def run_scenario(self, name: str) -> dict:
        script = f"(async()=>{{{self.code}\nconst r=await(async()=>{{{SCENARIOS[name]}}})();console.log(JSON.stringify(r))}})()"
        done = subprocess.run(["node", "-"], input=script, capture_output=True, text=True, timeout=30, check=False)
        self.assertEqual(done.returncode, 0, done.stderr)
        return json.loads(done.stdout)

    def test_steady_events_cannot_postpone_the_refresh(self) -> None:
        result = self.run_scenario("busy")
        self.assertLessEqual(result["first"], 1000)
        self.assertGreaterEqual(result["during"], 3)
        self.assertTrue(result["current"])

    def test_slow_replies_are_shown_and_never_overlap(self) -> None:
        result = self.run_scenario("slow")
        self.assertEqual(result["overlap"], 1)
        self.assertGreaterEqual(result["rendered"], 3)
        self.assertTrue(result["idle"], "one more fetch must follow the last event")

    def test_one_event_causes_one_fetch_after_the_debounce(self) -> None:
        self.assertEqual(self.run_scenario("quiet"), {"starts": [2150]})

    def test_a_reconnect_fetches_even_if_the_version_looks_the_same(self) -> None:
        self.assertEqual(self.run_scenario("reconnect"), {"fetches": 1})
        self.assertEqual(self.run_scenario("reconnect_during_fetch"), {"fetches": 2, "overlap": 1})

    def test_a_hidden_page_waits_until_it_is_shown(self) -> None:
        self.assertEqual(self.run_scenario("hidden"), {"hidden": 0, "shown": 1, "current": True})
        self.assertEqual(self.run_scenario("shown_during_fetch"), {"fetches": 2, "overlap": 1, "current": True})
        self.assertEqual(self.run_scenario("hidden_before_timer"), {"hidden": 0, "shown": 1, "again": 1})
        self.assertEqual(self.run_scenario("hidden_during_fetch"), {"fetches": 1})

    def test_failures_back_off_and_recover(self) -> None:
        self.assertEqual(self.run_scenario("backoff")["waits"], [500, 1000, 2000, 4000, 8000, 10000, 10000])
        self.assertEqual(self.run_scenario("recovers"), {"current": True, "backoff": 500})
        self.assertEqual(self.run_scenario("backoff_with_events")["waits"], [500, 1000, 2000, 4000, 8000, 10000, 10000])
        self.assertEqual(self.run_scenario("reconnect_ends_backoff"), {"fetches": 1, "backoff": 500})

    def test_a_reply_that_never_comes_does_not_stop_the_refresh(self) -> None:
        self.assertEqual(self.run_scenario("hung"), {"current": True, "idle": 0})

    def test_the_calendar_loads_once_while_events_arrive(self) -> None:
        self.assertEqual(self.run_scenario("calendar"), {"calendars": 1, "shown": 1})

    def test_new_filters_replace_the_running_fetch(self) -> None:
        self.assertEqual(self.run_scenario("new_filters"), {"stale": 0, "current": True, "more": 0})
        self.assertEqual(self.run_scenario("new_filters_after_event"), {"overlap": 1})
        self.assertEqual(self.run_scenario("old_failure"), {"backoff": 500, "retry": 0, "running": 1})

    def test_an_offline_page_never_fetches(self) -> None:
        self.assertEqual(self.run_scenario("offline"), {"fetches": 0})


if __name__ == "__main__":
    unittest.main()

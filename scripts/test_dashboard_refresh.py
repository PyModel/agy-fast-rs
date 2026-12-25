#!/usr/bin/env python3
"""Runs the refresh code of the dashboard's app.js under Node with a fake clock, server and page."""

from __future__ import annotations

import json
import re
import shutil
import subprocess
import unittest
from pathlib import Path

APP_JS = Path(__file__).resolve().parent.parent / "src/phase2/dashboard/assets/app.js"

# The fake server counts data versions. `shown` is the version on the page.
HARNESS = r"""
let now = 0, timers = [], nextId = 1, latency = 20, calendarLatency = 20, failing = false;
let version = 1, shown = 0, running = 0, stream = null, visibility = null, filter = 'a', calendar = null;
const log = {starts: [], ends: [], rendered: 0, overlap: 0, calendars: [], calendarsRunning: 0, calendarOverlap: 0, errors: 0};
const setTimeout = (f, ms) => (timers.push({id: nextId, at: now + Math.max(ms || 0, 0), f}), nextId++);
const clearTimeout = id => { timers = timers.filter(t => t.id !== id); };
const performance = {now: () => now}, D = {hidden: false}, node = {}, $ = () => node, FS = [], qs = w => `days=${w || S.win}&tool=${filter}`;
const on = (e, t, f) => { if (e === D) visibility = f; else e.listeners[t] = f; };
const syncDd = () => {}, st = () => {}, pg = () => {}, er = x => { if (x) log.errors++; };
const rCal = c => { calendar = c; }, ren = s => { S.snap = s; shown = s.version; log.rendered++; };
const AbortSignal = {timeout: ms => ms};
const reply = data => ({ok: true, json: async () => data});
const fetch = (url, {signal = Infinity} = {}) => new Promise((resolve, reject) => {
  if (url.includes("days=all") && S.win !== "all") {
    const data = {version, filter};
    log.calendars.push(now);
    log.calendarOverlap = Math.max(log.calendarOverlap, ++log.calendarsRunning);
    setTimeout(() => { log.calendarsRunning--; if (failing) reject(new Error("no reply")); else resolve(reply(data)); }, calendarLatency);
    return;
  }
  log.starts.push(now);
  log.overlap = Math.max(log.overlap, ++running);
  const fails = failing || latency > signal, data = {version};
  setTimeout(() => {
    running--;
    log.ends.push(now);
    if (fails) reject(new Error("no reply")); else resolve(reply(data));
  }, Math.min(latency, signal));
});
class EventSource { constructor() { this.listeners = {}; stream = this; } close() {} }
const settle = async () => { for (let i = 0; i < 20; i++) await null; };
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
const connect = () => { stream.onopen(); stream.listeners.versions({data: ""}); };
const change = () => { version++; stream.listeners.versions({data: ""}); };
const hide = hidden => { D.hidden = hidden; visibility(); };
const current = () => shown === version;
const calendarCurrent = () => S.cal === calendar && calendar.version === version && calendar.filter === filter;
const idle = async () => { const before = log.starts.length; await advance(120000); return log.starts.length === before && !timers.length; };
const waits = () => log.starts.slice(1).map((t, i) => t - log.ends[i]);
const start = async () => { go(); connect(); await advance(2000); log.starts = []; log.ends = []; log.overlap = log.rendered = 0; };
"""

SCENARIOS = {
    "quiet": "await start(); change(); await advance(30000); return {starts: log.starts, current: current()};",
    "busy": "await start(); for (let i = 0; i < 40; i++) { change(); await advance(100); } const during = log.rendered;"
    " await advance(2000); return {first: log.starts[0], during, current: current(), idle: await idle()};",
    "slow": "await start(); latency = 1000; for (let i = 0; i < 25; i++) { change(); await advance(200); } const during = log.rendered;"
    " await advance(5000); return {during, pause: Math.min(...waits()), overlap: log.overlap, current: current(), idle: await idle()};",
    # The new server process can report the version numbers of the old one, so only the reconnect tells.
    "reconnect": "await start(); stream.onerror(); version = 'other data'; connect(); await advance(5000);"
    " return {fetches: log.starts.length, current: current()};",
    "reconnect_during_fetch": "await start(); latency = 1000; change(); await advance(300); stream.onerror(); version = 'other data'; connect();"
    " await advance(5000); return {fetches: log.starts.length, overlap: log.overlap, current: current()};",
    "hidden": "await start(); hide(true); for (let i = 0; i < 7; i++) { change(); await advance(300); } connect(); await advance(3000);"
    " const hidden = log.starts.length; hide(false); await advance(3000); const shown = log.starts.length, fresh = current();"
    " hide(true); hide(false); await advance(3000); return {hidden, shown, fresh, again: log.starts.length};",
    "hidden_before_timer": "await start(); change(); await advance(50); hide(true); await advance(3000); const hidden = log.starts.length;"
    " hide(false); await advance(3000); return {hidden, shown: log.starts.length, current: current()};",
    "hidden_during_fetch": "await start(); latency = 1000; change(); await advance(300); hide(true); hide(false); await advance(5000);"
    " return {fetches: log.starts.length, current: current()};",
    "changed_while_hidden_during_fetch": "await start(); latency = 1000; change(); await advance(300); hide(true); change(); await advance(100);"
    " hide(false); await advance(5000); return {fetches: log.starts.length, overlap: log.overlap, current: current()};",
    "backoff": "await start(); failing = true; change(); await advance(40000); return {waits: waits()};",
    # The server still sends events while the snapshot fails.
    "backoff_with_events": "await start(); failing = true; for (let i = 0; i < 80; i++) { change(); await advance(500); } return {waits: waits()};",
    "recovers": "await start(); failing = true; change(); await advance(9000); failing = false; await advance(12000); const fresh = current();"
    " failing = true; change(); await advance(1000); return {fresh, wait: waits().at(-1)};",
    "reconnect_ends_backoff": "await start(); failing = true; change(); await advance(20000); failing = false; const before = log.starts.length;"
    " stream.onerror(); connect(); await advance(200); return {fetches: log.starts.length - before, current: current()};",
    "shown_page_ends_backoff": "await start(); failing = true; change(); await advance(60000); hide(true); await advance(60000);"
    " log.starts = []; log.ends = []; hide(false); await advance(4000); return {waits: waits()};",
    "new_filters_end_backoff": "await start(); failing = true; change(); await advance(60000); log.starts = []; log.ends = [];"
    " go(); await advance(4000); return {waits: waits()};",
    "hung": "await start(); latency = 1e9; change(); await advance(1000); latency = 20; change(); await advance(300000);"
    " return {current: current(), idle: await idle()};",
    "new_filters": "await start(); latency = 1000; change(); await advance(300); go(); connect(); await advance(900); const stale = log.rendered;"
    " await advance(5000); return {stale, current: current(), idle: await idle()};",
    "new_filters_after_event": "await start(); latency = 1000; change(); await advance(50); go(); await advance(900); return {overlap: log.overlap};",
    "old_failure": "await start(); latency = 1000; failing = true; change(); await advance(300); failing = false; go(); await advance(3000);"
    " return {errors: log.errors, fetches: log.starts.length, current: current()};",
    # The data changes for five minutes, and also while the first calendar request runs.
    "calendar": "calendarLatency = 3000; go(); connect(); for (let i = 0; i < 600; i++) { change(); await advance(500); }"
    " const during = log.calendars.length; await advance(70000);"
    " return {during, overlap: log.calendarOverlap, current: calendarCurrent(), idle: await idle()};",
    "calendar_quiet": "await start(); await advance(70000); const before = log.calendars.length; await advance(600000);"
    " return {more: log.calendars.length - before};",
    "calendar_of_old_filters": "await start(); const before = calendarCurrent(); calendarLatency = 1000; filter = 'b'; go(); await advance(500);"
    " const during = !!S.cal; filter = 'c'; go(); await advance(900); const old = !!S.cal; await advance(2000);"
    " return {before, during, old, after: calendarCurrent()};",
    "calendar_of_other_window": "await start(); const before = log.calendars.length; S.win = '30d'; go(); await advance(1000); const kept = !!S.cal;"
    " const same = log.calendars.length - before; S.win = 'all'; go(); await advance(70000); const all = log.calendars.length - before;"
    " S.win = '7d'; go(); await advance(1000); return {kept, same, all, again: log.calendars.length - before, current: calendarCurrent()};",
    # One change a minute, and each switch away and back comes before the calendar's minute ends.
    "calendar_with_tab_switches": "await start(); let behind = 0; for (let i = 0; i < 20; i++) { change(); await advance(50000);"
    " hide(true); await advance(10000); hide(false); await advance(100); behind = Math.max(behind, version - calendar.version); }"
    " return {followed: behind <= 2};",
    "calendar_retry_with_tab_switch": "failing = true; go(); connect(); failing = false; await advance(2000); filter = 'b'; calendarLatency = 1000;"
    " go(); await advance(500); failing = true; await advance(600); failing = false; hide(true); hide(false); await advance(10000);"
    " return {current: calendarCurrent()};",
    "calendar_retries_when_shown": "await start(); change(); await advance(1000); failing = true; await advance(59500); hide(true); await advance(1000);"
    " failing = false; const before = log.calendars.length; await advance(100000); const hidden = log.calendars.length - before;"
    " hide(false); await advance(61000); return {hidden, current: calendarCurrent()};",
    "offline": "S.off = 1; go(); hide(true); hide(false); await advance(5000); return {fetches: log.starts.length};",
}


@unittest.skipUnless(shutil.which("node"), "Node is not installed")
class DashboardRefreshTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        source = APP_JS.read_text(encoding="utf-8")
        state = re.search(r"\bS=\{snap:null.*?\bf:\{\}.*?\}", source)
        refresh = re.search(r"\bgetSnap=async.*?(?=,\s*bind=\(\)=>\{)", source, re.S)
        visibility = re.search(r'on\(D,"visibilitychange".*\);', source)
        assert state and refresh and visibility, "app.js no longer has the refresh code in the expected form"
        cls.code = f"{HARNESS}\nconst {state[0]},{refresh[0]};\n{visibility[0]}\n"

    def check(self, name: str, **expected: object) -> None:
        script = f"(async()=>{{{self.code}\nconst r=await(async()=>{{{SCENARIOS[name]}}})();console.log(JSON.stringify(r))}})()"
        done = subprocess.run(["node", "-"], input=script, capture_output=True, text=True, timeout=30, check=False)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(json.loads(done.stdout), expected, name)

    def test_one_change_causes_one_fetch(self) -> None:
        self.check("quiet", starts=[2150], current=True)

    def test_steady_changes_do_not_postpone_the_refresh(self) -> None:
        self.check("busy", first=2150, during=20, current=True, idle=True)

    def test_slow_replies_are_shown_and_never_overlap(self) -> None:
        self.check("slow", during=4, pause=150, overlap=1, current=True, idle=True)

    def test_each_reconnect_refreshes(self) -> None:
        self.check("reconnect", fetches=1, current=True)
        self.check("reconnect_during_fetch", fetches=2, overlap=1, current=True)

    def test_a_hidden_page_waits_until_it_is_shown(self) -> None:
        self.check("hidden", hidden=0, shown=1, fresh=True, again=1)
        self.check("hidden_before_timer", hidden=0, shown=1, current=True)
        self.check("hidden_during_fetch", fetches=1, current=True)
        self.check("changed_while_hidden_during_fetch", fetches=2, overlap=1, current=True)

    def test_failures_back_off_and_recover(self) -> None:
        steps = [500, 1000, 2000, 4000, 8000, 10000, 10000]
        self.check("backoff", waits=steps)
        self.check("backoff_with_events", waits=steps)
        self.check("recovers", fresh=True, wait=500)
        self.check("reconnect_ends_backoff", fetches=1, current=True)
        self.check("shown_page_ends_backoff", waits=[500, 1000, 2000])
        self.check("new_filters_end_backoff", waits=[500, 1000, 2000])

    def test_a_reply_that_never_comes_does_not_stop_the_refresh(self) -> None:
        self.check("hung", current=True, idle=True)

    def test_new_filters_replace_the_running_fetch(self) -> None:
        self.check("new_filters", stale=0, current=True, idle=True)
        self.check("new_filters_after_event", overlap=1)
        self.check("old_failure", errors=0, fetches=2, current=True)

    def test_the_calendar_follows_the_data_at_most_once_a_minute(self) -> None:
        self.check("calendar", during=5, overlap=1, current=True, idle=True)
        self.check("calendar_quiet", more=0)
        self.check("calendar_with_tab_switches", followed=True)
        self.check("calendar_retry_with_tab_switch", current=True)
        self.check("calendar_retries_when_shown", hidden=0, current=True)

    def test_the_calendar_belongs_to_the_selected_filters(self) -> None:
        self.check("calendar_of_old_filters", before=True, during=False, old=False, after=True)
        self.check("calendar_of_other_window", kept=True, same=0, all=0, again=1, current=True)

    def test_an_offline_page_never_fetches(self) -> None:
        self.check("offline", fetches=0)


if __name__ == "__main__":
    unittest.main()

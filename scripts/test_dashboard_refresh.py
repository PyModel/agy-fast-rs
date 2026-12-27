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
let version = 1, shown = 0, running = 0, stream = null, visibility = null, calendar = null, embedded = null;
const log = {starts: [], ends: [], rendered: 0, overlap: 0, calendars: [], calendarsRunning: 0, calendarOverlap: 0, errors: 0, liveUiUpdates: 0, health: 0};
const setTimeout = (f, ms) => (timers.push({id: nextId, at: now + Math.max(ms || 0, 0), f}), nextId++);
const clearTimeout = id => { timers = timers.filter(t => t.id !== id); };
const performance = {now: () => now}, D = {hidden: false}, node = {options: []}, FS = [], urls = [], events = [];
let scanningSnapshot = false, errorBanner = "", statusKind = "", statusText = "";
const scanBar = {_h: 1, get hidden() { return this._h; }, set hidden(v) { this._h = v ? 1 : 0; if (!this._h) log.liveUiUpdates++; }};
const $ = id => id === "agy-fast-snapshot" ? embedded : id === "sb" ? scanBar : node;
const LS = () => null, synT = () => {}, bind = () => {}, N = x => +x || 0, fi = n => "" + Math.round(N(n)), T = () => {}, sa = () => {};
class Option { constructor(text, value) { this.text = text; this.value = value; } }
const A = (node, option) => node.options.push(option);
const on = (e, t, f) => { if (e === D) visibility = f; else e.listeners[t] = f; };
const syncDd = () => {}, st = (kind, text) => { statusKind = kind; statusText = text || ""; if (kind === "live" || kind === "scanning") log.liveUiUpdates++; }, er = x => { errorBanner = x || ""; if (x) log.errors++; };
const rCal = c => { calendar = c; };
let defaultWindow = {days: 7, sinceMs: 1, untilMs: null}, bodyLatency = 0;
const ren = s => { S.snap = s; void s.transcripts.totals; void s.telemetry.summary; void s.savings.measuredDirect; shown = s.version; log.rendered++; /* render window */ /* render status */ };
let missingApi = false, snapshotStatusOnce = 0, snapshotError = null, snapshotBody = null, calSnapshotError = null, healthStatus = 200, healthOk = true, healthService = "agy-fast", healthError = null, healthLatency = 0, healthQueue = [];
const fetch = async (url, {signal}) => {
  if (missingApi) return {ok: false, status: 404};
  if (url === "/api/health") {
    log.health++;
    const fails = failing, status = healthStatus, okField = healthOk, svc = healthService, err = healthError, queued = healthQueue.length ? healthQueue.shift() : null;
    if (signal.aborted) throw new Error("aborted");
    if (healthLatency) await new Promise((resolve, reject) => {
      const timer = setTimeout(() => signal.aborted ? reject(new Error("aborted")) : resolve(), healthLatency);
      signal.addEventListener("abort", () => { clearTimeout(timer); reject(new Error("aborted")); }, {once: true});
    });
    if (signal.aborted) throw new Error("aborted");
    if (fails) throw new Error("no reply");
    if (status !== 200) return {ok: false, status};
    if (err) return {ok: true, status: 200, json: async () => { throw err; }};
    if (queued !== null) return {ok: true, status: 200, json: async () => queued};
    return {ok: true, status: 200, json: async () => (svc ? {ok: okField, service: svc} : {ok: okField})};
  }
  urls.push(url);
  const params = new URL(url, "http://localhost").searchParams, days = params.get("days");
  const isCal = days === "all" && S.win !== "all";
  const snapStatus = !isCal ? snapshotStatusOnce : 0, snapErr = isCal ? calSnapshotError : snapshotError, snapBody = !isCal ? snapshotBody : null;
  if (snapStatus) snapshotStatusOnce = 0;
  const window = days ? {days: days === "all" ? null : Number(days)} : defaultWindow;
  const data = {version, filter: params.get("tool"), window, telemetry: {}, transcripts: {}, savings: {}, ...(scanningSnapshot ? {transcriptStatus: "scanning", scanProgress: {done: false, totalFiles: 10, scannedFiles: 3}} : {})}, fails = failing;
  if (isCal) {
    log.calendars.push(now);
    log.calendarOverlap = Math.max(log.calendarOverlap, ++log.calendarsRunning);
  } else {
    log.starts.push(now);
    log.overlap = Math.max(log.overlap, ++running);
  }
  // Aborting a request takes time. Count it until its promise settles, including body reads.
  const wait = ms => new Promise((resolve, reject) => {
    const done = () => {
      if (isCal) log.calendarsRunning--;
      else { running--; log.ends.push(now); }
      if (signal.aborted || (isCal ? failing : fails)) reject(new Error("no reply")); else resolve(data);
    };
    const timer = setTimeout(done, ms);
    signal.addEventListener("abort", () => { clearTimeout(timer); setTimeout(done, 10); }, {once: true});
  });
  if (bodyLatency) return {ok: true, json: () => wait(bodyLatency)};
  const result = await wait(isCal ? calendarLatency : latency);
  if (snapStatus) return {ok: false, status: snapStatus};
  if (snapErr) return {ok: true, status: 200, json: async () => { throw snapErr; }};
  if (snapBody !== null) return {ok: true, status: 200, json: async () => snapBody};
  return {ok: true, json: async () => result};
};
class EventSource { static CONNECTING = 0; static OPEN = 1; static CLOSED = 2; constructor(url) { events.push(url); this.listeners = {}; this.readyState = EventSource.CONNECTING; stream = this; } close() { this.readyState = EventSource.CLOSED; } }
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
const connect = () => { stream.readyState = EventSource.OPEN; stream.onopen(); stream.listeners.versions({data: ""}); };
const loseStream = (closed = false) => { stream.readyState = closed ? EventSource.CLOSED : EventSource.CONNECTING; stream.onerror(); };
const foreignPush = () => { stream.readyState = EventSource.OPEN; stream.onopen(); stream.listeners.progress({data: JSON.stringify({done: false})}); };
const change = () => { version++; stream.listeners.versions({data: ""}); };
const hide = hidden => { D.hidden = hidden; visibility(); };
const current = () => shown === version && S.snap?.filter === (S.f.tool || null) && (!S.win || S.snap.window.days === ({"7d": 7, "30d": 30, all: null})[S.win]);
const calendarCurrent = () => S.cal === calendar && calendar?.version === version && calendar.filter === (S.f.tool || null);
const idle = async () => { const before = log.starts.length; await advance(120000); return log.starts.length === before && !timers.length; };
const waits = () => log.starts.slice(1).map((t, i) => t - log.ends[i]);
const start = async () => { go(); connect(); await advance(2000); log.starts = []; log.ends = []; log.overlap = log.rendered = log.liveUiUpdates = log.health = 0; };
"""


def _stale_snapshot_scenario(setup: str, reset: str = "") -> str:
    return (
        f"await start(); latency = 1000; {setup}; change(); await advance(300);"
        f" {reset}loseStream(); version = 'after reconnect'; connect(); await advance(5000);"
        " return {errors: log.errors, stopped: S.es === null, current: current(), idle: await idle()};"
    )


def _stale_health_scenario(setup: str, reset: str) -> str:
    return (
        f"await start(); healthLatency = 500; {setup}; loseStream(); connect(); await advance(200);"
        f" {reset}; healthLatency = 0; version = 'after reconnect'; loseStream(); connect(); await advance(5000);"
        " return {errors: log.errors, stopped: S.es === null, current: current(), idle: await idle()};"
    )


SCENARIOS = {
    "quiet": "await start(); change(); await advance(30000); return {starts: log.starts, current: current()};",
    "busy": "await start(); for (let i = 0; i < 40; i++) { change(); await advance(100); } const during = log.rendered;"
    " await advance(2000); return {first: log.starts[0], during, current: current(), idle: await idle()};",
    "slow": "await start(); latency = 1000; for (let i = 0; i < 25; i++) { change(); await advance(200); } const during = log.rendered;"
    " await advance(5000); return {during, pause: Math.min(...waits()), overlap: log.overlap, current: current(), idle: await idle()};",
    # The new server process can report the version numbers of the old one, so only the reconnect tells.
    "reconnect": "await start(); loseStream(); version = 'other data'; connect(); await advance(5000);"
    " return {fetches: log.starts.length, current: current()};",
    "reconnect_during_fetch": "await start(); latency = 1000; change(); await advance(300); loseStream(); version = 'other data'; connect();"
    " await advance(5000); return {fetches: log.starts.length, overlap: log.overlap, current: current()};",
    "old_daemon": "await start(); healthService = null; loseStream(); connect(); await advance(5000);"
    " return {rendered: log.rendered, errors: log.errors, stopped: S.es === null, idle: await idle()};",
    "old_stream": "await start(); healthService = null; loseStream(true); await advance(5000);"
    " return {rendered: log.rendered, errors: log.errors, stopped: S.es === null, idle: await idle()};",
    "missing_health": "await start(); healthStatus = 404; loseStream(); connect(); await advance(5000);"
    " return {rendered: log.rendered, errors: log.errors, stopped: S.es === null, idle: await idle()};",
    "unhealthy_daemon": "await start(); healthOk = false; loseStream(); connect(); await advance(5000);"
    " return {rendered: log.rendered, errors: log.errors, stopped: S.es === null, idle: await idle()};",
    "missing_snapshot": "await start(); missingApi = true; change(); await advance(5000);"
    " return {rendered: log.rendered, errors: log.errors, stopped: S.es === null, idle: await idle()};",
    "foreign_html_health": "await start(); healthError = new SyntaxError(\"Unexpected token '<'\");"
    " loseStream(); connect(); await advance(5000);"
    " return {rendered: log.rendered, errors: log.errors, stopped: S.es === null, idle: await idle()};",
    "foreign_sse_no_versions": "await start(); healthService = null; loseStream();"
    " foreignPush(); await advance(5000);"
    " return {rendered: log.rendered, errors: log.errors, stopped: S.es === null, liveUiUpdates: log.liveUiUpdates, idle: await idle()};",
    "foreign_after_closed_retry": "await start(); loseStream(true); await advance(1000);"
    " const verifiedWhileClosed = S.verified === 1; healthService = null; log.rendered = log.liveUiUpdates = 0; await advance(10000);"
    " foreignPush(); await advance(5000);"
    " return {verifiedWhileClosed, rendered: log.rendered, errors: log.errors, stopped: S.es === null, liveUiUpdates: log.liveUiUpdates, idle: await idle()};",
    "foreign_after_connecting_reverify": "await start(); change(); await advance(50); loseStream(); await advance(500);"
    " const verifiedWhileConnecting = S.verified === 1 && log.rendered === 1 && log.liveUiUpdates === 0;"
    " healthService = null; log.rendered = 0;"
    " foreignPush(); await advance(5000);"
    " return {verifiedWhileConnecting, rendered: log.rendered, errors: log.errors, stopped: S.es === null, liveUiUpdates: log.liveUiUpdates, idle: await idle()};",
    "foreign_filter_during_closed_retry": "await start(); loseStream(true); await advance(1000);"
    " const verifiedBeforeSwap = S.verified === 1; healthService = null; log.rendered = log.liveUiUpdates = 0;"
    " S.f.tool = 'b'; go(); await advance(16000);"
    " return {verifiedBeforeSwap, rendered: log.rendered, errors: log.errors, stopped: S.es === null, liveUiUpdates: log.liveUiUpdates, idle: await idle()};",
    "stale_health_across_error": "await start(); healthLatency = 500; loseStream(); connect(); await advance(200);"
    " healthService = null; healthLatency = 200; loseStream(); foreignPush(); const activeBefore = S.es === stream;"
    " await advance(500); const activeAfterStale = S.es === stream && S.verified === 0;"
    " stream.listeners.progress({data: JSON.stringify({done: false})}); await advance(5000);"
    " return {activeBefore, activeAfterStale, rendered: log.rendered, errors: log.errors, stopped: S.es === null, liveUiUpdates: log.liveUiUpdates, idle: await idle()};",
    "inflight_snapshot_unverified_open": "await start(); latency = 1000; scanningSnapshot = true; change(); await advance(300);"
    " healthService = null; healthLatency = 1000; loseStream(); log.rendered = log.liveUiUpdates = 0;"
    " foreignPush(); await advance(900);"
    " const statusStayedUnverified = log.rendered === 1 && log.liveUiUpdates === 0 && !!scanBar.hidden && S.verified === 0;"
    " await advance(5000);"
    " return {statusStayedUnverified, scanBarHidden: !!scanBar.hidden, errors: log.errors, stopped: S.es === null, liveUiUpdates: log.liveUiUpdates, idle: await idle()};",
    "stop_hides_scan_bar": "scanningSnapshot = true; await start(); const wasVisible = !scanBar.hidden;"
    " healthService = null; loseStream(); const hiddenOnDisconnect = !!scanBar.hidden;"
    " connect(); await advance(5000);"
    " return {wasVisible, hiddenOnDisconnect, hiddenAfterStop: !!scanBar.hidden, stopped: S.es === null, errors: log.errors, idle: await idle()};",
    "stop_without_disconnect_hides_scan_bar": "scanningSnapshot = true; await start(); const wasVisible = !scanBar.hidden;"
    " missingApi = true; change(); await advance(5000);"
    " return {wasVisible, hiddenAfterStop: !!scanBar.hidden, stopped: S.es === null, idle: await idle()};",
    "fetch_error_hides_scan_bar": "scanningSnapshot = true; await start(); const wasVisible = !scanBar.hidden;"
    " failing = true; change(); await advance(300); const hiddenOnError = !!scanBar.hidden;"
    " failing = false; await advance(2000);"
    " return {wasVisible, hiddenOnError, restoredOnRecovery: !scanBar.hidden, idle: await idle()};",
    "foreign_html_snapshot": "await start(); snapshotError = new SyntaxError(\"Unexpected token '<'\"); healthError = new SyntaxError(\"Unexpected token '<'\");"
    " S.f.tool = 'b'; go(); await advance(5000);"
    " return {rendered: log.rendered, errors: log.errors, stopped: S.es === null, liveUiUpdates: log.liveUiUpdates, idle: await idle()};",
    "foreign_json_snapshot": "await start(); S.snap = null; snapshotBody = {ok: true}; healthService = null;"
    " S.f.tool = 'b'; go(); await advance(5000);"
    " return {snapStayedNull: S.snap === null, rendered: log.rendered, errors: log.errors, stopped: S.es === null, liveUiUpdates: log.liveUiUpdates, idle: await idle()};",
    "corrupt_snapshot_backs_off": "await start(); snapshotError = new SyntaxError('bad json'); change(); await advance(250);"
    " const firstAttemptFetches = log.starts.length, firstAttemptHealth = log.health; await advance(1750);"
    " const keptTrying = S.es !== null && log.errors >= 1; snapshotError = null; version = 'fixed'; await advance(12000);"
    " return {firstAttemptFetches, firstAttemptHealth, keptTrying, current: current(), idle: await idle()};",
    "unverified_corrupt_snapshot_probes_health_once": "await start(); loseStream(); connect(); log.health = 0;"
    " snapshotError = new SyntaxError('bad json'); feed.start(); await advance(100);"
    " const healthChecks = log.health, snapshotFetches = log.starts.length, errors = log.errors, stopped = S.es === null;"
    " snapshotError = null; version = 'fixed'; await advance(5000);"
    " return {healthChecks, snapshotFetches, errors, stopped, current: current(), idle: await idle()};",
    "filter_change_during_scan_hides_scan_bar": "scanningSnapshot = true; await start(); const wasVisible = !scanBar.hidden;"
    " latency = 1000; log.liveUiUpdates = 0; S.f.tool = 'b'; go(); await advance(100);"
    " const hiddenWhileConnecting = !!scanBar.hidden && statusKind === 'error' && statusText === 'Connecting…' && log.liveUiUpdates === 0;"
    " stream.readyState = EventSource.OPEN; stream.onopen(); await advance(100);"
    " const hiddenWhileLoadingOpen = !!scanBar.hidden && statusKind === 'error' && statusText === 'Connecting…' && log.liveUiUpdates === 0;"
    " await advance(1000);"
    " return {wasVisible, hiddenWhileConnecting, hiddenWhileLoadingOpen, restoredAfterSnap: !scanBar.hidden && statusKind === 'scanning', current: current(), idle: await idle()};",
    "progress_done_restores_live_status": "scanningSnapshot = true; await start(); const wasScanning = !scanBar.hidden && statusKind === 'scanning';"
    " stream.listeners.progress({data: JSON.stringify({done: true, totalFiles: 10, scannedFiles: 10})});"
    " return {wasScanning, scanBarHidden: !!scanBar.hidden, statusKind, statusText, snapStatus: S.snap.transcriptStatus, idle: await idle()};",
    "unverified_snapshot_preserves_error_banner": "await start(); failing = true; change(); await advance(300);"
    " const hadBanner = !!errorBanner; failing = false; latency = 500; feed.start(); await advance(200);"
    " loseStream(); await advance(400);"
    " const preservedWhileUnverified = !!errorBanner && S.verified === 0 && !!scanBar.hidden;"
    " connect(); await advance(1000);"
    " return {hadBanner, preservedWhileUnverified, clearedAfterVerify: !errorBanner && S.verified === 1 && current(), idle: await idle()};",
    "cal_corrupt_keeps_verified": "await start(); const calBefore = log.calendars.length; healthLatency = 200; calSnapshotError = new SyntaxError('bad cal');"
    " S.f.tool = 'b'; go(); connect(); await advance(150);"
    " const verifiedDuringProbe = S.verified === 1 && S.healthGen === 0;"
    " stream.listeners.progress({data: JSON.stringify({done: false})}); const progressDuringProbe = !scanBar.hidden;"
    " await advance(200); const firstAttemptCalFetches = log.calendars.length - calBefore;"
    " const stayedVerified = S.verified === 1 && S.healthGen === 0;"
    " calSnapshotError = null; healthLatency = 0; await advance(5000);"
    " return {verifiedDuringProbe, progressDuringProbe, firstAttemptCalFetches, stayedVerified, calendar: calendarCurrent(), idle: await idle()};",
    "cal_corrupt_transient_health_keeps_verified": "await start(); calSnapshotError = new SyntaxError('bad cal'); healthStatus = 503;"
    " S.f.tool = 'b'; go(); connect(); await advance(300);"
    " const stayedVerified = S.verified === 1 && S.healthGen === 0;"
    " calSnapshotError = null; healthStatus = 200; await advance(5000);"
    " return {stayedVerified, calendar: calendarCurrent(), idle: await idle()};",
    "stale_snapshot_404_across_reconnect": _stale_snapshot_scenario("snapshotStatusOnce = 404"),
    "stale_snapshot_503_across_reconnect": _stale_snapshot_scenario("snapshotStatusOnce = 503"),
    "stale_transport_across_reconnect": _stale_snapshot_scenario("failing = true", "failing = false; latency = 20; "),
    "stale_health_404_across_reconnect": _stale_health_scenario("healthStatus = 404", "healthStatus = 200"),
    "stale_health_503_across_reconnect": _stale_health_scenario("healthStatus = 503", "healthStatus = 200"),
    "stale_health_transport_across_reconnect": _stale_health_scenario("healthError = new TypeError('terminated')", "healthError = null"),
    "stale_health_fetch_reject_across_reconnect": _stale_health_scenario("failing = true", "failing = false"),
    "stale_health_mismatch_across_reconnect": _stale_health_scenario("healthService = null", "healthService = 'agy-fast'"),
    "progress_ignored_during_fetch_error": "scanningSnapshot = true; await start(); failing = true; change(); await advance(300);"
    " const hiddenOnError = !!scanBar.hidden && !!errorBanner; log.liveUiUpdates = 0;"
    " stream.listeners.progress({data: JSON.stringify({done: false, totalFiles: 10, scannedFiles: 5})});"
    " const stayedHidden = !!scanBar.hidden && log.liveUiUpdates === 0 && !!errorBanner; failing = false; await advance(2000);"
    " return {hiddenOnError, stayedHidden, restoredOnRecovery: !scanBar.hidden && !errorBanner, idle: await idle()};",
    "concurrent_stop_during_health_keeps_unverified": "await start(); loseStream();"
    " healthQueue = QUEUE;"
    " log.rendered = log.errors = log.liveUiUpdates = 0; feed.start(); calFeed.start(); await advance(500);"
    " return {verified: S.verified, live: !!liveConnected(), rendered: log.rendered, errors: log.errors, stopped: S.es === null, idle: await idle()};",
    "aborted_health_does_not_stop_live": "await start(); loseStream(); connect();"
    " log.rendered = log.errors = log.liveUiUpdates = 0;"
    " healthQueue = [{ok: false, service: 'other'}, {ok: true, service: 'agy-fast'}];"
    " calFeed.start(); await null; await null; S.win = 'all'; go(); connect(); await advance(2000);"
    " return {verified: S.verified, errors: log.errors, stopped: S.es === null, current: current(), idle: await idle()};",
    "progress_ignored_without_snapshot_or_non_object": "await start(); latency = 500; S.f.tool = 'b'; go(); await advance(100);"
    " log.liveUiUpdates = 0; foreignPush();"
    " const blockedWhileLoading = S.verified === 1 && S.feedErr === 0 && S.snap === null && !!scanBar.hidden && log.liveUiUpdates === 0;"
    " latency = 20; await advance(1000); log.liveUiUpdates = 0;"
    " stream.listeners.progress({data: '[]'}); stream.listeners.progress({data: 'false'}); stream.listeners.progress({data: 'null'}); stream.listeners.progress({data: '123'});"
    " const badPayloadsIgnored = !!scanBar.hidden && log.liveUiUpdates === 0;"
    " return {blockedWhileLoading, badPayloadsIgnored, current: current(), idle: await idle()};",
    "flapping_stream_caps_retries": "await start(); healthLatency = 100; loseStream(); connect(); await advance(150);"
    " for (let i = 0; i < 12; i++) { await advance(80); loseStream(); connect(); }"
    " const capped = log.errors >= 1 && S.es !== null; healthLatency = 0; version = 'settled'; await advance(5000);"
    " return {capped, current: current(), idle: await idle()};",
    "interrupted_health": "await start(); healthError = new TypeError('terminated'); loseStream();"
    " version = 'after restart'; connect(); await advance(1500); const keptTrying = S.es !== null;"
    " healthError = null; await advance(5000); return {keptTrying, current: current(), idle: await idle()};",
    "stream_full": "await start(); latency = 1000; change(); await advance(300); const first = stream;"
    " loseStream(true); await advance(1000);"
    " const finished = current() && log.rendered === 1 && log.overlap === 1;"
    " await advance(12000); const retried = stream !== first && events.length === 2;"
    " version++; connect(); await advance(2000);"
    " return {finished, retried, fresh: current(), idle: await idle()};",
    "stream_filter": "await start(); loseStream(true);"
    " S.f.tool = 'b'; go(); connect(); await advance(15000);"
    " return {events: events.length, fresh: current(), idle: await idle()};",
    "stream_retry": "await start(); failing = true; change(); await advance(300);"
    " loseStream(true); failing = false; await advance(1500);"
    " return {fresh: current(), overlap: log.overlap, errorCleared: !errorBanner};",
    "hidden_initial": "hide(true); go(); connect(); await advance(1000); const pages = log.starts.length, calendars = log.calendars.length;"
    " hide(false); await advance(1000); return {pages, calendars, shown: log.starts.length, current: current(), calendar: calendarCurrent()};",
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
    " loseStream(); connect(); await advance(200); return {fetches: log.starts.length - before, current: current()};",
    "shown_page_ends_backoff": "await start(); failing = true; change(); await advance(60000); hide(true); await advance(60000);"
    " log.starts = []; log.ends = []; hide(false); await advance(4000); return {waits: waits()};",
    "new_filters_end_backoff": "await start(); failing = true; change(); await advance(60000); log.starts = []; log.ends = [];"
    " go(); await advance(4000); return {waits: waits()};",
    "hung": "await start(); latency = 1e9; change(); await advance(1000); latency = 20; change(); await advance(300000);"
    " return {current: current(), idle: await idle()};",
    "replace_busy_page": "await start(); latency = 1e9; change(); await advance(300); S.f.tool = 'b'; go();"
    " S.win = '30d'; go(); S.f.tool = 'c'; latency = 20; go(); await advance(500);"
    " return {overlap: log.overlap, fetches: log.starts.length, current: current(), errors: log.errors};",
    "replace_busy_calendar": "await start(); calendarLatency = 1e9; S.f.tool = 'b'; go(); await advance(100);"
    " S.f.tool = 'c'; calendarLatency = 20; go(); await advance(500); return {overlap: log.calendarOverlap, current: calendarCurrent()};",
    "obsolete_calendar_retry": "await start(); failing = true; await advance(59000); S.f.tool = 'b'; go(); const stale = !!S.cal;"
    " const calendars = log.calendars.length; await advance(10000); return {stale, extra: log.calendars.length - calendars};",
    "default_all": "defaultWindow = {days: null, sinceMs: null, untilMs: null}; await start(); await advance(70000); return {calendars: log.calendars.length};",
    "hung_body": "await start(); bodyLatency = 1e9; change(); await advance(1000); bodyLatency = 0; change(); await advance(122000);"
    " return {overlap: log.overlap, wait: waits()[0], current: current(), idle: await idle()};",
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
    "calendar_of_old_filters": "await start(); const before = calendarCurrent(); calendarLatency = 1000; S.f.tool = 'b'; go(); await advance(500);"
    " const during = !!S.cal; S.f.tool = 'c'; go(); await advance(900); const old = !!S.cal; await advance(2000);"
    " return {before, during, old, after: calendarCurrent()};",
    "calendar_of_other_window": "await start(); const before = log.calendars.length; S.win = '30d'; go(); await advance(1000); const kept = !!S.cal;"
    " const same = log.calendars.length - before; S.win = 'all'; go(); await advance(70000); const all = log.calendars.length - before;"
    " S.win = '7d'; go(); await advance(1000); return {kept, same, all, again: log.calendars.length - before, current: calendarCurrent()};",
    # One change a minute, and each switch away and back comes before the calendar's minute ends.
    "calendar_with_tab_switches": "await start(); let behind = 0; for (let i = 0; i < 20; i++) { change(); await advance(50000);"
    " hide(true); await advance(10000); hide(false); await advance(100); behind = Math.max(behind, version - calendar.version); }"
    " return {followed: behind <= 2};",
    "calendar_retry_with_tab_switch": "failing = true; go(); connect(); failing = false; await advance(2000); S.f.tool = 'b'; calendarLatency = 1000;"
    " go(); await advance(500); failing = true; await advance(600); failing = false; hide(true); hide(false); await advance(10000);"
    " return {current: calendarCurrent()};",
    "calendar_retries_when_shown": "await start(); change(); await advance(1000); failing = true; await advance(59500); hide(true); await advance(1000);"
    " failing = false; const before = log.calendars.length; await advance(100000); const hidden = log.calendars.length - before;"
    " hide(false); await advance(61000); return {hidden, current: calendarCurrent()};",
    "custom_window": "defaultWindow = WINDOW; boot(); connect(); await advance(2000); const selection = node.value;"
    " S.f.tool = 'b'; go(); await advance(500); change(); await advance(500); S.win = '30d'; go(); await advance(500);"
    " return {urls, events, selection, selected: node.value};",
    "empty_export": "embedded = {textContent: ''}; boot(); hide(true); hide(false); await advance(5000);"
    " return {urls, events, errors: log.errors};",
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
        query = re.search(r"\bqs=w0=>.*?(?=,isDk=)", source)
        progress = re.search(r"\bpg=\(p,s\)=>\{.*?\}(?=,ps=\()", source)
        window = re.search(r"av=s\.availableFilters\|\|\{\};(.*?);const cf=", source)
        status = re.search(r'ep0\.title=S\.off\?"Offline export":"Loopback: "\+hTxt;(.*?)\},\s*getSnap=async', source, re.S)
        boot = re.search(r"\bboot=\(\)=>\{.*?(?=;D.readyState)", source)
        assert state and refresh and visibility and query and progress and window and status and boot, "app.js refresh code moved"
        harness = HARNESS.replace("/* render window */", window[1] + ";").replace("/* render status */", status[1] + ";")
        cls.code = f"{harness}\nconst {state[0]},{query[0]},{progress[0]},{refresh[0]},{boot[0]};\n{visibility[0]}\n"

    def check(self, name: str, *, scenario: str | None = None, **expected: object) -> None:
        script = f"(async()=>{{{self.code}\nconst r=await(async()=>{{{scenario or SCENARIOS[name]}}})();console.log(JSON.stringify(r))}})()"
        done = subprocess.run(["node", "-"], input=script, capture_output=True, text=True, encoding="utf-8", timeout=30, check=False)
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
        for scenario in (
            "stale_snapshot_404_across_reconnect",
            "stale_snapshot_503_across_reconnect",
            "stale_transport_across_reconnect",
            "stale_health_404_across_reconnect",
            "stale_health_503_across_reconnect",
            "stale_health_transport_across_reconnect",
            "stale_health_fetch_reject_across_reconnect",
            "stale_health_mismatch_across_reconnect",
        ):
            with self.subTest(scenario=scenario):
                self.check(scenario, errors=0, stopped=False, current=True, idle=True)

    def test_closed_stream_preserves_pending_work_and_reconnects(self) -> None:
        self.check("stream_full", finished=True, retried=True, fresh=True, idle=True)
        self.check("stream_filter", events=2, fresh=True, idle=True)
        self.check("stream_retry", fresh=True, overlap=1, errorCleared=True)

    def test_incompatible_server_stops_updates(self) -> None:
        for scenario in (
            "old_daemon",
            "old_stream",
            "missing_health",
            "unhealthy_daemon",
            "missing_snapshot",
            "foreign_html_health",
        ):
            with self.subTest(scenario=scenario):
                self.check(scenario, rendered=0, errors=1, stopped=True, idle=True)
        self.check("foreign_sse_no_versions", rendered=0, errors=1, stopped=True, liveUiUpdates=0, idle=True)
        self.check("foreign_html_snapshot", rendered=0, errors=1, stopped=True, liveUiUpdates=0, idle=True)
        self.check(
            "foreign_json_snapshot",
            snapStayedNull=True,
            rendered=0,
            errors=1,
            stopped=True,
            liveUiUpdates=0,
            idle=True,
        )
        self.check(
            "stale_health_across_error",
            activeBefore=True,
            activeAfterStale=True,
            rendered=0,
            errors=1,
            stopped=True,
            liveUiUpdates=0,
            idle=True,
        )
        self.check(
            "foreign_after_closed_retry",
            verifiedWhileClosed=True,
            rendered=0,
            errors=1,
            stopped=True,
            liveUiUpdates=0,
            idle=True,
        )
        self.check(
            "foreign_after_connecting_reverify",
            verifiedWhileConnecting=True,
            rendered=0,
            errors=1,
            stopped=True,
            liveUiUpdates=0,
            idle=True,
        )
        self.check(
            "foreign_filter_during_closed_retry",
            verifiedBeforeSwap=True,
            rendered=0,
            errors=1,
            stopped=True,
            liveUiUpdates=0,
            idle=True,
        )
        self.check(
            "inflight_snapshot_unverified_open",
            statusStayedUnverified=True,
            scanBarHidden=True,
            errors=1,
            stopped=True,
            liveUiUpdates=0,
            idle=True,
        )
        self.check(
            "stop_hides_scan_bar",
            wasVisible=True,
            hiddenOnDisconnect=True,
            hiddenAfterStop=True,
            stopped=True,
            errors=1,
            idle=True,
        )
        for queue in (
            [{"ok": True, "service": "agy-fast"}, {"ok": False, "service": "other"}],
            [{"ok": False, "service": "other"}, {"ok": True, "service": "agy-fast"}],
        ):
            with self.subTest(queue=queue):
                scenario = SCENARIOS["concurrent_stop_during_health_keeps_unverified"].replace("QUEUE", json.dumps(queue))
                self.check(
                    "concurrent_stop_during_health_keeps_unverified",
                    scenario=scenario,
                    verified=0,
                    live=False,
                    rendered=0,
                    errors=1,
                    stopped=True,
                    idle=True,
                )
        self.check(
            "stop_without_disconnect_hides_scan_bar",
            wasVisible=True,
            hiddenAfterStop=True,
            stopped=True,
            idle=True,
        )

    def test_an_initially_hidden_page_defers_both_requests(self) -> None:
        self.check("hidden_initial", pages=0, calendars=0, shown=1, current=True, calendar=True)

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
        self.check("interrupted_health", keptTrying=True, current=True, idle=True)
        self.check(
            "corrupt_snapshot_backs_off",
            firstAttemptFetches=1,
            firstAttemptHealth=1,
            keptTrying=True,
            current=True,
            idle=True,
        )
        self.check(
            "unverified_corrupt_snapshot_probes_health_once",
            healthChecks=1,
            snapshotFetches=1,
            errors=1,
            stopped=False,
            current=True,
            idle=True,
        )
        self.check(
            "unverified_snapshot_preserves_error_banner",
            hadBanner=True,
            preservedWhileUnverified=True,
            clearedAfterVerify=True,
            idle=True,
        )
        self.check(
            "progress_done_restores_live_status",
            wasScanning=True,
            scanBarHidden=True,
            statusKind="live",
            statusText="Live · SSE",
            snapStatus="ready",
            idle=True,
        )
        self.check(
            "cal_corrupt_keeps_verified",
            verifiedDuringProbe=True,
            progressDuringProbe=True,
            firstAttemptCalFetches=1,
            stayedVerified=True,
            calendar=True,
            idle=True,
        )
        self.check(
            "cal_corrupt_transient_health_keeps_verified",
            stayedVerified=True,
            calendar=True,
            idle=True,
        )
        self.check("flapping_stream_caps_retries", capped=True, current=True, idle=True)
        self.check(
            "progress_ignored_during_fetch_error",
            hiddenOnError=True,
            stayedHidden=True,
            restoredOnRecovery=True,
            idle=True,
        )
        self.check(
            "progress_ignored_without_snapshot_or_non_object",
            blockedWhileLoading=True,
            badPayloadsIgnored=True,
            current=True,
            idle=True,
        )
        self.check(
            "fetch_error_hides_scan_bar",
            wasVisible=True,
            hiddenOnError=True,
            restoredOnRecovery=True,
            idle=True,
        )
        self.check("reconnect_ends_backoff", fetches=1, current=True)
        self.check("shown_page_ends_backoff", waits=[500, 1000, 2000])
        self.check("new_filters_end_backoff", waits=[500, 1000, 2000])

    def test_a_reply_that_never_comes_does_not_stop_the_refresh(self) -> None:
        self.check("hung", current=True, idle=True)

    def test_a_hung_response_body_times_out_and_retries(self) -> None:
        self.check("hung_body", overlap=1, wait=500, current=True, idle=True)

    def test_rapid_window_and_filter_changes_cancel_and_coalesce(self) -> None:
        self.check("replace_busy_page", overlap=1, fetches=2, current=True, errors=0)

    def test_new_filters_supersede_a_hung_calendar(self) -> None:
        self.check("replace_busy_calendar", overlap=1, current=True)

    def test_old_calendar_retries_stop_before_the_new_page_arrives(self) -> None:
        self.check("obsolete_calendar_retry", stale=False, extra=0)

    def test_initial_all_time_window_needs_no_second_calendar(self) -> None:
        self.check("default_all", calendars=0)

    def test_new_filters_replace_the_running_fetch(self) -> None:
        self.check("new_filters", stale=0, current=True, idle=True)
        self.check("new_filters_after_event", overlap=1)
        self.check("old_failure", errors=0, fetches=2, current=True)
        self.check(
            "aborted_health_does_not_stop_live",
            verified=1,
            errors=0,
            stopped=False,
            current=True,
            idle=True,
        )
        self.check(
            "filter_change_during_scan_hides_scan_bar",
            wasVisible=True,
            hiddenWhileConnecting=True,
            hiddenWhileLoadingOpen=True,
            restoredAfterSnap=True,
            current=True,
            idle=True,
        )

    def test_the_calendar_follows_the_data_at_most_once_a_minute(self) -> None:
        self.check("calendar", during=5, overlap=1, current=True, idle=True)
        self.check("calendar_quiet", more=0)
        self.check("calendar_with_tab_switches", followed=True)
        self.check("calendar_retry_with_tab_switch", current=True)
        self.check("calendar_retries_when_shown", hidden=0, current=True)

    def test_the_calendar_belongs_to_the_selected_filters(self) -> None:
        self.check("calendar_of_old_filters", before=True, during=False, old=False, after=True)
        self.check("calendar_of_other_window", kept=True, same=0, all=0, again=1, current=True)

    def test_only_an_explicit_selection_overrides_the_server_window(self) -> None:
        for window in [{"days": 14}, {"sinceMs": 1, "untilMs": 5}, {"days": 7, "untilMs": 5}]:
            with self.subTest(window=window):
                scenario = SCENARIOS["custom_window"].replace("WINDOW", json.dumps(window))
                self.check(
                    "custom_window", scenario=scenario, selection="", selected="30d",
                    urls=["/api/snapshot", "/api/snapshot?days=all", "/api/snapshot",
                          "/api/snapshot?tool=b", "/api/snapshot?days=all&tool=b", "/api/snapshot?tool=b",
                          "/api/snapshot?days=30&tool=b"],
                    events=["/api/events", "/api/events?tool=b", "/api/events?days=30&tool=b"],
                )

    def test_empty_export_stays_offline(self) -> None:
        self.check("empty_export", urls=[], events=[], errors=1)

    def test_an_offline_page_never_fetches(self) -> None:
        self.check("offline", fetches=0)


if __name__ == "__main__":
    unittest.main()

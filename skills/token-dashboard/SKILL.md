---
name: token-dashboard
description: >-
  Launch, inspect, or export the AGY FAST live local token and telemetry dashboard
  (`agy-fast dashboard`). Use when the user runs `/token-dashboard` or asks to view
  Antigravity token usage, cache hit rates, or agy-fast token savings.
---

# AGY FAST Token Dashboard

1. Find the binary: prefer `agy-fast` or `agy-fast-mcp` on `PATH`; else use
   `"${GEMINI_HOME:-$HOME/.gemini}/config/plugins/agy-fast/bin/agy-fast-mcp"` or
   `.agents/plugins/agy-fast/bin/agy-fast-mcp` (Unix), or
   `%USERPROFILE%\.gemini\config\plugins\agy-fast\bin\agy-fast-mcp.exe` or
   `.agents\plugins\agy-fast\bin\agy-fast-mcp.exe` (Windows).
2. If the user passes `--export <FILE>` or `--json`, run `<bin> dashboard <args>`
   synchronously and report the file path or summary.
3. For the live UI, if the user passes neither `--port` nor any time-bound flag
   (`--days`, `--since`, `--until`), check
   `http://127.0.0.1:4878/api/health` first. If it returns `200`, open
   `http://127.0.0.1:4878/` in the default browser (`open` on macOS, `xdg-open`
   on Linux, `Start-Process` on Windows; skip if `--no-open`, or return the URL
   directly if shell/browser launch is blocked) instead of starting a duplicate.
   Otherwise launch `<bin> dashboard <args>` as a background daemon (it selects
   a free loopback port if `4878` is busy), wait until it prints
   `http://127.0.0.1:<port>/`, confirm `/api/health`, and return the URL.
4. Keep telemetry and transcript files read-only, bind loopback only, and never
   print raw private paths or secrets.

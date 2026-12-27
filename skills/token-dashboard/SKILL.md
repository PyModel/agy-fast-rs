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
3. For the live UI, reuse the default listener only when the user omitted
   `--port`, `--days`, `--since` and `--until`. Fetch
   `http://127.0.0.1:4878/api/health` with a short timeout and no redirects.
   Require HTTP 200 and a JSON object with `ok: true`, `dashboardApi: "agy-fast/v2"`
   and `defaultWindow: true`. If all match, open `http://127.0.0.1:4878/` in
   the default browser unless `--no-open` was requested, and return the URL.
   Otherwise launch `<bin> dashboard <args>` in the background. Leave any
   existing listener alone. The binary chooses a free port if the default
   is busy. Use the printed loopback URL and verify its `/api/health` as
   above before returning it. For a requested time window, allow
   `defaultWindow: false`. Report a failed check instead of reusing another server.
4. Keep telemetry and transcript files read-only, bind loopback only, and never
   print raw private paths or secrets.

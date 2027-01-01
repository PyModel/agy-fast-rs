---
name: token-dashboard
description: >-
  Launch, inspect, or export the AGY FAST live local token and telemetry dashboard
  (`agy-fast-mcp dashboard` / `agy-fast dashboard`). Use when the user runs `/token-dashboard` or asks to view
  Antigravity token usage, cache hit rates, or agy-fast token savings.
---

# AGY FAST Token Dashboard

1. Use the binary bundled with this plugin. On Unix the user install is
   `"${GEMINI_HOME:-$HOME/.gemini}/config/plugins/agy-fast/bin/agy-fast-mcp"`.
   On Windows use `%GEMINI_HOME%\config\plugins\agy-fast\bin\agy-fast-mcp.exe`
   when `GEMINI_HOME` is set, otherwise
   `%USERPROFILE%\.gemini\config\plugins\agy-fast\bin\agy-fast-mcp.exe`.
   For a project install use the corresponding binary in
   `.agents/plugins/agy-fast/bin/`. If the bundled binary is unavailable,
   use `agy-fast` or `agy-fast-mcp` on `PATH`.
2. For `--export <FILE>` or `--json`, run `<bin> dashboard <args>` synchronously
   and report the file path or summary. An export does not replace an existing
   file. Add `--force` only if the user asked to replace that file.
3. For the live UI, check `http://127.0.0.1:4878/api/health` only if the user
   omitted `--port`, `--days`, `--since` and `--until`. Use a short timeout and no
   redirects. Reuse this listener only for HTTP 200 with a JSON object containing
   `ok: true`, `service: "agy-fast"` and `defaultWindow: true`.
4. If a new listener is needed, leave existing listeners alone. Launch
   `<bin> dashboard --no-open <args>` in the background. Include `--no-open`
   exactly once regardless of the user's browser preference. The binary chooses
   a free port if the default is busy. Accept only the printed URL of the form
   `http://127.0.0.1:<port>/` with a valid port. Verify its `/api/health` as in
   step 3. For a requested time window, allow `defaultWindow: false`.
   On failure, terminate only the child process started in this step (never a
   pre-existing listener) and report the error without opening or returning the
   URL.
5. Only after verification, open the URL in the default browser unless the
   user requested `--no-open`. Return the verified URL even if the browser
   cannot start. Keep telemetry and transcripts read-only. Never print raw
   private paths or secrets.

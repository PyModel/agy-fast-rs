(() => {
  "use strict";

  const SVG_NS = "http://www.w3.org/2000/svg";
  const THEME_STORAGE_KEY = "agy-fast-docs-theme";

  // Theme controller: OS prefers-color-scheme owns the theme until the user explicitly clicks.
  const mediaDark = window.matchMedia("(prefers-color-scheme: dark)");
  const themeBtn = document.getElementById("theme-toggle");

  let savedTheme = null;
  try {
    const raw = window.localStorage.getItem(THEME_STORAGE_KEY);
    if (raw === "dark" || raw === "light") savedTheme = raw;
  } catch {
    savedTheme = null;
  }
  let chosen = savedTheme !== null;
  let currentTheme = chosen ? savedTheme : mediaDark.matches ? "dark" : "light";

  function syncThemeButton() {
    if (!themeBtn) return;
    const isDark = currentTheme === "dark";
    const nextLabel = isDark ? "Switch to light theme" : "Switch to dark theme";
    themeBtn.setAttribute("data-active-theme", currentTheme);
    themeBtn.setAttribute("aria-pressed", String(isDark));
    themeBtn.setAttribute("aria-label", nextLabel);
    themeBtn.setAttribute("title", nextLabel);
  }

  if (chosen) {
    document.documentElement.setAttribute("data-theme", currentTheme);
  }
  syncThemeButton();

  mediaDark.addEventListener("change", (ev) => {
    if (!chosen) {
      currentTheme = ev.matches ? "dark" : "light";
      syncThemeButton();
    }
  });

  if (themeBtn) {
    themeBtn.addEventListener("click", () => {
      chosen = true;
      currentTheme = currentTheme === "dark" ? "light" : "dark";
      document.documentElement.setAttribute("data-theme", currentTheme);
      try {
        window.localStorage.setItem(THEME_STORAGE_KEY, currentTheme);
      } catch {
        // Ignore storage restrictions.
      }
      syncThemeButton();
    });
  }

  // Install & tool tabs
  const INSTALL_TABS = {
    unix: {
      code: "curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh | bash",
      note: "Downloads the SHA-256-verified release binary, installs into ~/.gemini/config/plugins/agy-fast, creates managed PATH shims, enables via agy, and runs doctor.",
    },
    homebrew: {
      code: "brew install pymodel/tap/agy-fast-rs\nagy-fast install",
      note: "Installs agy-fast-mcp and agy-fast from PyModel/homebrew-tap (auto-published on every release), then configures the Antigravity plugin bundle.",
    },
    windows: {
      code: 'powershell -ExecutionPolicy ByPass -c "irm https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.ps1 | iex"\n# Or add shims to User PATH:\n.\\scripts\\install.ps1 -AddToPath',
      note: "Verifies SHA-256 with Get-FileHash before extraction, writes Windows cmd.exe SessionStart hooks, and creates managed .cmd shims.",
    },
    source: {
      code: "git clone https://github.com/PyModel/agy-fast-rs.git\ncd agy-fast-rs\n./scripts/install.sh --from-source",
      note: "Requires Rust 1.88.0+. Compiles target/release/agy-fast-mcp with --locked and installs the embedded plugin bundle.",
    },
    project: {
      code: "agy-fast-mcp install --project /path/to/repo",
      note: "Installs into <repo>/.agents/plugins/agy-fast without touching your global ~/.gemini profile.",
    },
    agy: {
      code: "agy plugin install https://github.com/PyModel/agy-fast-rs",
      note: "Uses the repository's portable mcp_config.json (requires agy-fast-mcp on PATH; for macOS GUI launchd PATH safety, prefer scripts/install.sh).",
    },
  };

  const TOOL_TABS = {
    batch_search: {
      code: JSON.stringify(
        {
          cwd: ".",
          queries: [
            { type: "text", pattern: "apply_native_install_paths", path: "src" },
            { type: "symbol", pattern: "PluginSource", path: "src", enclosing: true },
            { type: "glob", pattern: "*.rs", path: "src/phase2/installer" },
            { type: "git", pattern: "status --short" },
          ],
        },
        null,
        2
      ),
      note: "1–20 text, regex, symbol, related, glob, fuzzy, or read-only git queries in one call (<= 9,600 B inline cap).",
    },
    apply_edits: {
      code: JSON.stringify(
        {
          cwd: ".",
          edits: [
            {
              path: "src/config.rs",
              hunks: [{ target: "TIMEOUT_MS = 5000;", replacement: "TIMEOUT_MS = 8000;" }],
            },
            { path: "src/note.txt", create: "generated note\n" },
          ],
          verify: "cargo test --locked",
        },
        null,
        2
      ),
      note: "1–50 multi-hunk edits or file creations applied atomically (or bestEffort: true), with optional dryRun, diff, and inline verify.",
    },
    quick_outline: {
      code: JSON.stringify(
        {
          cwd: ".",
          paths: ["src/phase2/installer/bundle.rs", "src/phase2/installer/shims.rs"],
          mode: "skeleton",
        },
        null,
        2
      ),
      note: "Extracts symbol tables or compact signatures across up to 40 files in one call before targeted reads.",
    },
    read_slices: {
      code: JSON.stringify(
        {
          cwd: ".",
          symbols: ["src/phase2/installer/bundle.rs::apply_native_install_paths"],
          lineRanges: ["src/main.rs:1-40"],
        },
        null,
        2
      ),
      note: "Reads up to 30 targeted symbol bodies, line ranges, and outlines in one call without dumping whole files.",
    },
    run_checks: {
      code: JSON.stringify(
        {
          cwd: ".",
          concurrency: 3,
          outputMode: "compact",
          commands: [
            { name: "fmt", command: "cargo fmt --all -- --check" },
            { name: "clippy", command: "cargo clippy --all-targets -- -D warnings" },
            { name: "test", command: "cargo test --locked" },
          ],
        },
        null,
        2
      ),
      note: "Executes 1–12 commands concurrently with CI=1, compact filtering, failFast cancellation, and private spill-to-disk for >9.6 KB logs.",
    },
  };

  function wireTabGroup(groupName, dataMap, codeElId, noteElId) {
    const group = document.querySelector(`[data-tab-group="${groupName}"]`);
    const codeEl = document.getElementById(codeElId);
    const noteEl = document.getElementById(noteElId);
    if (!group || !codeEl || !noteEl) return;
    const buttons = Array.from(group.querySelectorAll(".tab-btn"));

    function select(key) {
      const entry = dataMap[key];
      if (!entry) return;
      codeEl.textContent = entry.code;
      if (codeEl.parentElement) codeEl.parentElement.scrollLeft = 0;
      noteEl.textContent = entry.note;
      for (const b of buttons) {
        b.setAttribute("aria-selected", String(b.dataset.tab === key));
      }
    }

    for (const b of buttons) {
      b.addEventListener("click", () => select(b.dataset.tab));
    }
    const initial = buttons.find((b) => b.getAttribute("aria-selected") === "true");
    if (initial) select(initial.dataset.tab);
  }

  wireTabGroup("install", INSTALL_TABS, "install-code", "install-note");
  wireTabGroup("tools", TOOL_TABS, "tool-code", "tool-note");

  // Copy buttons
  const liveStatus = document.getElementById("live-status");
  for (const btn of document.querySelectorAll(".copy-btn")) {
    const defaultLabel = btn.getAttribute("aria-label") || "Copy code";
    let resetTimer = null;
    btn.addEventListener("click", async () => {
      const target = document.getElementById(btn.dataset.copyTarget);
      if (!target) return;
      const text = target.textContent || "";
      try {
        await navigator.clipboard.writeText(text);
        if (resetTimer) window.clearTimeout(resetTimer);
        btn.classList.add("copied");
        btn.setAttribute("aria-label", "Copied");
        btn.setAttribute("title", "Copied");
        if (liveStatus) liveStatus.textContent = "Copied command to clipboard.";
        resetTimer = window.setTimeout(() => {
          btn.classList.remove("copied");
          btn.setAttribute("aria-label", defaultLabel);
          btn.setAttribute("title", "Copy");
          resetTimer = null;
        }, 1600);
      } catch {
        btn.setAttribute("title", "Select & copy");
        if (liveStatus) liveStatus.textContent = "Clipboard unavailable; select and copy manually.";
      }
    });
  }

  // SVG helpers
  function svgEl(tag, attrs = {}, textContent = null) {
    const el = document.createElementNS(SVG_NS, tag);
    for (const [k, v] of Object.entries(attrs)) {
      el.setAttribute(k, String(v));
    }
    if (textContent !== null) el.textContent = textContent;
    return el;
  }

  function renderPairedBarChart(container, rows, opts) {
    container.replaceChildren();
    const width = opts.width || 760;
    const labelW = opts.labelWidth || 215;
    const rightPad = opts.rightPad || 92;
    const barAreaW = width - labelW - rightPad;
    const rowH = opts.rowHeight || 48;
    const topPad = 12;
    const height = topPad + rows.length * rowH + 14;
    const maxVal = Math.max(
      opts.minMax || 1,
      ...rows.flatMap((r) => [r.a, r.b ?? 0]),
      opts.capLine ? opts.capLine.value : 0
    );

    const svg = svgEl("svg", {
      viewBox: `0 0 ${width} ${height}`,
      role: "img",
      "aria-label": opts.ariaLabel || "Benchmark bar chart",
    });

    // Subtle vertical grid lines
    for (let i = 0; i <= 4; i++) {
      const gx = labelW + (barAreaW * i) / 4;
      svg.appendChild(
        svgEl("line", {
          x1: gx,
          y1: 4,
          x2: gx,
          y2: height - 10,
          stroke: "var(--border)",
          "stroke-width": 1,
        })
      );
    }

    rows.forEach((row, idx) => {
      const y = topPad + idx * rowH;
      svg.appendChild(
        svgEl(
          "text",
          {
            x: 0,
            y: y + 18,
            fill: "var(--ink)",
            "font-size": 12.5,
            "font-weight": 500,
            "font-family": "var(--font-sans)",
          },
          row.label
        )
      );
      if (row.sublabel) {
        svg.appendChild(
          svgEl(
            "text",
            {
              x: 0,
              y: y + 34,
              fill: "var(--muted)",
              "font-size": 11,
              "font-family": "var(--font-mono)",
            },
            row.sublabel
          )
        );
      }

      const wA = Math.max(3, (row.a / maxVal) * barAreaW);
      const barH = row.b !== undefined ? 12 : 18;
      const yA = row.b !== undefined ? y + 6 : y + 10;

      svg.appendChild(
        svgEl("rect", {
          x: labelW,
          y: yA,
          width: wA,
          height: barH,
          rx: 3,
          fill: row.colorA || "var(--accent)",
        })
      );
      svg.appendChild(
        svgEl(
          "text",
          {
            x: labelW + wA + 6,
            y: yA + barH - 2,
            fill: "var(--ink)",
            "font-size": 11.5,
            "font-weight": 600,
            "font-family": "var(--font-mono)",
          },
          row.labelA
        )
      );

      if (row.b !== undefined) {
        const wB = Math.max(3, (row.b / maxVal) * barAreaW);
        const yB = y + 22;
        svg.appendChild(
          svgEl("rect", {
            x: labelW,
            y: yB,
            width: wB,
            height: barH,
            rx: 3,
            fill: row.colorB || "var(--baseline)",
          })
        );
        svg.appendChild(
          svgEl(
            "text",
            {
              x: labelW + wB + 6,
              y: yB + barH - 2,
              fill: "var(--muted)",
              "font-size": 11,
              "font-family": "var(--font-mono)",
            },
            row.labelB
          )
        );
      }
    });

    if (opts.capLine) {
      const cx = labelW + (opts.capLine.value / maxVal) * barAreaW;
      svg.appendChild(
        svgEl("line", {
          x1: cx,
          y1: 2,
          x2: cx,
          y2: height - 8,
          stroke: "var(--warn)",
          "stroke-width": 1.5,
          "stroke-dasharray": "4 3",
        })
      );
      svg.appendChild(
        svgEl(
          "text",
          {
            x: cx - 4,
            y: 12,
            "text-anchor": "end",
            fill: "var(--warn)",
            "font-size": 10.5,
            "font-weight": 600,
            "font-family": "var(--font-mono)",
          },
          opts.capLine.label
        )
      );
    }

    container.appendChild(svg);
  }

  function formatSec(ms) {
    return `${(ms / 1000).toFixed(2)} s`;
  }

  function hydrateBenchmarks(data) {
    // Hero facts strip
    const lat = data.latency;
    const comp = data.contextCompression;
    const env = data.environment;
    const setText = (id, value) => {
      const el = document.getElementById(id);
      if (el) el.textContent = value;
    };

    setText("fact-cold", `${lat.coldStartInitializeAndList.p50Ms} ms`);
    setText("fact-search", `${lat.warmBatchSearch5Queries.p50Ms} ms`);
    setText("fact-compression", `${data.budgets.contextCompression.quickOutline6RustFiles.reductionRatio}x`);
    const sizes = data.budgets;
    const measured = `v${data.project.version}, ${data.generatedAtUtc.slice(0, 10)}`;
    setText("fact-binary", `${sizes.binaryMb} MB`);
    setText("facts-source", `Speed: ${measured}  |  Token reduction and binary size: v${sizes.measuredOn.version}`);
    setText("compression-meta", `v${sizes.measuredOn.version} · real repo Rust files`);
    setText("budgets-meta", `v${sizes.measuredOn.version} vs 24,000 B Antigravity cap`);
    setText("rules-default-tok", String(sizes.rules.default.estTokens));
    setText("rules-compact-tok", String(sizes.rules.compact.estTokens));
    setText("latency-samples-meta", `${env.samplesPerLatencyMetric} samples · p50 & p95`);

    const envStrip = document.getElementById("env-strip");
    if (envStrip) {
      envStrip.textContent = [
        `Host: ${env.cpu} (${env.os})`,
        `Compiler: ${env.rustc}`,
        `Binary: ${env.binaryMb} MB (${env.profile})`,
        `Version: v${data.project.version} (${data.project.gitSha})`,
        `Measured: ${data.generatedAtUtc}`,
      ].join("  |  ");
    }

    const methodEl = document.getElementById("model-methodology");
    if (methodEl) {
      methodEl.textContent = `Methodology: ${data.antigravityRoundTripModel.methodology}`;
    }

    // 1. Interactive speedup calculator & chart
    const presetsHost = document.getElementById("workflow-presets");
    const sliderOps = document.getElementById("slider-ops");
    const sliderOverhead = document.getElementById("slider-overhead");
    const valOps = document.getElementById("val-ops");
    const valOverhead = document.getElementById("val-overhead");
    const speedupHost = document.getElementById("chart-speedup");

    const workflows = data.antigravityRoundTripModel.workflows || [];
    let activePreset = workflows[0] || {
      id: "custom",
      label: "Custom batch",
      serialCalls: 10,
      batchedCalls: 2,
      batchedLocalExecMs: 12,
      serialLocalExecMs: 25,
      toolsUsed: "agy-fast",
    };

    function renderSpeedup() {
      const serialOps = Number(sliderOps.value);
      const overheadMs = Number(sliderOverhead.value);
      valOps.textContent = `${serialOps} calls`;
      valOverhead.textContent = `${(overheadMs / 1000).toFixed(1)} s`;

      const batchedCalls =
        serialOps === activePreset.serialCalls
          ? activePreset.batchedCalls
          : serialOps <= 8
            ? 1
            : 2;

      const serialMs = serialOps * overheadMs + activePreset.serialLocalExecMs;
      const batchedMs = batchedCalls * overheadMs + activePreset.batchedLocalExecMs;
      const savedMs = Math.max(0, serialMs - batchedMs);
      const mult = serialMs / Math.max(1, batchedMs);

      setText("kpi-serial", formatSec(serialMs));
      setText("kpi-batched", formatSec(batchedMs));
      setText("kpi-speedup", `${mult.toFixed(1)}x (-${formatSec(savedMs)})`);

      const chartRows = workflows.map((wf) => {
        const isCurrent = wf.id === activePreset.id;
        const sCalls = isCurrent ? serialOps : wf.serialCalls;
        const bCalls = isCurrent ? batchedCalls : wf.batchedCalls;
        const sMs = sCalls * overheadMs + wf.serialLocalExecMs;
        const bMs = bCalls * overheadMs + wf.batchedLocalExecMs;
        const ratio = (sMs / Math.max(1, bMs)).toFixed(1);
        return {
          label: wf.label,
          sublabel: `${sCalls} -> ${bCalls} call(s) · ${ratio}x faster`,
          a: sMs,
          b: bMs,
          labelA: formatSec(sMs),
          labelB: formatSec(bMs),
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        };
      });

      renderPairedBarChart(speedupHost, chartRows, {
        width: 780,
        labelWidth: 265,
        rightPad: 82,
        rowHeight: 50,
        ariaLabel: "Serial baseline versus agy-fast batched workflow duration",
      });
    }

    if (presetsHost) {
      presetsHost.replaceChildren();
      workflows.forEach((wf, idx) => {
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "preset-btn";
        btn.textContent = wf.label;
        btn.setAttribute("aria-pressed", String(idx === 0));
        btn.addEventListener("click", () => {
          activePreset = wf;
          sliderOps.value = String(wf.serialCalls);
          for (const sib of presetsHost.querySelectorAll(".preset-btn")) {
            sib.setAttribute("aria-pressed", String(sib === btn));
          }
          renderSpeedup();
        });
        presetsHost.appendChild(btn);
      });
    }

    sliderOps.value = String(activePreset.serialCalls);
    sliderOverhead.value = String(
      (data.antigravityRoundTripModel.defaultReviewMs || 400) +
        (data.antigravityRoundTripModel.defaultModelStepMs || 800)
    );
    sliderOps.addEventListener("input", renderSpeedup);
    sliderOverhead.addEventListener("input", renderSpeedup);
    renderSpeedup();

    // 1b. Rust vs TypeScript (INK-Q/agy-fast) comparison section
    const vsSection = document.getElementById("vs-typescript");
    const vs = data.vsTypescript;
    if (vsSection && vs) {
      const poly = vs.latency.polyglot;
      const hook = vs.latency.sessionStart;
      const out6 = vs.latency.outline6RustFiles;
      const rss = vs.memoryRssMb;
      const po = vs.promptOverheadPerTurn;

      setText("vs-ts-search4", `${poly.search4.p50Speedup.ink.toFixed(1)}x`);
      setText("vs-ts-outline6", `${out6.p50Speedup.toFixed(1)}x`);
      setText("vs-ts-ram", `-${rss.savedPct}%`);
      setText("vs-ts-ram-label", `Peak RSS (${rss.ts} -> ${rss.rust} MB)`);
      setText("vs-ts-tokens", `-${po.combined.rustCompactMinimal.savedPct}%`);
      setText(
        "vs-ts-samples-meta",
        `${vs.samples} interleaved samples · ${vs.reference.runtime}`
      );

      const then = po.rules;
      const rulesChanged =
        sizes.rules.default.estTokens !== then.rustDefault.estTokens ||
        sizes.rules.compact.estTokens !== then.rustCompact.estTokens;
      setText(
        "vs-ts-source",
        `Measured on ${measured}.` +
          (rulesChanged
            ? ` In v${sizes.measuredOn.version} the default rules have ${sizes.rules.default.estTokens} tokens instead of ${then.rustDefault.estTokens}, and the compact rules ${sizes.rules.compact.estTokens} instead of ${then.rustCompact.estTokens}.`
            : "")
      );

      const vsEnvStrip = document.getElementById("vs-ts-env-strip");
      if (vsEnvStrip) {
        vsEnvStrip.textContent = [
          `Reference: ${vs.reference.name} v${vs.reference.version} (${vs.reference.gitSha})`,
          `Runtime: ${vs.reference.runtime}`,
          `Candidate: agy-fast-rs v${data.project.version} (${data.project.gitSha})`,
          `Samples: ${vs.samples} interleaved`,
        ].join("  |  ");
      }

      const vsLatRows = [
        {
          label: "SessionStart hook",
          sublabel: `${hook.p50Speedup.toFixed(2)}x faster`,
          a: hook.ts.p50Ms,
          b: hook.rust.p50Ms,
          labelA: `${hook.ts.p50Ms} ms`,
          labelB: `${hook.rust.p50Ms} ms`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
        {
          label: "Warm batch_search (4 queries)",
          sublabel: `${poly.search4.p50Speedup.ink.toFixed(1)}x faster · 2,000 files`,
          a: poly.search4.ink.p50Ms,
          b: poly.search4.candidate.p50Ms,
          labelA: `${poly.search4.ink.p50Ms} ms`,
          labelB: `${poly.search4.candidate.p50Ms} ms`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
        {
          label: "MCP cold start (initialize)",
          sublabel: `${poly.initialize.p50Speedup.ink.toFixed(2)}x faster`,
          a: poly.initialize.ink.p50Ms,
          b: poly.initialize.candidate.p50Ms,
          labelA: `${poly.initialize.ink.p50Ms} ms`,
          labelB: `${poly.initialize.candidate.p50Ms} ms`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
        {
          label: "Cold firstSearch (1 query)",
          sublabel: `${poly.firstSearch.p50Speedup.ink.toFixed(2)}x faster · 2,000 files`,
          a: poly.firstSearch.ink.p50Ms,
          b: poly.firstSearch.candidate.p50Ms,
          labelA: `${poly.firstSearch.ink.p50Ms} ms`,
          labelB: `${poly.firstSearch.candidate.p50Ms} ms`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
        {
          label: "Warm batch_search (1 query)",
          sublabel: `${poly.search1.p50Speedup.ink.toFixed(1)}x faster · 2,000 files`,
          a: poly.search1.ink.p50Ms,
          b: poly.search1.candidate.p50Ms,
          labelA: `${poly.search1.ink.p50Ms} ms`,
          labelB: `${poly.search1.candidate.p50Ms} ms`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
        {
          label: "Warm quick_outline (6 Rust files)",
          sublabel: `${out6.p50Speedup.toFixed(1)}x faster · skeleton mode`,
          a: out6.ts.p50Ms,
          b: out6.rust.p50Ms,
          labelA: `${out6.ts.p50Ms} ms`,
          labelB: `${out6.rust.p50Ms} ms`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
        {
          label: "run_checks (2 echo cmds)",
          sublabel: `${poly.checks.p50Speedup.ink.toFixed(2)}x faster`,
          a: poly.checks.ink.p50Ms,
          b: poly.checks.candidate.p50Ms,
          labelA: `${poly.checks.ink.p50Ms} ms`,
          labelB: `${poly.checks.candidate.p50Ms} ms`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
      ];
      renderPairedBarChart(
        document.getElementById("chart-vs-ts-latency"),
        vsLatRows,
        {
          width: 780,
          labelWidth: 255,
          rightPad: 112,
          rowHeight: 48,
          ariaLabel: "Head-to-head latency in milliseconds comparing TypeScript agy-fast to agy-fast-rs",
        }
      );

      const roTok =
        po.rules.rustCompact.estTokens + po.schema.rustReadonlyProfile.estTokens;
      const roSavedPct = (
        (1 - roTok / po.combined.tsDefault.estTokens) *
        100
      ).toFixed(1);
      const vsTokRows = [
        {
          label: "rules/AGENTS.md (default)",
          sublabel: `-${po.rules.rustDefault.savedPct}% vs TS (${po.rules.rustDefault.reductionRatio}x smaller)`,
          a: po.rules.ts.estTokens,
          b: po.rules.rustDefault.estTokens,
          labelA: `${po.rules.ts.estTokens.toLocaleString()} tok`,
          labelB: `${po.rules.rustDefault.estTokens.toLocaleString()} tok`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
        {
          label: "rules/AGENTS.md (compact)",
          sublabel: `-${po.rules.rustCompact.savedPct}% vs TS (${po.rules.rustCompact.reductionRatio}x smaller)`,
          a: po.rules.ts.estTokens,
          b: po.rules.rustCompact.estTokens,
          labelA: `${po.rules.ts.estTokens.toLocaleString()} tok`,
          labelB: `${po.rules.rustCompact.estTokens.toLocaleString()} tok`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
        {
          label: "Per-turn combined (default)",
          sublabel: `-${po.combined.rustDefault.savedPct}% (-${(po.combined.rustDefault.savedTokens40Turns / 1000).toFixed(1)}k / 40 turns)`,
          a: po.combined.tsDefault.estTokens,
          b: po.combined.rustDefault.estTokens,
          labelA: `${po.combined.tsDefault.estTokens.toLocaleString()} tok`,
          labelB: `${po.combined.rustDefault.estTokens.toLocaleString()} tok`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
        {
          label: "Per-turn (compact + minimal)",
          sublabel: `-${po.combined.rustCompactMinimal.savedPct}% (-${(po.combined.rustCompactMinimal.savedTokens40Turns / 1000).toFixed(1)}k / 40 turns)`,
          a: po.combined.tsDefault.estTokens,
          b: po.combined.rustCompactMinimal.estTokens,
          labelA: `${po.combined.tsDefault.estTokens.toLocaleString()} tok`,
          labelB: `${po.combined.rustCompactMinimal.estTokens.toLocaleString()} tok`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
        {
          label: "Per-turn (compact + readonly)",
          sublabel: `-${roSavedPct}% (-${(((po.combined.tsDefault.estTokens - roTok) * 40) / 1000).toFixed(1)}k / 40 turns)`,
          a: po.combined.tsDefault.estTokens,
          b: roTok,
          labelA: `${po.combined.tsDefault.estTokens.toLocaleString()} tok`,
          labelB: `${roTok.toLocaleString()} tok`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
      ];
      renderPairedBarChart(
        document.getElementById("chart-vs-ts-tokens"),
        vsTokRows,
        {
          width: 780,
          labelWidth: 255,
          rightPad: 112,
          rowHeight: 48,
          ariaLabel: "Per-turn rules and MCP schema token overhead comparing TypeScript agy-fast to agy-fast-rs",
        }
      );

      const tbody = document.getElementById("vs-ts-table-body");
      if (tbody) {
        const q6 = comp.quickOutline6RustFiles;
        const s2 = comp.readSlices2Symbols;
        const summaryRows = [
          [
            "Warm batch_search (4 queries, 2,000 files)",
            `${poly.search4.ink.p50Ms} ms`,
            `${poly.search4.candidate.p50Ms} ms`,
            `${poly.search4.p50Speedup.ink.toFixed(1)}x faster`,
          ],
          [
            "Warm batch_search (1 query, 2,000 files)",
            `${poly.search1.ink.p50Ms} ms`,
            `${poly.search1.candidate.p50Ms} ms`,
            `${poly.search1.p50Speedup.ink.toFixed(1)}x faster`,
          ],
          [
            "Warm quick_outline (6 Rust files, skeleton)",
            `${out6.ts.p50Ms} ms`,
            `${out6.rust.p50Ms} ms`,
            `${out6.p50Speedup.toFixed(1)}x faster`,
          ],
          [
            "MCP cold start (initialize)",
            `${poly.initialize.ink.p50Ms} ms`,
            `${poly.initialize.candidate.p50Ms} ms`,
            `${poly.initialize.p50Speedup.ink.toFixed(2)}x faster`,
          ],
          [
            "SessionStart hook (session-start)",
            `${hook.ts.p50Ms} ms`,
            `${hook.rust.p50Ms} ms`,
            `${hook.p50Speedup.toFixed(2)}x faster`,
          ],
          [
            "Cold firstSearch (2,000 files)",
            `${poly.firstSearch.ink.p50Ms} ms`,
            `${poly.firstSearch.candidate.p50Ms} ms`,
            `${poly.firstSearch.p50Speedup.ink.toFixed(2)}x faster`,
          ],
          [
            "read_slices (line range) / apply_edits (dryRun)",
            `${poly.slice.ink.p50Ms} ms / ${poly.editPreview.ink.p50Ms} ms`,
            `${poly.slice.candidate.p50Ms} ms / ${poly.editPreview.candidate.p50Ms} ms`,
            `${poly.slice.p50Speedup.ink.toFixed(2)}x / ${poly.editPreview.p50Speedup.ink.toFixed(2)}x faster`,
          ],
          [
            "Peak process memory (RSS)",
            `${rss.ts} MB`,
            `${rss.rust} MB`,
            `${rss.reductionRatio.toFixed(2)}x less RAM (-${rss.savedPct}%)`,
          ],
          [
            "Always-on rules/AGENTS.md (default / compact)",
            `${po.rules.ts.estTokens.toLocaleString()} tok`,
            `${po.rules.rustDefault.estTokens.toLocaleString()} / ${po.rules.rustCompact.estTokens.toLocaleString()} tok`,
            `-${po.rules.rustDefault.savedPct}% / -${po.rules.rustCompact.savedPct}%`,
          ],
          [
            "Combined per-turn prompt (rules + schema)",
            `${po.combined.tsDefault.estTokens.toLocaleString()} tok`,
            `${po.combined.rustDefault.estTokens.toLocaleString()} / ${po.combined.rustCompactMinimal.estTokens.toLocaleString()} tok`,
            `-${po.combined.rustDefault.savedPct}% / -${po.combined.rustCompactMinimal.savedPct}%`,
          ],
          [
            "Context saved vs raw reads (quick_outline 6 files)",
            `${q6.rawEstTokens.toLocaleString()} tok raw`,
            `${q6.batchedEstTokens.toLocaleString()} tok skeleton`,
            `${q6.reductionRatio.toFixed(1)}x fewer (-${q6.tokensSavedPct}%)`,
          ],
          [
            "Context saved vs raw reads (read_slices 2 symbols)",
            `${s2.rawEstTokens.toLocaleString()} tok raw`,
            `${s2.batchedEstTokens.toLocaleString()} tok slices`,
            `${s2.reductionRatio.toFixed(1)}x fewer (-${s2.tokensSavedPct}%)`,
          ],
        ];
        tbody.replaceChildren();
        for (const [metric, tsVal, rsVal, gain] of summaryRows) {
          const tr = document.createElement("tr");
          const td1 = document.createElement("td");
          td1.textContent = metric;
          const td2 = document.createElement("td");
          const c2 = document.createElement("code");
          c2.textContent = tsVal;
          td2.appendChild(c2);
          const td3 = document.createElement("td");
          const c3 = document.createElement("code");
          c3.textContent = rsVal;
          td3.appendChild(c3);
          const td4 = document.createElement("td");
          const pill = document.createElement("span");
          pill.className = "status-pill";
          pill.textContent = gain;
          td4.appendChild(pill);
          tr.append(td1, td2, td3, td4);
          tbody.appendChild(tr);
        }
      }
    } else if (vsSection) {
      vsSection.hidden = true;
    }

    // 2. Release binary local execution latency chart
    const latencyRows = [
      {
        label: "Cold start (init + tools/list)",
        sublabel: `min ${lat.coldStartInitializeAndList.minMs} ms`,
        a: lat.coldStartInitializeAndList.p50Ms,
        b: lat.coldStartInitializeAndList.p95Ms,
        labelA: `${lat.coldStartInitializeAndList.p50Ms} ms`,
        labelB: `p95 ${lat.coldStartInitializeAndList.p95Ms} ms`,
      },
      {
        label: "SessionStart hook",
        sublabel: `${lat.sessionStartHook.payloadBytes} B JSON`,
        a: lat.sessionStartHook.p50Ms,
        b: lat.sessionStartHook.p95Ms,
        labelA: `${lat.sessionStartHook.p50Ms} ms`,
        labelB: `p95 ${lat.sessionStartHook.p95Ms} ms`,
      },
      {
        label: "batch_search (5 queries)",
        sublabel: "text + regex + symbol + glob + git",
        a: lat.warmBatchSearch5Queries.p50Ms,
        b: lat.warmBatchSearch5Queries.p95Ms,
        labelA: `${lat.warmBatchSearch5Queries.p50Ms} ms`,
        labelB: `p95 ${lat.warmBatchSearch5Queries.p95Ms} ms`,
      },
      {
        label: "quick_outline (6 Rust files)",
        sublabel: "skeleton mode",
        a: lat.warmQuickOutline6Files.p50Ms,
        b: lat.warmQuickOutline6Files.p95Ms,
        labelA: `${lat.warmQuickOutline6Files.p50Ms} ms`,
        labelB: `p95 ${lat.warmQuickOutline6Files.p95Ms} ms`,
      },
      {
        label: "read_slices (2 symbols)",
        sublabel: "targeted extraction",
        a: lat.warmReadSlices2Symbols.p50Ms,
        b: lat.warmReadSlices2Symbols.p95Ms,
        labelA: `${lat.warmReadSlices2Symbols.p50Ms} ms`,
        labelB: `p95 ${lat.warmReadSlices2Symbols.p95Ms} ms`,
      },
      {
        label: "apply_edits (3 files atomic)",
        sublabel: "write + rename",
        a: lat.warmApplyEdits3Files.p50Ms,
        b: lat.warmApplyEdits3Files.p95Ms,
        labelA: `${lat.warmApplyEdits3Files.p50Ms} ms`,
        labelB: `p95 ${lat.warmApplyEdits3Files.p95Ms} ms`,
      },
      {
        label: "run_checks (3 x 120ms)",
        sublabel: `concurrent ${lat.runChecksConcurrencySpeedup}x vs sequential`,
        a: lat.runChecks3Concurrent.p50Ms,
        b: lat.runChecks3Sequential.p50Ms,
        labelA: `${lat.runChecks3Concurrent.p50Ms} ms (conc)`,
        labelB: `${lat.runChecks3Sequential.p50Ms} ms (seq)`,
      },
    ];
    renderPairedBarChart(document.getElementById("chart-latency"), latencyRows, {
      width: 780,
      labelWidth: 235,
      rightPad: 132,
      rowHeight: 48,
      ariaLabel: "Measured release binary execution latencies in milliseconds",
    });

    // 3. Context & token compression chart
    const q6 = sizes.contextCompression.quickOutline6RustFiles;
    const s2 = sizes.contextCompression.readSlices2Symbols;
    renderPairedBarChart(
      document.getElementById("chart-compression"),
      [
        {
          label: "6 installer .rs files",
          sublabel: `${q6.reductionRatio}x fewer (-${q6.tokensSavedPct}%)`,
          a: q6.rawEstTokens,
          b: q6.batchedEstTokens,
          labelA: `${q6.rawEstTokens.toLocaleString()} tok`,
          labelB: `${q6.batchedEstTokens.toLocaleString()} tok`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
        {
          label: "2 files -> 2 symbols",
          sublabel: `${s2.reductionRatio}x fewer (-${s2.tokensSavedPct}%)`,
          a: s2.rawEstTokens,
          b: s2.batchedEstTokens,
          labelA: `${s2.rawEstTokens.toLocaleString()} tok`,
          labelB: `${s2.batchedEstTokens.toLocaleString()} tok`,
          colorA: "var(--baseline)",
          colorB: "var(--accent)",
        },
      ],
      {
        width: 500,
        labelWidth: 196,
        rightPad: 96,
        rowHeight: 56,
        ariaLabel: "Measured token compression comparing full file reads to quick_outline and read_slices",
      }
    );

    // 4. Schema & rules budgets chart
    const b = data.budgets;
    renderPairedBarChart(
      document.getElementById("chart-budgets"),
      [
        {
          label: "rules/AGENTS.md (default)",
          sublabel: `~${b.rules.default.estTokens} tok`,
          a: b.rules.default.bytes,
          labelA: `${b.rules.default.bytes.toLocaleString()} B`,
        },
        {
          label: "rules/AGENTS.md (compact)",
          sublabel: `~${b.rules.compact.estTokens} tok`,
          a: b.rules.compact.bytes,
          labelA: `${b.rules.compact.bytes.toLocaleString()} B`,
        },
        {
          label: "Schema: full (5 tools)",
          sublabel: `~${b.schemas.fullStandard.estTokens} tok`,
          a: b.schemas.fullStandard.bytes,
          labelA: `${b.schemas.fullStandard.bytes.toLocaleString()} B`,
        },
        {
          label: "Schema: minimal (3 tools)",
          sublabel: `~${b.schemas.minimalProfile.estTokens} tok`,
          a: b.schemas.minimalProfile.bytes,
          labelA: `${b.schemas.minimalProfile.bytes.toLocaleString()} B`,
        },
        {
          label: "Schema: readonly (3 tools)",
          sublabel: `~${b.schemas.readonlyProfile.estTokens} tok`,
          a: b.schemas.readonlyProfile.bytes,
          labelA: `${b.schemas.readonlyProfile.bytes.toLocaleString()} B`,
        },
      ],
      {
        width: 460,
        labelWidth: 175,
        rightPad: 82,
        rowHeight: 44,
        capLine: { value: b.antigravityRuleCapBytes, label: "24,000 B cap" },
        ariaLabel: "Measured rules and MCP schema byte budgets against Antigravity 24,000 byte cap",
      }
    );
  }

  // Scroll-spy for left TOC rail
  const tocLinks = Array.from(document.querySelectorAll(".toc-list a"));
  const sections = tocLinks
    .map((a) => document.querySelector(a.getAttribute("href")))
    .filter(Boolean);
  if ("IntersectionObserver" in window && sections.length > 0) {
    const io = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) {
          if (entry.isIntersecting) {
            const id = `#${entry.target.id}`;
            for (const link of tocLinks) {
              link.setAttribute("aria-current", String(link.getAttribute("href") === id));
            }
          }
        }
      },
      { rootMargin: "-20% 0px -65% 0px" }
    );
    for (const sec of sections) io.observe(sec);
  }

  // Changelog. docs.yml puts CHANGELOG.md next to this page for each deployment.
  const REPO_URL = "https://github.com/PyModel/agy-fast-rs";
  const MAINTAINER_CREDIT = / by @elkaix$/;

  function appendInlineMarkdown(host, text) {
    const token = /\*\*(.+?)\*\*|`([^`]+)`|\[([^\]]+)\]\((https:\/\/[^)\s]+)\)/g;
    let end = 0;
    for (const m of text.matchAll(token)) {
      host.append(text.slice(end, m.index));
      end = m.index + m[0].length;
      const el = document.createElement(m[1] !== undefined ? "strong" : m[2] !== undefined ? "code" : "a");
      el.textContent = m[1] ?? m[2] ?? m[3];
      if (m[4]) el.href = m[4];
      host.append(el);
    }
    host.append(text.slice(end));
  }

  function parseChangelog(markdown) {
    const releases = [];
    let group = null;
    for (const line of markdown.split(/\r?\n/)) {
      const release = line.match(/^## \[?(\d[^\]\s]*)\]?(?:\((https:\/\/[^)]+)\))? (?:- |\()(\d{4}-\d{2}-\d{2})\)?$/);
      if (release) {
        releases.push({ version: release[1], compareUrl: release[2], date: release[3], groups: [] });
        group = null;
        continue;
      }
      const heading = line.match(/^### (.+)$/);
      if (heading && releases.length > 0) {
        group = { title: heading[1], items: new Map() };
        releases.at(-1).groups.push(group);
        continue;
      }
      const item = line.match(/^[*-] (.+)$/);
      if (!item || !group) continue;
      // A pull request and its commit often have the same text. Show it once.
      const text = item[1].replace(MAINTAINER_CREDIT, "");
      const key = text.replace(/ \(\[[0-9a-f]{7,}\]\(.*$/, "").replace(/^\*\*[^*]+\*\* /, "");
      if (!group.items.has(key)) group.items.set(key, text);
    }
    return releases;
  }

  function renderChangelog(host, releases) {
    host.replaceChildren(
      ...releases.map((release, index) => {
        const box = document.createElement("details");
        box.className = "release";
        box.open = index === 0;
        const summary = document.createElement("summary");
        const version = document.createElement("strong");
        version.textContent = `v${release.version}`;
        const date = document.createElement("time");
        date.dateTime = release.date;
        date.textContent = release.date;
        summary.append(version, date);
        box.append(summary);
        for (const group of release.groups) {
          const title = document.createElement("h3");
          title.textContent = group.title;
          const list = document.createElement("ul");
          for (const text of group.items.values()) {
            const li = document.createElement("li");
            appendInlineMarkdown(li, text);
            list.append(li);
          }
          box.append(title, list);
        }
        // v0.1.0 has no tag, so it has no files and the next release has no comparison.
        if (release.compareUrl) {
          const links = document.createElement("p");
          const commits = releases[index + 1]?.compareUrl ? ` · [All commits](${release.compareUrl})` : "";
          appendInlineMarkdown(links, `[Files of v${release.version}](${REPO_URL}/releases/tag/v${release.version})${commits}`);
          box.append(links);
        }
        return box;
      })
    );
  }

  // The charts and the changelog load after the browser went to the section in the address, and move it.
  let readerMoved = false;
  for (const type of ["wheel", "touchstart", "keydown", "pointerdown"]) {
    window.addEventListener(type, () => (readerMoved = true), { once: true, passive: true });
  }
  // After a reload, the browser restores the reading position itself.
  const opened = performance.getEntriesByType("navigation")[0]?.type === "navigate";
  function returnToSection() {
    if (!opened || readerMoved || window.location.hash.length < 2) return;
    document.getElementById(window.location.hash.slice(1))?.scrollIntoView({ behavior: "instant" });
  }

  const changelogHost = document.getElementById("changelog-list");
  if (changelogHost) {
    fetch("./CHANGELOG.md")
      .then((res) => {
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        return res.text();
      })
      .then((markdown) => {
        const releases = parseChangelog(markdown);
        if (releases.length === 0) throw new Error("no releases found");
        renderChangelog(changelogHost, releases);
      })
      .catch(() => {
        changelogHost.replaceChildren();
        appendInlineMarkdown(changelogHost, `The changelog could not be loaded here. [Read it on GitHub](${REPO_URL}/blob/main/CHANGELOG.md).`);
      })
      .finally(returnToSection);
  }

  // GitHub allows 60 anonymous requests per hour and address, so the count is kept for an hour.
  // Without a count the button is a plain link.
  const STARS_KEY = "agy-fast-docs-stars";
  const STARS_TTL_MS = 3_600_000;

  function showStars(count) {
    const box = document.getElementById("github-stars");
    const label = document.getElementById("github-stars-count");
    if (!box || !label || !Number.isInteger(count)) return;
    label.textContent = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 }).format(count);
    box.hidden = false;
    const link = box.closest("a");
    const text = `PyModel/agy-fast-rs on GitHub, ${count} ${count === 1 ? "star" : "stars"}`;
    link.setAttribute("aria-label", text);
    link.setAttribute("title", text);
  }

  let savedStars = null;
  try {
    savedStars = JSON.parse(window.localStorage.getItem(STARS_KEY));
  } catch {
    savedStars = null;
  }
  showStars(savedStars?.count);
  if (!(Date.now() - savedStars?.at < STARS_TTL_MS)) {
    fetch("https://api.github.com/repos/PyModel/agy-fast-rs")
      .then((res) => (res.ok ? res.json() : null))
      .then((repo) => {
        if (!Number.isInteger(repo?.stargazers_count)) return;
        showStars(repo.stargazers_count);
        window.localStorage.setItem(STARS_KEY, JSON.stringify({ count: repo.stargazers_count, at: Date.now() }));
      })
      .catch(() => {});
  }

  fetch("./data/benchmarks.json")
    .then((res) => {
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      return res.json();
    })
    .then(hydrateBenchmarks)
    .catch((err) => {
      const envStrip = document.getElementById("env-strip");
      if (envStrip) {
        envStrip.textContent = `Could not load data/benchmarks.json (${err.message}). Run ./evals/measure_docs_benchmarks.sh and serve site/ over HTTP.`;
      }
    })
    .finally(returnToSection);
})();

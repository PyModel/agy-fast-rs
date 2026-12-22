import { renderPairedBarChart } from "./charts.js";
import { t } from "./i18n.js";

function formatSec(ms) {
  return `${(ms / 1000).toFixed(2)} s`;
}

export function hydrateBenchmarks(data) {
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
  setText("facts-source", t("Speed: {0}  |  Token reduction and binary size: v{1}", measured, sizes.measuredOn.version));
  setText("compression-meta", t("v{0} · real repo Rust files", sizes.measuredOn.version));
  setText("budgets-meta", t("v{0} vs 24,000 B Antigravity cap", sizes.measuredOn.version));
  setText("rules-default-tok", String(sizes.rules.default.estTokens));
  setText("rules-compact-tok", String(sizes.rules.compact.estTokens));
  setText("latency-samples-meta", t("{0} samples · p50 & p95", env.samplesPerLatencyMetric));

  const envStrip = document.getElementById("env-strip");
  if (envStrip) {
    envStrip.textContent = [
      t("Host: {0} ({1})", env.cpu, env.os),
      t("Compiler: {0}", env.rustc),
      t("Binary: {0} MB ({1})", env.binaryMb, env.profile),
      t("Version: v{0} ({1})", data.project.version, data.project.gitSha),
      t("Measured: {0}", data.generatedAtUtc),
    ].join("  |  ");
  }

  const methodEl = document.getElementById("model-methodology");
  if (methodEl) {
    methodEl.textContent = t("Methodology: {0}", t(data.antigravityRoundTripModel.methodology));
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
    label: t("Custom batch"),
    serialCalls: 10,
    batchedCalls: 2,
    batchedLocalExecMs: 12,
    serialLocalExecMs: 25,
    toolsUsed: "agy-fast",
  };

  function renderSpeedup() {
    const serialOps = Number(sliderOps.value);
    const overheadMs = Number(sliderOverhead.value);
    valOps.textContent = t("{0} calls", serialOps);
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
        label: t(wf.label),
        sublabel: t("{0} -> {1} call(s) · {2}x faster", sCalls, bCalls, ratio),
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
      ariaLabel: t("Serial baseline versus agy-fast batched workflow duration"),
    });
  }

  if (presetsHost) {
    presetsHost.replaceChildren();
    workflows.forEach((wf, idx) => {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "preset-btn";
      btn.textContent = t(wf.label);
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
    setText("vs-ts-ram-label", t("Peak RSS ({0} -> {1} MB)", rss.ts, rss.rust));
    setText("vs-ts-tokens", `-${po.combined.rustCompactMinimal.savedPct}%`);
    setText(
      "vs-ts-samples-meta",
      t("{0} interleaved samples · {1}", vs.samples, vs.reference.runtime)
    );

    const then = po.rules;
    const rulesChanged =
      sizes.rules.default.estTokens !== then.rustDefault.estTokens ||
      sizes.rules.compact.estTokens !== then.rustCompact.estTokens;
    setText(
      "vs-ts-source",
      t("Measured on {0}.", measured) +
        (rulesChanged
          ? t(
              " In v{0} the default rules have {1} tokens instead of {2}, and the compact rules {3} instead of {4}.",
              sizes.measuredOn.version,
              sizes.rules.default.estTokens,
              then.rustDefault.estTokens,
              sizes.rules.compact.estTokens,
              then.rustCompact.estTokens
            )
          : "")
    );

    const vsEnvStrip = document.getElementById("vs-ts-env-strip");
    if (vsEnvStrip) {
      vsEnvStrip.textContent = [
        t("Reference: {0} v{1} ({2})", vs.reference.name, vs.reference.version, vs.reference.gitSha),
        t("Runtime: {0}", vs.reference.runtime),
        t("Candidate: agy-fast-rs v{0} ({1})", data.project.version, data.project.gitSha),
        t("Samples: {0} interleaved", vs.samples),
      ].join("  |  ");
    }

    const vsLatRows = [
      {
        label: t("SessionStart hook"),
        sublabel: t("{0}x faster", hook.p50Speedup.toFixed(2)),
        a: hook.ts.p50Ms,
        b: hook.rust.p50Ms,
        labelA: `${hook.ts.p50Ms} ms`,
        labelB: `${hook.rust.p50Ms} ms`,
        colorA: "var(--baseline)",
        colorB: "var(--accent)",
      },
      {
        label: t("Warm batch_search (4 queries)"),
        sublabel: t("{0}x faster · 2,000 files", poly.search4.p50Speedup.ink.toFixed(1)),
        a: poly.search4.ink.p50Ms,
        b: poly.search4.candidate.p50Ms,
        labelA: `${poly.search4.ink.p50Ms} ms`,
        labelB: `${poly.search4.candidate.p50Ms} ms`,
        colorA: "var(--baseline)",
        colorB: "var(--accent)",
      },
      {
        label: t("MCP cold start (initialize)"),
        sublabel: t("{0}x faster", poly.initialize.p50Speedup.ink.toFixed(2)),
        a: poly.initialize.ink.p50Ms,
        b: poly.initialize.candidate.p50Ms,
        labelA: `${poly.initialize.ink.p50Ms} ms`,
        labelB: `${poly.initialize.candidate.p50Ms} ms`,
        colorA: "var(--baseline)",
        colorB: "var(--accent)",
      },
      {
        label: t("Cold firstSearch (1 query)"),
        sublabel: t("{0}x faster · 2,000 files", poly.firstSearch.p50Speedup.ink.toFixed(2)),
        a: poly.firstSearch.ink.p50Ms,
        b: poly.firstSearch.candidate.p50Ms,
        labelA: `${poly.firstSearch.ink.p50Ms} ms`,
        labelB: `${poly.firstSearch.candidate.p50Ms} ms`,
        colorA: "var(--baseline)",
        colorB: "var(--accent)",
      },
      {
        label: t("Warm batch_search (1 query)"),
        sublabel: t("{0}x faster · 2,000 files", poly.search1.p50Speedup.ink.toFixed(1)),
        a: poly.search1.ink.p50Ms,
        b: poly.search1.candidate.p50Ms,
        labelA: `${poly.search1.ink.p50Ms} ms`,
        labelB: `${poly.search1.candidate.p50Ms} ms`,
        colorA: "var(--baseline)",
        colorB: "var(--accent)",
      },
      {
        label: t("Warm quick_outline (6 Rust files)"),
        sublabel: t("{0}x faster · skeleton mode", out6.p50Speedup.toFixed(1)),
        a: out6.ts.p50Ms,
        b: out6.rust.p50Ms,
        labelA: `${out6.ts.p50Ms} ms`,
        labelB: `${out6.rust.p50Ms} ms`,
        colorA: "var(--baseline)",
        colorB: "var(--accent)",
      },
      {
        label: t("run_checks (2 echo cmds)"),
        sublabel: t("{0}x faster", poly.checks.p50Speedup.ink.toFixed(2)),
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
        ariaLabel: t("Head-to-head latency in milliseconds comparing TypeScript agy-fast to agy-fast-rs"),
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
        label: t("rules/AGENTS.md (default)"),
        sublabel: t("-{0}% vs TS ({1}x smaller)", po.rules.rustDefault.savedPct, po.rules.rustDefault.reductionRatio),
        a: po.rules.ts.estTokens,
        b: po.rules.rustDefault.estTokens,
        labelA: `${po.rules.ts.estTokens.toLocaleString()} tok`,
        labelB: `${po.rules.rustDefault.estTokens.toLocaleString()} tok`,
        colorA: "var(--baseline)",
        colorB: "var(--accent)",
      },
      {
        label: t("rules/AGENTS.md (compact)"),
        sublabel: t("-{0}% vs TS ({1}x smaller)", po.rules.rustCompact.savedPct, po.rules.rustCompact.reductionRatio),
        a: po.rules.ts.estTokens,
        b: po.rules.rustCompact.estTokens,
        labelA: `${po.rules.ts.estTokens.toLocaleString()} tok`,
        labelB: `${po.rules.rustCompact.estTokens.toLocaleString()} tok`,
        colorA: "var(--baseline)",
        colorB: "var(--accent)",
      },
      {
        label: t("Per-turn combined (default)"),
        sublabel: t("-{0}% (-{1}k / 40 turns)", po.combined.rustDefault.savedPct, (po.combined.rustDefault.savedTokens40Turns / 1000).toFixed(1)),
        a: po.combined.tsDefault.estTokens,
        b: po.combined.rustDefault.estTokens,
        labelA: `${po.combined.tsDefault.estTokens.toLocaleString()} tok`,
        labelB: `${po.combined.rustDefault.estTokens.toLocaleString()} tok`,
        colorA: "var(--baseline)",
        colorB: "var(--accent)",
      },
      {
        label: t("Per-turn (compact + minimal)"),
        sublabel: t("-{0}% (-{1}k / 40 turns)", po.combined.rustCompactMinimal.savedPct, (po.combined.rustCompactMinimal.savedTokens40Turns / 1000).toFixed(1)),
        a: po.combined.tsDefault.estTokens,
        b: po.combined.rustCompactMinimal.estTokens,
        labelA: `${po.combined.tsDefault.estTokens.toLocaleString()} tok`,
        labelB: `${po.combined.rustCompactMinimal.estTokens.toLocaleString()} tok`,
        colorA: "var(--baseline)",
        colorB: "var(--accent)",
      },
      {
        label: t("Per-turn (compact + readonly)"),
        sublabel: t("-{0}% (-{1}k / 40 turns)", roSavedPct, (((po.combined.tsDefault.estTokens - roTok) * 40) / 1000).toFixed(1)),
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
        ariaLabel: t("Per-turn rules and MCP schema token overhead comparing TypeScript agy-fast to agy-fast-rs"),
      }
    );

    const tbody = document.getElementById("vs-ts-table-body");
    if (tbody) {
      const q6 = comp.quickOutline6RustFiles;
      const s2 = comp.readSlices2Symbols;
      const summaryRows = [
        [
          t("Warm batch_search (4 queries, 2,000 files)"),
          `${poly.search4.ink.p50Ms} ms`,
          `${poly.search4.candidate.p50Ms} ms`,
          t("{0}x faster", poly.search4.p50Speedup.ink.toFixed(1)),
        ],
        [
          t("Warm batch_search (1 query, 2,000 files)"),
          `${poly.search1.ink.p50Ms} ms`,
          `${poly.search1.candidate.p50Ms} ms`,
          t("{0}x faster", poly.search1.p50Speedup.ink.toFixed(1)),
        ],
        [
          t("Warm quick_outline (6 Rust files, skeleton)"),
          `${out6.ts.p50Ms} ms`,
          `${out6.rust.p50Ms} ms`,
          t("{0}x faster", out6.p50Speedup.toFixed(1)),
        ],
        [
          t("MCP cold start (initialize)"),
          `${poly.initialize.ink.p50Ms} ms`,
          `${poly.initialize.candidate.p50Ms} ms`,
          t("{0}x faster", poly.initialize.p50Speedup.ink.toFixed(2)),
        ],
        [
          t("SessionStart hook (session-start)"),
          `${hook.ts.p50Ms} ms`,
          `${hook.rust.p50Ms} ms`,
          t("{0}x faster", hook.p50Speedup.toFixed(2)),
        ],
        [
          t("Cold firstSearch (2,000 files)"),
          `${poly.firstSearch.ink.p50Ms} ms`,
          `${poly.firstSearch.candidate.p50Ms} ms`,
          t("{0}x faster", poly.firstSearch.p50Speedup.ink.toFixed(2)),
        ],
        [
          t("read_slices (line range) / apply_edits (dryRun)"),
          `${poly.slice.ink.p50Ms} ms / ${poly.editPreview.ink.p50Ms} ms`,
          `${poly.slice.candidate.p50Ms} ms / ${poly.editPreview.candidate.p50Ms} ms`,
          t("{0}x / {1}x faster", poly.slice.p50Speedup.ink.toFixed(2), poly.editPreview.p50Speedup.ink.toFixed(2)),
        ],
        [
          t("Peak process memory (RSS)"),
          `${rss.ts} MB`,
          `${rss.rust} MB`,
          t("{0}x less RAM (-{1}%)", rss.reductionRatio.toFixed(2), rss.savedPct),
        ],
        [
          t("Always-on rules/AGENTS.md (default / compact)"),
          `${po.rules.ts.estTokens.toLocaleString()} tok`,
          `${po.rules.rustDefault.estTokens.toLocaleString()} / ${po.rules.rustCompact.estTokens.toLocaleString()} tok`,
          `-${po.rules.rustDefault.savedPct}% / -${po.rules.rustCompact.savedPct}%`,
        ],
        [
          t("Combined per-turn prompt (rules + schema)"),
          `${po.combined.tsDefault.estTokens.toLocaleString()} tok`,
          `${po.combined.rustDefault.estTokens.toLocaleString()} / ${po.combined.rustCompactMinimal.estTokens.toLocaleString()} tok`,
          `-${po.combined.rustDefault.savedPct}% / -${po.combined.rustCompactMinimal.savedPct}%`,
        ],
        [
          t("Context saved vs raw reads (quick_outline 6 files)"),
          t("{0} tok raw", q6.rawEstTokens.toLocaleString()),
          t("{0} tok skeleton", q6.batchedEstTokens.toLocaleString()),
          t("{0}x fewer (-{1}%)", q6.reductionRatio.toFixed(1), q6.tokensSavedPct),
        ],
        [
          t("Context saved vs raw reads (read_slices 2 symbols)"),
          t("{0} tok raw", s2.rawEstTokens.toLocaleString()),
          t("{0} tok slices", s2.batchedEstTokens.toLocaleString()),
          t("{0}x fewer (-{1}%)", s2.reductionRatio.toFixed(1), s2.tokensSavedPct),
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
      label: t("Cold start (init + tools/list)"),
      sublabel: `min ${lat.coldStartInitializeAndList.minMs} ms`,
      a: lat.coldStartInitializeAndList.p50Ms,
      b: lat.coldStartInitializeAndList.p95Ms,
      labelA: `${lat.coldStartInitializeAndList.p50Ms} ms`,
      labelB: `p95 ${lat.coldStartInitializeAndList.p95Ms} ms`,
    },
    {
      label: t("SessionStart hook"),
      sublabel: `${lat.sessionStartHook.payloadBytes} B JSON`,
      a: lat.sessionStartHook.p50Ms,
      b: lat.sessionStartHook.p95Ms,
      labelA: `${lat.sessionStartHook.p50Ms} ms`,
      labelB: `p95 ${lat.sessionStartHook.p95Ms} ms`,
    },
    {
      label: t("batch_search (5 queries)"),
      sublabel: t("text + regex + symbol + glob + git"),
      a: lat.warmBatchSearch5Queries.p50Ms,
      b: lat.warmBatchSearch5Queries.p95Ms,
      labelA: `${lat.warmBatchSearch5Queries.p50Ms} ms`,
      labelB: `p95 ${lat.warmBatchSearch5Queries.p95Ms} ms`,
    },
    {
      label: t("quick_outline (6 Rust files)"),
      sublabel: t("skeleton mode"),
      a: lat.warmQuickOutline6Files.p50Ms,
      b: lat.warmQuickOutline6Files.p95Ms,
      labelA: `${lat.warmQuickOutline6Files.p50Ms} ms`,
      labelB: `p95 ${lat.warmQuickOutline6Files.p95Ms} ms`,
    },
    {
      label: t("read_slices (2 symbols)"),
      sublabel: t("targeted extraction"),
      a: lat.warmReadSlices2Symbols.p50Ms,
      b: lat.warmReadSlices2Symbols.p95Ms,
      labelA: `${lat.warmReadSlices2Symbols.p50Ms} ms`,
      labelB: `p95 ${lat.warmReadSlices2Symbols.p95Ms} ms`,
    },
    {
      label: t("apply_edits (3 files atomic)"),
      sublabel: t("write + rename"),
      a: lat.warmApplyEdits3Files.p50Ms,
      b: lat.warmApplyEdits3Files.p95Ms,
      labelA: `${lat.warmApplyEdits3Files.p50Ms} ms`,
      labelB: `p95 ${lat.warmApplyEdits3Files.p95Ms} ms`,
    },
    {
      label: t("run_checks (3 x 120ms)"),
      sublabel: t("concurrent {0}x vs sequential", lat.runChecksConcurrencySpeedup),
      a: lat.runChecks3Concurrent.p50Ms,
      b: lat.runChecks3Sequential.p50Ms,
      labelA: t("{0} ms (conc)", lat.runChecks3Concurrent.p50Ms),
      labelB: t("{0} ms (seq)", lat.runChecks3Sequential.p50Ms),
    },
  ];
  renderPairedBarChart(document.getElementById("chart-latency"), latencyRows, {
    width: 780,
    labelWidth: 235,
    rightPad: 132,
    rowHeight: 48,
    ariaLabel: t("Measured release binary execution latencies in milliseconds"),
  });

  // 3. Context & token compression chart
  const q6 = sizes.contextCompression.quickOutline6RustFiles;
  const s2 = sizes.contextCompression.readSlices2Symbols;
  renderPairedBarChart(
    document.getElementById("chart-compression"),
    [
      {
        label: t("6 installer .rs files"),
        sublabel: t("{0}x fewer (-{1}%)", q6.reductionRatio, q6.tokensSavedPct),
        a: q6.rawEstTokens,
        b: q6.batchedEstTokens,
        labelA: `${q6.rawEstTokens.toLocaleString()} tok`,
        labelB: `${q6.batchedEstTokens.toLocaleString()} tok`,
        colorA: "var(--baseline)",
        colorB: "var(--accent)",
      },
      {
        label: t("2 files -> 2 symbols"),
        sublabel: t("{0}x fewer (-{1}%)", s2.reductionRatio, s2.tokensSavedPct),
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
      ariaLabel: t("Measured token compression comparing full file reads to quick_outline and read_slices"),
    }
  );

  // 4. Schema & rules budgets chart
  const b = data.budgets;
  renderPairedBarChart(
    document.getElementById("chart-budgets"),
    [
      {
        label: t("rules/AGENTS.md (default)"),
        sublabel: `~${b.rules.default.estTokens} tok`,
        a: b.rules.default.bytes,
        labelA: `${b.rules.default.bytes.toLocaleString()} B`,
      },
      {
        label: t("rules/AGENTS.md (compact)"),
        sublabel: `~${b.rules.compact.estTokens} tok`,
        a: b.rules.compact.bytes,
        labelA: `${b.rules.compact.bytes.toLocaleString()} B`,
      },
      {
        label: t("Schema: full (5 tools)"),
        sublabel: `~${b.schemas.fullStandard.estTokens} tok`,
        a: b.schemas.fullStandard.bytes,
        labelA: `${b.schemas.fullStandard.bytes.toLocaleString()} B`,
      },
      {
        label: t("Schema: minimal (3 tools)"),
        sublabel: `~${b.schemas.minimalProfile.estTokens} tok`,
        a: b.schemas.minimalProfile.bytes,
        labelA: `${b.schemas.minimalProfile.bytes.toLocaleString()} B`,
      },
      {
        label: t("Schema: readonly (3 tools)"),
        sublabel: `~${b.schemas.readonlyProfile.estTokens} tok`,
        a: b.schemas.readonlyProfile.bytes,
        labelA: `${b.schemas.readonlyProfile.bytes.toLocaleString()} B`,
      },
    ],
    {
      width: 460,
      labelWidth: 192,
      rightPad: 82,
      rowHeight: 44,
      capLine: { value: b.antigravityRuleCapBytes, label: t("24,000 B cap") },
      ariaLabel: t("Measured rules and MCP schema byte budgets against Antigravity 24,000 byte cap"),
    }
  );
}

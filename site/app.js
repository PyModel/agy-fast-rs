import { hydrateBenchmarks } from "./benchmarks.js";
import { REPO_URL, appendInlineMarkdown, parseChangelog, renderChangelog } from "./changelog.js";
import { t } from "./i18n.js";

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
  const nextLabel = isDark ? t("Switch to light theme") : t("Switch to dark theme");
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
    code: 'powershell -ExecutionPolicy ByPass -c "irm https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.ps1 | iex"\n' + t("# Or add shims to User PATH:") + "\n.\\scripts\\install.ps1 -AddToPath",
    note: "Verifies SHA-256 with Get-FileHash before extraction, writes Windows cmd.exe SessionStart hooks, and creates managed .cmd shims.",
  },
  source: {
    code: "git clone https://github.com/PyModel/agy-fast-rs.git\ncd agy-fast-rs\n./scripts/install.sh --from-source",
    note: "Requires Rust 1.101.0+. Compiles target/release/agy-fast-mcp with --locked and installs the embedded plugin bundle.",
  },
  project: {
    code: "agy-fast-mcp install --project /path/to/repo",
    note: "Installs into <repo>/.agents/plugins/agy-fast without touching your global ~/.gemini profile.",
  },
  agy: {
    code: "agy plugin install https://github.com/PyModel/agy-fast-rs",
    note: "Clones the source repo without bundling a binary (requires agy-fast-mcp on PATH; eligible clean global clones convert only when a published release is available on the release channel. The main channel requires a manual update). Prefer scripts/install.sh for self-contained installs with auto-updates and macOS GUI launchd PATH safety.",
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
    noteEl.textContent = t(entry.note);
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
  const defaultLabel = btn.getAttribute("aria-label");
  let resetTimer = null;
  btn.addEventListener("click", async () => {
    const target = document.getElementById(btn.dataset.copyTarget);
    if (!target) return;
    const text = target.textContent || "";
    try {
      await navigator.clipboard.writeText(text);
      if (resetTimer) window.clearTimeout(resetTimer);
      btn.classList.add("copied");
      btn.setAttribute("aria-label", t("Copied"));
      btn.setAttribute("title", t("Copied"));
      if (liveStatus) liveStatus.textContent = t("Copied command to clipboard.");
      resetTimer = window.setTimeout(() => {
        btn.classList.remove("copied");
        btn.setAttribute("aria-label", defaultLabel);
        btn.setAttribute("title", t("Copy"));
        resetTimer = null;
      }, 1600);
    } catch {
      btn.setAttribute("title", t("Select & copy"));
      if (liveStatus) liveStatus.textContent = t("Clipboard unavailable; select and copy manually.");
    }
  });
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

// The language link keeps the reader at the section that they are reading.
const langToggle = document.getElementById("lang-toggle");
langToggle?.addEventListener("click", () => {
  // The highlight in the list can be old, so look at the page. #budgets is inside #benchmarks: the last match is the closest.
  const line = window.innerHeight * 0.3;
  const current = sections.findLast((section) => section.getBoundingClientRect().top <= line);
  langToggle.hash = current ? current.id : window.location.hash;
});

// The charts and the changelog load after the browser went to the section in the address, and move it.
// lang.js records whether the reader moved it first.
// After a reload, the browser restores the reading position itself.
const opened = performance.getEntriesByType("navigation")[0]?.type === "navigate";
function returnToSection() {
  if (!opened || document.documentElement.dataset.readerMoved || window.location.hash.length < 2) return;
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
      appendInlineMarkdown(changelogHost, t("The changelog could not be loaded here. [Read it on GitHub]({0}).", `${REPO_URL}/blob/main/CHANGELOG.md`));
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
  const text = count === 1 ? t("PyModel/agy-fast-rs on GitHub, 1 star") : t("PyModel/agy-fast-rs on GitHub, {0} stars", count);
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
      envStrip.textContent = t(
          "Could not load data/benchmarks.json ({0}). Run ./evals/measure_docs_benchmarks.sh and serve site/ over HTTP.",
          err.message
        );
    }
  })
  .finally(returnToSection);

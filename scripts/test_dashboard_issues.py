"""Exercise the bundled dashboard reporter with synthetic snapshots and a minimal DOM."""

import shutil
import subprocess
import unittest
from pathlib import Path

APP = Path(__file__).resolve().parents[1] / "src/phase2/dashboard/assets/app.js"

HARNESS = r"""
const assert = require("node:assert/strict");
const N = x => +x || 0, fi = String, fm = String, fz = String;
const S = {f: {tool: "apply_edits"}}, errorView = {through: 0};
const nodes = new Map(), on = (e, k, fn) => {e["on" + k] = fn};
const $ = id => {
  if (!nodes.has(id)) nodes.set(id, {firstChild: true, closest() {}, focus() {}, open: true});
  return nodes.get(id);
};
const error = {tool:"batch_search", surface:"cli", errorCode:"usage", tsMs:12,
               errorSummary:"sample | text with `tick`"};
const snap = {filters:{tool:error.tool, model:null}, telemetry:{summary:{recentErrors:[error]}}};
"""


@unittest.skipUnless(shutil.which("node"), "Node is required for dashboard JS tests")
class DashboardIssues(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        app = APP.read_text(encoding="utf-8")
        start = app.index("ISSUE_ORIGIN =")
        end = app.index("updateDot =", start)
        cls.script = HARNESS + "const " + app[start:end].rstrip().removesuffix(",") + ";\n"

    def run_js(self, test):
        result = subprocess.run(
            ["node", "-"], input=self.script + test, capture_output=True, text=True,
            encoding="utf-8", timeout=10, check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_group_samples_are_quoted_and_use_the_rendered_filters(self):
        self.run_js(r"""
const draft = composeIssueDraft({mode:"bundle", snap}, {filters:true});
assert.ok(draft.body.includes("`sample \\| text with 'tick'`"));
assert.match(draft.body, /Active filters\*\*: tool=batch_search\n/);
assert.doesNotMatch(draft.body, /apply_edits|null/);
""")

    def test_health_is_optional_even_without_rows(self):
        self.run_js(r"""
const ctx = {mode:"bundle", snap:{conservation:{ok:false,driftCount:7}, telemetry:{telemetryReadErrors:9}}};
const optional = composeIssueDraft(ctx, {health:true});
assert.match(optional.title, /conservation drift/);
const draft = composeIssueDraft(ctx, {health:false});
assert.doesNotMatch(draft.title + draft.body + decodeURIComponent(draft.searchUrl), /drift|read errors/i);
""")

    def test_edit_warnings(self):
        self.run_js(r"""
for (const text of ["password=example", "api_key: example", "secret = typed",
                    "Authorization: Bearer example", "authorization: basic example", "token='typed'",
                    "password=[REDACTED]real", "Authorization: Bearer [REDACTED]extra"])
  assert.ok(privacyFindings(text).includes("credential"), text);
for (const text of ["//" + "home/example/project", "file://localhost/Users/example/secret.txt",
                    "file://C:/Users/example/secret.txt", "(https://example.org)/home/example/repo",
                    "[https://example.org]/home/example/repo", "{https://example.org}/home/example/repo",
                    "<https://example.org>/home/example/repo",
                    "<file://localhost/Users/example/secret.txt>", "<file://fileserver/share/key.txt>",
                    "<https://example.org>file://localhost/Users/example/secret.txt",
                    ">file://fileserver/share/key.txt",
                    "file://<path>]@localhost/Users/example/secret.txt"])
  assert.ok(privacyFindings(text).includes("absolute path"), text);
for (const text of ["src/data/example", "https://example.org/home/project",
                    "https://home/example/foo", "https://data/v1/items",
                    "https://api.example.org/users/{id}/home/profile",
                    "http://[::1]/home/example/foo", "http://[::1]/data/v1/items",
                    "https://[REDACTED]@example.org/path?ref=/home/example",
                    "file://<path>", "<file://<path>>", "[file://<path>]", "{file://<path>}",
                    "password=[REDACTED]", "password=<redacted>", "api_key: [REDACTED]",
                    "Authorization: Bearer [REDACTED]", "Authorization: Bearer <redacted>",
                    "secret: [REDACTED_PRIVATE_KEY]", "token: [REDACTED_PRIVATE_KEY]",
                    "token count: 3"])
  assert.deepEqual(privacyFindings(text), [], text);
""")

    def test_dragging_out_of_either_dialog_does_not_dismiss_it(self):
        self.run_js(r"""
for (const [id, bindDialog] of [["clear-dialog", bindClearDialog], ["issue-dialog", bindIssueDialog]]) {
  const dlg = $(id);
  dlg.close = () => {dlg.open = false};
  bindDialog();
  dlg.onpointerdown({target:{}});
  dlg.onclick({target:dlg});
  assert.ok(dlg.open);
  dlg.onpointerdown({target:dlg});
  dlg.onclick({target:dlg});
  assert.ok(!dlg.open);
}
""")

    def test_stale_copy_cannot_change_a_different_draft(self):
        self.run_js(r"""
let finish;
Object.defineProperty(globalThis, "navigator", {value: {clipboard: {
  writeText: () => new Promise(resolve => { finish = resolve; })
}}});
$("issue-body").value = "first";
issueState.ctx = {snap};
copyIssueMarkdown();
restoreIssueFocus();
issueState.ctx = {snap};
$("issue-body").value = "second";
finish();
queueMicrotask(() => assert.ok(!$("issue-status").textContent));
""")

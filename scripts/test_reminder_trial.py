"""Tests for reminder_trial.py."""

import contextlib
import io
import json
import tempfile
import unittest
from pathlib import Path

import reminder_trial as trial

FAST = {"name": "call_mcp_tool",
        "args": {"ServerName": "agy-fast_fast", "ToolName": "batch_search"}}
SHELL = {"name": "run_command", "args": {"CommandLine": "rg foo"}}


def turn(*calls, tokens=100):
    return {"type": "PLANNER_RESPONSE", "tool_calls": list(calls), "input_tokens": tokens}


def result(status="DONE"):
    return {"type": "GENERIC", "status": status}


def row(used, tokens=10.0):
    return {"used": used, "tokens_per_tool": tokens}


class OutcomeTest(unittest.TestCase):
    def test_counts_only_the_window(self):
        steps = [turn(SHELL, FAST), result("ERROR"), result(), turn(SHELL), result(),
                 turn(FAST, tokens=9_000), result()]
        got = trial.outcome(steps, 3)
        self.assertEqual((got["used"], got["fast"], got["failed"]), (True, 1, 0))
        self.assertAlmostEqual(got["tokens_per_tool"], 200 / 3)
        self.assertAlmostEqual(got["model_calls_per_tool"], 2 / 3)

    def test_failed_agy_fast_call(self):
        self.assertEqual(trial.outcome([turn(SHELL, FAST), result(), result("INVALID")], 2)["failed"], 1)

    def test_a_short_session_has_no_outcome(self):
        self.assertIsNone(trial.outcome([turn(SHELL)], 2))

    def test_a_batch_that_passes_the_window_is_cut(self):
        steps = [turn(*[SHELL] * 19), *[result()] * 19, turn(SHELL, FAST), result(), result("ERROR")]
        got = trial.outcome(steps, 20)
        self.assertEqual((got["used"], got["fast"], got["failed"]), (False, 0, 0))
        self.assertAlmostEqual(got["tokens_per_tool"], 200 / 21)
        self.assertTrue(trial.outcome(steps, 21)["used"])


class IdentityTest(unittest.TestCase):
    def test_mcp_calls(self):
        def call(name, **args):
            return trial.is_fast({"name": name, "args": args})
        self.assertTrue(call("mcp_tool", mcp_server="fast", tool_name="read_slices"))
        self.assertTrue(call("call_mcp_tool", ServerName='"agy-fast_fast"', ToolName='"batch_search"'))
        self.assertTrue(call("call_mcp_tool", ToolName="mcp_agy-fast_fast_batch_search"))
        self.assertTrue(call("mcp_agy-fast_fast_batch_search"))
        self.assertFalse(call("mcp_agy-fast_fast_other"))
        self.assertFalse(call("call_mcp_tool", ServerName="unrelated-agy-fast-demo", ToolName="batch_search"))
        self.assertFalse(call("call_mcp_tool", ServerName="linear", ToolName="ListIssues"))
        self.assertFalse(call("call_mcp_tool", ToolName="batch_search"))
        self.assertFalse(trial.is_fast({"name": "call_mcp_tool", "args": None}))
        once = json.dumps(FAST["args"])
        for args in (once, json.dumps(once)):
            self.assertTrue(trial.is_fast({**FAST, "args": args}))
        self.assertFalse(trial.is_fast({**FAST, "args": json.dumps(json.dumps(once))}))
        self.assertFalse(trial.is_fast({**FAST, "args": "{broken"}))

    def test_both_argument_fields(self):
        fast, other = FAST["args"], {"ServerName": "linear", "ToolName": "batch_search"}
        qualified = "mcp_agy-fast_fast_batch_search"
        for name, args, arguments, expected in (
            ("call_mcp_tool", None, fast, True),
            ("call_mcp_tool", fast, None, True),
            ("call_mcp_tool", fast, json.dumps(fast), True),
            ("call_mcp_tool", fast, other, False),
            ("call_mcp_tool", fast, "{broken", False),
            (qualified, {"queries": []}, None, True),
            (qualified, None, other, False),
            (qualified, "{broken", None, False),
            (qualified, {"ToolName": "read_slices"}, None, False),
            ("call_mcp_tool", {**fast, "tool_name": "read_slices"}, None, False),
            ("call_mcp_tool", {**fast, "server": None}, None, False),
            ("run_command", None, {"CommandLine": "agy-fast --cli check"}, True),
        ):
            call = {"name": name, "args": args, "arguments": arguments}
            self.assertEqual(trial.is_fast(call), expected, call)

    def test_shell_commands(self):
        for command, expected in {
            "agy-fast-mcp --cli search --text a": True,
            "cd x && A=1 /usr/local/bin/agy-fast --cli outline a.rs | head": True,
            "echo a\nagy-fast --cli check 'x'": True,
            r"C:\Tools\agy-fast-mcp.exe --cli search --text a": True,
            r"& 'C:\My Tools\agy-fast.exe' --cli search --text a": True,
            "env A=1 agy-fast-mcp --cli search --text a": True,
            "/usr/bin/env -i -u HOME -C /tmp agy-fast --cli search": True,
            "env A=1 rg agy-fast --cli": False,
            r'agy-fast --cli search --text "a \"b\""': True,
            "rg -- 'agy-fast.*--cli' docs": False,
            "rg agy-fast --cli": False,
            "echo 'run; agy-fast --cli search'": False,
            "agy-fast-mcp doctor": False,
            "echo 'unclosed": False,
            "agy-fast mcp --cli search --text x": True,
            "agy-fast-mcp mcp --cli search --text x": False,
            "agy-fast --cli": False,
            "agy-fast --cli --help": False,
            "agy-fast --cli unknown": False,
            "agy-fast --cli search --help": False,
            "agy-fast --cli outline -h; agy-fast --cli pack a.rs": True,
            "agy-fast --cli search --text --help": True,
            "agy-fast --cli search --text=x --help": False,
            "agy-fast --cli edit --diff --help": False,
            "agy-fast --cli edit --stdin <<'EOF'\n{\"new\": \"don't\"}\nEOF": True,
            "cat <<EOF | agy-fast --cli edit --stdin\nit's\nEOF": True,
            "cat > run.sh <<-\"END\"\nagy-fast --cli search --text a\n\tEND\necho done": False,
            "cat > a <<EOF\nEOF\nagy-fast --cli check": True,
            "cat > a <<EOF\nx\nEOF\nagy-fast --cli check": True,
            "agy-fast --cli edit --stdin <<< '{}'": True,
            "agy-fast --cli check -- cargo --help": True,
            "agy-fast --cli search --text x | grep -h y": True,
            "agy-fast \\\n  --cli search --text foo": True,
            "agy-fast \\\r\n  --cli search --text foo": True,
            "agy-fast\n--cli search": False,
            "agy-fast \\\\\n--cli search": False,
        }.items():
            call = {"name": "run_command", "args": {"CommandLine": command}}
            self.assertEqual(trial.is_fast(call), expected, command)


class LoadTest(unittest.TestCase):
    def test_reads_after_the_offset_and_counts_skipped_decisions(self):
        with tempfile.TemporaryDirectory() as tmp:
            transcript = Path(tmp, "t.jsonl")
            before = json.dumps(turn(FAST)) + "\n"
            transcript.write_text(before + json.dumps(turn(SHELL)) + "\n", encoding="utf-8")
            base = {"conversationId": "c", "transcriptPath": str(transcript), "hookUs": 5}
            rows = [{**base, "arm": "sent", "offset": len(before)},
                    {**base, "arm": "withheld", "offset": transcript.stat().st_size},
                    {**base, "arm": "withheld", "offset": 0, "transcriptPath": str(Path(tmp, "no"))}]
            log = Path(tmp, "log.jsonl")
            log.write_text("".join(json.dumps(r) + "\n" for r in rows), encoding="utf-8")
            done, skipped = trial.load(log, 1)
            self.assertEqual([r["used"] for r in done["sent"]], [False])
            self.assertEqual((done["withheld"], skipped), ([], {"sent": 0, "withheld": 2}))
            self.assertIn("Not enough data", trial.report(done, skipped, 1))


    def test_skips_a_replaced_transcript(self):
        # `anchor.rs` tests the same value, so that both keep the same function.
        self.assertEqual(trial.fnv1a64(b"a"), "af63dc4c8601ec8c")
        with tempfile.TemporaryDirectory() as tmp:
            transcript, log = Path(tmp, "t.jsonl"), Path(tmp, "log.jsonl")
            before = (json.dumps(turn(SHELL)) + "\n").encode() * 3
            after = (json.dumps(turn(FAST)) + "\n").encode()
            row = {"arm": "sent", "transcriptPath": str(transcript), "offset": len(before),
                   "headHash": trial.fnv1a64(before[:64]), "tailHash": trial.fnv1a64(before[-64:])}
            log.write_text(json.dumps(row) + "\n", encoding="utf-8")
            for content, finished in (
                (before + after, 1),
                (b"x" + before[1:] + after, 0),
                (before[:-2] + b" \n" + after, 0),
                (before[:-9], 0),
            ):
                transcript.write_bytes(content)
                done, skipped = trial.load(log, 1)
                self.assertEqual((len(done["sent"]), skipped["sent"]), (finished, 1 - finished))
            self.assertNotIn("fingerprint", trial.report(done, skipped, 1))
            del row["headHash"], row["tailHash"]
            log.write_text(json.dumps(row) + "\n", encoding="utf-8")
            transcript.write_bytes(before + after)
            self.assertIn("1 decisions of an earlier", trial.report(*trial.load(log, 1), 1))


    def test_a_damaged_offset_does_not_stop_the_report(self):
        with tempfile.TemporaryDirectory() as tmp:
            transcript, log = Path(tmp, "t.jsonl"), Path(tmp, "log.jsonl")
            transcript.write_text(json.dumps(turn(FAST)) + "\n", encoding="utf-8")
            base = {"arm": "sent", "transcriptPath": str(transcript)}
            log.write_text("".join(json.dumps({**base, "offset": offset}) + "\n"
                                   for offset in ("3", 1.5, True, -1, None, 0)), encoding="utf-8")
            with contextlib.redirect_stderr(io.StringIO()) as warnings:
                done, skipped = trial.load(log, 1)
            self.assertEqual((len(done["sent"]), skipped["sent"]), (1, 1))
            self.assertEqual(warnings.getvalue().count("unreadable"), 4)


class VerdictTest(unittest.TestCase):
    def test_needs_enough_decisions(self):
        self.assertIn("Not enough", trial.verdict([row(True)] * 34, [row(False)] * 50))

    def test_ships_only_a_clear_rise_without_more_tokens(self):
        low = [row(i < 4) for i in range(40)]
        self.assertIn("Ship", trial.verdict([row(i < 20) for i in range(40)], low))
        self.assertIn("did not", trial.verdict([row(i < 6) for i in range(40)], low))
        self.assertIn("did not", trial.verdict(low, [row(i < 20) for i in range(40)]))
        costly = [row(i < 20, 50.0 + i) for i in range(40)]
        self.assertIn("tokens per tool", trial.verdict(costly, low))
        self.assertIn("Drop", trial.verdict(costly, low))


if __name__ == "__main__":
    unittest.main()

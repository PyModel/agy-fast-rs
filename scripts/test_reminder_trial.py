"""Tests for reminder_trial.py."""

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

    def test_other_mcp_servers_are_not_agy_fast(self):
        linear = {"name": "call_mcp_tool", "args": {"ServerName": "linear"}}
        cli = {"name": "run_command", "args": {"CommandLine": "agy-fast-mcp --cli search --text a"}}
        doctor = {"name": "run_command", "args": {"CommandLine": "agy-fast-mcp doctor"}}
        self.assertEqual([trial.is_fast(c) for c in (linear, cli, doctor, SHELL)],
                         [False, True, False, False])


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

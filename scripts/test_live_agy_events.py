"""Offline tests for the tool-call reader of evals/run_live_agy_eval.sh."""

import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "evals"))
import agy_events  # noqa: E402


def step(index, name, parameters, state="DONE"):
    return json.dumps(
        {
            "event": "step_update",
            "step_update": {
                "conversation_id": "c1",
                "step_index": index,
                "state": state,
                "step_type": "tool",
                "tool_name": name,
                "tool_info": {"name": name, "parameters": parameters},
            },
        }
    )


class ToolCallsTest(unittest.TestCase):
    def test_agy_1_6_step_updates_count_each_call_once(self):
        stream = "\n".join(
            [
                json.dumps({"event": "init", "init": {"tools": ["read_file", "run_command"]}}),
                step(3, "read_file", {"Path": "/w/config.yaml"}, "ACTIVE"),
                step(3, "read_file", {"Path": "/w/config.yaml"}),
                step(5, "call_mcp_tool", {"ServerName": "agy-fast_fast", "ToolName": "batch_search"}),
                step(7, "call_mcp_tool", json.dumps({"ToolName": '"apply_edits"'})),
            ]
        )
        self.assertEqual(
            agy_events.tool_calls(stream), ["read_file", "batch_search", "apply_edits"]
        )
        self.assertTrue(agy_events.has_agent_events(stream))

    def test_cli_fallback_counts_as_the_tool_that_it_runs(self):
        commands = {
            'agy-fast-mcp --cli check "echo a" "echo b"': "run_checks",
            "/opt/bin/agy-fast-mcp --cli search --text x": "batch_search",
            "agy-fast-mcp --cli run_checks --json '{}'": "run_checks",
            "git status --short": "run_command",
        }
        for command, tool in commands.items():
            stream = step(1, "run_command", {"CommandLine": command})
            self.assertEqual(agy_events.tool_calls(stream), [tool], command)

    def test_agy_1_5_records_still_parse(self):
        records = [
            {"type": "tool_use", "name": "mcp_agy-fast_fast_run_checks", "input": {}},
            {"toolCall": {"name": "read_file", "args": {}}},
        ]
        expected = ["run_checks", "read_file"]
        self.assertEqual(agy_events.tool_calls(json.dumps(records)), expected)
        ndjson = "\n".join(map(json.dumps, records))
        self.assertEqual(agy_events.tool_calls(ndjson), expected)

    def test_unknown_output_is_not_mistaken_for_a_run_without_tools(self):
        self.assertFalse(agy_events.has_agent_events('{"event":"something_new"}'))


if __name__ == "__main__":
    unittest.main()

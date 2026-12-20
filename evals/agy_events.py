"""Reads the tool calls of an agent run from `agy -p` output.

Supports `--output-format json` and `stream-json`, and both stream layouts: the `tool_use` records
of agy 1.5 and the `step_update` events of agy 1.6. A shell command that runs `agy-fast-mcp --cli`
counts as the agy-fast tool that it runs, because agy 1.6 can withhold MCP tools from the model.
"""

from __future__ import annotations

import json
import re
from typing import Any

TOOL_PREFIXES = ("mcp_agy-fast_fast_", "agy-fast_fast/", "agy-fast_fast:", "default_api:")
CLI_TOOL_RE = re.compile(r"agy-fast(?:-mcp)?[\"']?\s+--cli\s+([a-z_]+)")
CLI_TOOLS = {
    "search": "batch_search",
    "edit": "apply_edits",
    "outline": "quick_outline",
    "slice": "read_slices",
    "check": "run_checks",
}


def _decoded(value: Any) -> Any:
    """Some agy versions send nested arguments as JSON text."""
    if isinstance(value, str):
        try:
            return json.loads(value)
        except json.JSONDecodeError:
            return value
    return value


def normalize_tool_name(raw_name: str, args: Any) -> str:
    name = raw_name.strip()
    args = _decoded(args)
    if isinstance(args, dict):
        if name == "call_mcp_tool":
            nested = _decoded(args.get("ToolName") or args.get("tool_name") or args.get("toolName"))
            if isinstance(nested, str) and nested.strip():
                name = nested.strip()
        elif name == "run_command":
            command = _decoded(args.get("CommandLine") or args.get("command") or "")
            found = CLI_TOOL_RE.search(command) if isinstance(command, str) else None
            if found:
                return CLI_TOOLS.get(found.group(1), found.group(1))
    for prefix in TOOL_PREFIXES:
        name = name.removeprefix(prefix)
    return name


def _collect(obj: Any, calls: list[str], seen_steps: set[tuple[Any, Any]]) -> None:
    if isinstance(obj, list):
        for item in obj:
            _collect(item, calls, seen_steps)
        return
    if not isinstance(obj, dict):
        return

    step = obj.get("step_update")
    if isinstance(step, dict):
        info = step.get("tool_info") or {}
        name = info.get("name") or step.get("tool_name")
        key = (step.get("conversation_id"), step.get("step_index"))
        # One call sends an event for each state change.
        if step.get("step_type") == "tool" and isinstance(name, str) and key not in seen_steps:
            seen_steps.add(key)
            calls.append(normalize_tool_name(name, info.get("parameters")))
        return

    if obj.get("type") in ("tool_use", "tool_call", "function_call"):
        name = obj.get("name") or obj.get("tool") or obj.get("toolName")
        if isinstance(name, str) and name.strip():
            args = obj.get("input") or obj.get("arguments") or obj.get("args")
            calls.append(normalize_tool_name(name, args))
            return

    for key in ("toolCall", "tool_call", "functionCall", "function_call"):
        nested = obj.get(key)
        if isinstance(nested, dict):
            name = nested.get("name") or nested.get("tool") or nested.get("toolName")
            if isinstance(name, str) and name.strip():
                args = nested.get("args") or nested.get("arguments") or nested.get("input")
                calls.append(normalize_tool_name(name, args))

    for value in obj.values():
        if isinstance(value, (dict, list)):
            _collect(value, calls, seen_steps)


def tool_calls(stdout: str) -> list[str]:
    """The agy-fast or built-in tool name of each call, in order."""
    calls: list[str] = []
    seen_steps: set[tuple[Any, Any]] = set()
    text = stdout.strip()
    if not text:
        return calls
    try:
        _collect(json.loads(text), calls, seen_steps)
        return calls
    except json.JSONDecodeError:
        pass
    for line in text.splitlines():
        try:
            _collect(json.loads(line), calls, seen_steps)
        except json.JSONDecodeError:
            continue
    return calls


def has_agent_events(stdout: str) -> bool:
    """False when the output holds no record that this module knows, so a run proves nothing."""
    return any(
        marker in stdout
        for marker in ('"step_update"', '"tool_use"', '"tool_call"', '"toolCall"', '"function')
    )

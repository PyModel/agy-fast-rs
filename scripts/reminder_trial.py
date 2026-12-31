#!/usr/bin/env python3
"""Compare sent and withheld reminders of a trial build.

A trial build withholds a random half of the reminders that a compaction allows and logs every
decision. This script reads the log and the transcripts, and compares what the model did in the
next tool calls. It changes nothing.

Run a trial:
  1. AGY_FAST_REMINDER_TRIAL=1 cargo build --release --locked --bin agy-fast-mcp
  2. agy-fast config --auto-update off     (an update would replace the trial build)
  3. Install that binary, and work as usual.
  4. python3 scripts/reminder_trial.py
"""

import argparse
import json
import random
import re
import shlex
import statistics
import sys
from pathlib import Path, PurePath

ARMS = ("sent", "withheld")
FAST_TOOLS = ("batch_search", "apply_edits", "read_slices", "quick_outline", "run_checks")
FAST_SERVERS = ("fast", "agy-fast_fast", "agy-fast")
FAST_PROGRAMS = ("agy-fast", "agy-fast-mcp", "agy-fast.exe", "agy-fast-mcp.exe")
CLI_TOOLS = ("search", "batch_search", "outline", "quick_outline", "slice", "slices", "read_slices",
             "pack", "edit", "apply_edits", "check", "checks", "run_checks")
# Options whose value can be the text `--help`.
CLI_TEXT_OPTIONS = ("--text", "--regex", "--symbol", "--related", "--bm25", "--glob", "--fuzzy",
                    "--git", "--pattern", "--query", "--old", "--new")
FINGERPRINT_BYTES = 64
# `<<EOF` up to its last line. Group 3 is the rest of the first line, which is still a command.
HEREDOC = re.compile(r"""(?<!<)<<-?[ \t]*(['"]?)(\w+)\1([^\n]*)\n(?:.*?\n)??[ \t]*\2[ \t]*\r?(?=\n|$)""", re.S)
ENV_OPTIONS_WITH_VALUE = ("-u", "--unset", "-C", "--chdir")
SERVER_KEYS = ("ServerName", "serverName", "server_name", "server", "mcpServer", "mcp_server")
TOOL_KEYS = ("ToolName", "toolName", "tool_name", "name")
FAILED = ("ERROR", "INVALID")
# Finds a rise from 10% to 37% with a power of 80% at a two-sided level of 5%.
MIN_PER_ARM = 35
SHUFFLES = 10_000


def decode_map(value):
    """The argument map, which a transcript can hold as JSON inside a string, up to two times."""
    for _ in range(2):
        if isinstance(value, str):
            try:
                value = json.loads(value)
            except ValueError:
                return None
    return value if isinstance(value, dict) else None


def identifier(value):
    """A field that a transcript can hold as a JSON string inside a string."""
    if isinstance(value, str) and value.lstrip().startswith('"'):
        try:
            value = json.loads(value)
        except ValueError:
            return None
    return value if isinstance(value, str) else None


def is_separator(word):
    return bool(word) and set(word) <= set("();<>|&")


def runs_tool(program, words):
    """Whether these words after the program run a tool, and do not only print help."""
    if program.startswith("agy-fast") and "mcp" not in program and words[:1] == ["mcp"]:
        words = words[1:]
    if words[:1] != ["--cli"] or len(words) < 2 or words[1].lower() not in CLI_TOOLS:
        return False
    previous = ""
    for word in words[2:]:
        if word == "--" or is_separator(word):
            break
        if word in ("-h", "--help") and previous not in CLI_TEXT_OPTIONS:
            return False
        previous = word
    return True


def runs_fast_cli(command):
    """Whether the shell runs a tool with `agy-fast --cli`, and does not only mention it."""
    command = HEREDOC.sub(r"\3", command)
    # An unescaped backslash at the end of a line continues it.
    command = re.sub(r"(?<!\\)((?:\\\\)*)\\\r?\n", r"\1", command)
    # A backslash before a letter is a Windows path. The lexer would drop it.
    command = re.sub(r"\\(?=\w)", "/", command.replace("\n", " ; "))
    lexer = shlex.shlex(command, posix=True, punctuation_chars=True)
    lexer.whitespace_split = True
    lexer.commenters = ""
    try:
        words = list(lexer)
    except ValueError:
        return False
    at_command, in_env, previous = True, False, ""
    for index, word in enumerate(words):
        name = PurePath(word).name
        if is_separator(word):
            at_command, in_env = not set(word) & set("<>"), False
        elif not at_command or re.match(r"[A-Za-z_]\w*=", word):
            pass
        elif in_env and (word.startswith("-") or previous in ENV_OPTIONS_WITH_VALUE):
            pass
        elif name == "env":
            in_env = True
        elif name in FAST_PROGRAMS and runs_tool(name, words[index + 1:]):
            return True
        else:
            at_command = False
        previous = word
    return False


def is_fast(call):
    """The same identities as `parse_call` and `resolve_tool` in `src/utils/mcp_identity.rs`."""
    name = call.get("name") or ""
    given = [call[key] for key in ("args", "arguments") if call.get(key) is not None]
    if name == "run_command":
        args = decode_map(given[0]) if given else None
        commands = [identifier((args or {}).get(key)) for key in ("CommandLine", "commandLine")]
        return any(runs_fast_cli(command) for command in commands if command)
    tool, identified = bare_tool(name)
    is_wrapper = name in ("call_mcp_tool", "mcp_tool")
    if not (is_wrapper or identified):
        return False
    maps = [decode_map(value) for value in given]
    if None in maps or any(other != maps[0] for other in maps):
        return False
    args = maps[0] if maps else {}
    servers = [identifier(args[key]) for key in SERVER_KEYS if key in args]
    named = [bare_tool(identifier(args[key])) for key in TOOL_KEYS if key in args]
    tools = {tool for tool, _ in named} | (set() if is_wrapper else {tool})
    identified = identified or bool(servers) or any(qualified for _, qualified in named)
    return (identified and all(server in FAST_SERVERS for server in servers)
            and len(tools) == 1 and tools <= set(FAST_TOOLS))


def bare_tool(name):
    """The tool without the plugin prefix, and whether it had one."""
    for prefix in ("mcp_agy-fast_fast_", "mcp_agy-fast_"):
        if isinstance(name, str) and name.startswith(prefix):
            return name[len(prefix):], True
    return name, False


def tokens_of(step):
    keys = ("input_tokens", "cache_read_tokens", "output_tokens")
    return sum(int(step.get(key) or 0) for key in keys)


def outcome(steps, window):
    """What the first `window` tool calls did, or None when the session made fewer.

    Tool results have no call ids, but they follow the calls of their turn in order. The last turn
    can pass the window: its later calls do not count as use, but the ratios divide the whole cost
    of a turn by all of its calls.
    """
    calls = model_calls = tokens = fast = failed = 0
    pending = []
    for step in steps:
        kind = step.get("type")
        if kind == "PLANNER_RESPONSE":
            if calls >= window:
                break
            model_calls += 1
            tokens += tokens_of(step)
            batch = step.get("tool_calls") or []
            pending = [is_fast(call) for call in batch[:window - calls]]
            calls += len(batch)
            fast += sum(pending)
        elif kind in ("GENERIC", "ERROR_MESSAGE") and pending:
            failed += pending.pop(0) and step.get("status") in FAILED
    if calls < window:
        return None
    return {
        "used": fast > 0,
        "fast": fast,
        "failed": failed,
        "model_calls_per_tool": model_calls / calls,
        "tokens_per_tool": tokens / calls,
    }


def fnv1a64(data):
    value = 0xCBF29CE484222325
    for byte in data:
        value = (value ^ byte) * 0x100000001B3 % 2**64
    return f"{value:016x}"


def is_same_transcript(transcript, row):
    """Whether the bytes around the saved offset are those of the decision (see `anchor.rs`)."""
    size = min(row["offset"], FINGERPRINT_BYTES)
    transcript.seek(0)
    head = transcript.read(size)
    transcript.seek(row["offset"] - size)
    tail = transcript.read(size)
    return (len(tail) == size
            and [fnv1a64(head), fnv1a64(tail)] == [row.get("headHash"), row.get("tailHash")])


def has_fingerprint(row):
    return "headHash" in row or "tailHash" in row


def read_steps(row):
    with open(row["transcriptPath"], "rb") as transcript:
        if has_fingerprint(row) and not is_same_transcript(transcript, row):
            return
        transcript.seek(row["offset"])
        for line in transcript:
            try:
                step = json.loads(line)
            except ValueError:
                continue
            if isinstance(step, dict):
                yield step


def load(log, window):
    """The finished decisions per arm, and how many had no usable transcript or were too short."""
    done = {arm: [] for arm in ARMS}
    skipped = {arm: 0 for arm in ARMS}
    for line in Path(log).read_text(encoding="utf-8").splitlines():
        try:
            row = json.loads(line)
            arm = row["arm"]
            if arm not in ARMS:
                continue
            if type(row.get("offset")) not in (int, type(None)) or (row.get("offset") or 0) < 0:
                raise ValueError("offset")
        except (ValueError, KeyError, TypeError):
            print("warning: skipped an unreadable log line", file=sys.stderr)
            continue
        result = None
        if row.get("transcriptPath") and row.get("offset") is not None:
            try:
                result = outcome(read_steps(row), window)
            except OSError:
                pass
        if result is None:
            skipped[arm] += 1
        else:
            done[arm].append({**result, "hook_us": row.get("hookUs") or 0,
                              "session": row.get("conversationId"),
                              "unverified": not has_fingerprint(row)})
    return done, skipped


def mean(rows, key):
    return statistics.fmean(row[key] for row in rows)


def p_value(sent, withheld, key, shuffles=SHUFFLES):
    """Two-sided permutation test. The arms were random per decision, so shuffling them is valid."""
    if not sent or not withheld:
        return None
    values = [float(row[key]) for row in sent + withheld]
    total, size = sum(values), len(sent)
    rest = len(values) - size

    def gap(part):
        return abs(part / size - (total - part) / rest)

    seen = gap(sum(values[:size])) - 1e-12
    rng = random.Random(0)
    hits = sum(gap(sum(rng.sample(values, size))) >= seen for _ in range(shuffles))
    return (hits + 1) / (shuffles + 1)


def verdict(sent, withheld):
    if min(len(sent), len(withheld)) < MIN_PER_ARM:
        return f"Not enough data: the comparison needs {MIN_PER_ARM} finished decisions per group."
    more_use = mean(sent, "used") > mean(withheld, "used")
    if not more_use or p_value(sent, withheld, "used") >= 0.05:
        return "Drop it: reminders did not clearly raise agy-fast use."
    more_tokens = mean(sent, "tokens_per_tool") > mean(withheld, "tokens_per_tool")
    if more_tokens and p_value(sent, withheld, "tokens_per_tool") < 0.05:
        return "Drop it: use rose, but so did the tokens per tool call."
    return "Ship it: use rose, and the tokens per tool call did not clearly rise."


def report(done, skipped, window):
    lines = [f"Next {window} tool calls after each decision", ""]
    for arm in ARMS:
        rows = done[arm]
        lines.append(f"{arm}: {len(rows)} finished in {len({r['session'] for r in rows})} "
                     f"sessions, {skipped[arm]} without a usable transcript or enough later calls")
        if rows:
            lines += [
                f"  used agy-fast        {mean(rows, 'used'):.0%}",
                f"  agy-fast calls       {sum(r['fast'] for r in rows)}, "
                f"{sum(r['failed'] for r in rows)} failed",
                f"  model calls per tool {mean(rows, 'model_calls_per_tool'):.2f}",
                f"  tokens per tool      {mean(rows, 'tokens_per_tool'):,.0f}",
                f"  median hook time     {statistics.median(r['hook_us'] for r in rows) / 1000:.1f} ms",
            ]
    sent, withheld = done["sent"], done["withheld"]
    if sent and withheld:
        lines += ["", f"p (use): {p_value(sent, withheld, 'used'):.3f}   "
                      f"p (tokens): {p_value(sent, withheld, 'tokens_per_tool'):.3f}"]
    unverified = sum(row["unverified"] for row in sent + withheld)
    if unverified:
        lines += ["", f"{unverified} decisions of an earlier trial build have no transcript "
                      "fingerprint, so a replaced transcript would go unnoticed."]
    return "\n".join([*lines, "", verdict(sent, withheld)])


def main():
    default_log = Path.home() / ".gemini/cache/agy-fast/reminder-trial.jsonl"
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--log", type=Path, default=default_log)
    parser.add_argument("--window", type=int, default=20, help="tool calls to compare (default 20)")
    args = parser.parse_args()
    if args.window < 1:
        parser.error("--window must be at least 1")
    if not args.log.is_file():
        sys.exit(f"error: no trial log at {args.log}")
    print(report(*load(args.log, args.window), args.window))


if __name__ == "__main__":
    main()

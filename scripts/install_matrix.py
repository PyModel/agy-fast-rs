#!/usr/bin/env python3
"""Install lifecycle matrix for agy-fast (stdlib only, Linux / macOS / Windows).

Each cell installs the plugin with one documented method into a new, empty home directory,
then uses it the way an Antigravity host does. The "host view" is independent of doctor: it
starts the server from the installed mcp_config.json and runs the installed hook commands with
the small environment that a GUI launch gives. A cell passes only when the host view works and
doctor agrees with it.

    python3 scripts/install_matrix.py --bin target/release/agy-fast-mcp --target-label local

The --report form joins the results of all targets into one table and sets the exit code.

Every child process gets a scratch HOME / USERPROFILE, so the real profile is never touched.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import queue
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import traceback
import zipfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
WINDOWS = os.name == "nt"
EXE = "agy-fast-mcp.exe" if WINDOWS else "agy-fast-mcp"
TOOLS = {"batch_search", "apply_edits", "read_slices", "quick_outline", "run_checks"}
READONLY_TOOLS = {"batch_search", "read_slices", "quick_outline"}
BUNDLE = ["plugin.json", "mcp_config.json", "hooks.json", "rules/AGENTS.md", "assets/logo.svg"]
STEP_TIMEOUT = 180


class CellError(AssertionError):
    """A broken promise to the user, with the evidence in the message."""


class NotRun(Exception):
    """An outside limit stopped the cell, so it proves nothing. It never counts as a pass."""


def need(condition: object, message: str) -> None:
    if not condition:
        raise CellError(message)


class Home:
    """A scratch home directory and the environment that points every child at it."""

    def __init__(self, root: pathlib.Path, name: str = "home"):
        self.dir = root / name
        self.dir.mkdir(parents=True)
        self.tmp = root / "tmp"
        self.tmp.mkdir(exist_ok=True)
        self.workspace = root / "work space"
        self.workspace.mkdir()
        (self.workspace / "demo.rs").write_text("pub fn needle_fn() -> u32 {\n    1\n}\n", encoding="utf-8")

    @property
    def gemini(self) -> pathlib.Path:
        return self.dir / ".gemini"

    @property
    def plugin(self) -> pathlib.Path:
        return self.gemini / "config" / "plugins" / "agy-fast"

    @property
    def shim_dir(self) -> pathlib.Path:
        if WINDOWS:
            return self.dir / "AppData" / "Local" / "Programs" / "agy-fast" / "bin"
        return self.dir / ".local" / "bin"

    def env(self, **extra: str) -> dict[str, str]:
        if WINDOWS:
            keep = {k: v for k, v in os.environ.items() if not k.upper().startswith(("AGY_", "GEMINI_", "PLUGIN_", "GH_", "GITHUB_", "ACTIONS_"))}
            local = self.dir / "AppData" / "Local"
            local.mkdir(parents=True, exist_ok=True)
            keep.update(HOME=str(self.dir), USERPROFILE=str(self.dir), LOCALAPPDATA=str(local),
                        APPDATA=str(self.dir / "AppData" / "Roaming"), TEMP=str(self.tmp), TMP=str(self.tmp))
            keep.update(extra)
            return keep
        base = {"HOME": str(self.dir), "USERPROFILE": str(self.dir), "TMPDIR": str(self.tmp),
                "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "LANG": "C.UTF-8"}
        base.update(extra)
        return base

    def run(self, argv: list, check: bool = True, stdin: str | None = None, cwd: pathlib.Path | None = None,
            env: dict[str, str] | None = None, timeout: float = STEP_TIMEOUT) -> subprocess.CompletedProcess:
        argv = [str(a) for a in argv]
        done = subprocess.run(argv, input=stdin, capture_output=True, text=True, encoding="utf-8", errors="replace",
                              env=env or self.env(), cwd=str(cwd or self.workspace), timeout=timeout)
        if check:
            need(done.returncode == 0, f"exit {done.returncode}: {' '.join(argv)[-300:]}\n{done.stdout[-1500:]}\n{done.stderr[-1500:]}")
        return done


class McpClient:
    """The smallest useful MCP stdio client; every reply has a deadline."""

    def __init__(self, argv: list[str], env: dict[str, str], cwd: pathlib.Path):
        self.proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                     env=env, cwd=str(cwd), text=True, encoding="utf-8", errors="replace")
        self.lines: queue.Queue[str | None] = queue.Queue()
        self.errors: list[str] = []
        threading.Thread(target=self._pump, daemon=True).start()
        threading.Thread(target=lambda: self.errors.extend(self.proc.stderr), daemon=True).start()
        self.next_id = 0

    def _pump(self) -> None:
        for line in self.proc.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def request(self, method: str, params: dict, timeout: float = 60) -> dict:
        self.next_id += 1
        try:
            self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params}) + "\n")
            self.proc.stdin.flush()
            deadline = time.monotonic() + timeout
            while True:
                line = self.lines.get(timeout=max(0.1, deadline - time.monotonic()))
                need(line is not None, f"server closed stdout during {method}: {''.join(self.errors)[-500:]}")
                reply = json.loads(line)
                if reply.get("id") == self.next_id:
                    need("error" not in reply, f"{method} failed: {reply.get('error')}")
                    return reply["result"]
        except (queue.Empty, OSError) as err:
            raise CellError(f"no reply to {method}: {err!r} {''.join(self.errors)[-500:]}") from err

    def notify(self, method: str) -> None:
        self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": method}) + "\n")
        self.proc.stdin.flush()

    def tool(self, name: str, arguments: dict) -> str:
        result = self.request("tools/call", {"name": name, "arguments": arguments})
        text = "\n".join(c.get("text", "") for c in result.get("content", []))
        need(not result.get("isError"), f"{name} returned an error: {text[:600]}")
        return text

    def close(self) -> None:
        self.proc.stdin.close()
        try:
            self.proc.wait(20)
        except subprocess.TimeoutExpired as err:
            self.proc.kill()
            raise CellError("server did not stop after its input closed") from err


def read_json(path: pathlib.Path) -> dict:
    try:
        return json.loads(path.read_text(encoding="utf-8-sig"))  # agy accepts a byte order mark
    except (OSError, ValueError) as err:
        raise CellError(f"{path.name} is unusable: {err}") from err


def host_view(home: Home, plugin: pathlib.Path | None = None, tools: set[str] = TOOLS) -> None:
    """Uses the installed plugin as a host does; raises CellError on the first broken promise."""
    plugin = plugin or home.plugin
    need(read_json(plugin / "plugin.json").get("name") == "agy-fast", "plugin.json has no agy-fast name")
    server = read_json(plugin / "mcp_config.json").get("mcpServers", {}).get("fast")
    need(isinstance(server, dict) and server.get("command"), "mcp_config.json declares no server")
    demo = home.workspace / "demo.rs"
    demo.write_text("pub fn needle_fn() -> u32 {\n    1\n}\n", encoding="utf-8")
    cwd = str(home.workspace)
    try:
        client = McpClient([server["command"], *server.get("args", [])], {**home.env(), **server.get("env", {})}, home.workspace)
    except OSError as err:
        raise CellError(f"host cannot start the server: {err}") from err
    try:
        client.request("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "matrix", "version": "0"}})
        client.notify("notifications/initialized")
        listed = {t["name"] for t in client.request("tools/list", {})["tools"]}
        need(listed == tools, f"tools/list gave {sorted(listed)}, expected {sorted(tools)}")
        found = client.tool("batch_search", {"cwd": cwd, "queries": [{"type": "text", "pattern": "needle_fn"}]})
        need("demo.rs" in found, f"batch_search missed demo.rs: {found[:300]}")
        need("needle_fn" in client.tool("quick_outline", {"cwd": cwd, "paths": ["demo.rs"]}), "quick_outline missed the function")
        need("needle_fn" in client.tool("read_slices", {"cwd": cwd, "slices": [{"path": "demo.rs", "ranges": [[1, 3]]}]}), "read_slices missed line 1")
        if "apply_edits" in tools:
            client.tool("apply_edits", {"cwd": cwd, "edits": [{"path": "demo.rs", "hunks": [{"target": "    1\n", "replacement": "    2\n"}]}]})
            need("    2\n" in demo.read_text(encoding="utf-8"), "apply_edits did not change the file on disk")
        if "run_checks" in tools:
            said = client.tool("run_checks", {"cwd": cwd, "commands": [{"command": "echo matrix-ok> made.txt"}, {"command": "echo matrix-ok"}]})
            made = pathlib.Path(cwd) / "made.txt"
            need(made.is_file() and "matrix-ok" in made.read_text(encoding="utf-8"), f"run_checks did not run the command: {said[:300]}")
            made.unlink()
            need("2/2 passed" in said and "`): matrix-ok" in said, f"run_checks lost the result: {said[:300]}")
    finally:
        client.close()
    hooks = read_json(plugin / "hooks.json")
    payload = json.dumps({"workspacePaths": [cwd], "conversationId": "matrix"})
    count = 0
    for name, group in hooks.items():
        for event, entries in group.items():
            for hook in (h for entry in entries for h in entry.get("hooks", [entry])):
                argv = hook["command"] if WINDOWS else ["/bin/sh", "-c", hook["command"]]
                # agy 1.6.1 starts hooks in the plugin directory and names it in PLUGIN_ROOT.
                done = subprocess.run(argv, input=payload, capture_output=True, text=True, encoding="utf-8", errors="replace",
                                      env=home.env(PLUGIN_ROOT=str(plugin)), cwd=str(plugin), timeout=60, shell=WINDOWS)
                need(done.returncode == 0, f"hook {name}/{event} exit {done.returncode}: {done.stderr[-400:]}")
                try:
                    reply = json.loads(done.stdout)
                except ValueError as err:
                    raise CellError(f"hook {name}/{event} printed no JSON: {done.stdout[:200]!r}") from err
                if event == "SessionStart":
                    need(reply, "SessionStart hook gave no context")
                count += 1
    need(count >= 3, f"only {count} hooks are installed")


def doctor(home: Home, binary: pathlib.Path, *flags: str, cwd: pathlib.Path | None = None) -> dict:
    done = home.run([binary, "doctor", "--json", *flags], check=False, cwd=cwd)
    try:
        report = json.loads(done.stdout)
    except ValueError as err:
        raise CellError(f"doctor printed no JSON (exit {done.returncode}): {done.stdout[:300]} {done.stderr[-600:]}") from err
    need((done.returncode == 0) == bool(report.get("ok")), f"doctor exit {done.returncode} disagrees with ok={report.get('ok')}")
    return report


def digest(path: pathlib.Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def tree(root: pathlib.Path) -> dict[str, str]:
    """Relative path -> content digest for every file and link below root."""
    out = {}
    for base, dirs, files in os.walk(root):
        for name in files + [d for d in dirs if (pathlib.Path(base) / d).is_symlink()]:
            path = pathlib.Path(base) / name
            rel = path.relative_to(root).as_posix()
            out[rel] = "link:" + os.readlink(path) if path.is_symlink() else digest(path)
    return out


def pack(binary: pathlib.Path, out: pathlib.Path, triple: str) -> tuple[pathlib.Path, pathlib.Path]:
    """Builds an archive with the layout of a release asset, and its checksum file."""
    top = f"agy-fast-rs-{triple}"
    archive = out / f"{top}{'.zip' if WINDOWS else '.tar.gz'}"
    members = [(binary, EXE), *((ROOT / rel, rel) for rel in BUNDLE)]
    if WINDOWS:
        with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as z:
            for src, rel in members:
                z.write(src, rel)
    else:
        with tarfile.open(archive, "w:gz") as t:
            for src, rel in members:
                t.add(src, f"{top}/{rel}")
    checksum = out / f"{archive.name}.sha256"
    checksum.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()} *{archive.name}\n", encoding="ascii")
    return archive, checksum


class Matrix:
    def __init__(self, args: argparse.Namespace, work: pathlib.Path):
        self.args = args
        self.work = work
        given = pathlib.Path(args.bin)
        self.binary = (given.with_suffix(".exe") if WINDOWS else given).resolve()
        self.archive, self.checksum = pack(self.binary, work, args.target_label)
        self.shells = [s for s in ("powershell", "pwsh") if shutil.which(s)] if WINDOWS else ["bash"]
        self.published: dict[str, str] = {}
        self.results: list[dict] = []

    # --- install methods -------------------------------------------------------------------

    def script(self, home: Home, shell: str, *flags: str, piped: bool = False, check: bool = True, **env: str) -> subprocess.CompletedProcess:
        if WINDOWS:
            names = {"--archive": "-Archive", "--checksum": "-Checksum", "--bin": "-Bin", "--version": "-Version", "--uninstall": "-Uninstall",
                     "--profile": "-ToolProfile", "--rules-profile": "-RulesProfile", "--tool-loading": "-ToolLoading",
                     "--target": "-Target", "--dry-run": "-DryRun"}
            argv = [shell, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", ROOT / "scripts" / "install.ps1", *(names.get(f, f) for f in flags)]
            return home.run(argv, env=home.env(**env), check=check, timeout=600)
        path = ROOT / "scripts" / "install.sh"
        if piped:  # the documented "curl ... | bash -s --" form
            return home.run([shell, "-s", "--", *flags], stdin=path.read_text(encoding="utf-8"), env=home.env(**env), check=check, timeout=600)
        return home.run([shell, path, *flags], env=home.env(**env), check=check, timeout=600)

    def lifecycle(self, home: Home, install, uninstall=None, tools: set[str] = TOOLS, prefs: dict | None = None) -> None:
        """install -> use -> doctor -> reinstall keeps user files -> uninstall leaves nothing."""
        other = home.gemini / "config" / "plugins" / "someone-else"
        other.mkdir(parents=True)
        (other / "plugin.json").write_text('{"name":"someone-else"}', encoding="utf-8")
        (home.gemini / "config" / "config.json").write_text('{"keep":"me"}', encoding="utf-8")
        before = tree(home.dir)
        install()
        host_view(home, tools=tools)
        live = home.plugin / "bin" / EXE
        report = doctor(home, live)
        need(report["ok"], f"doctor is not ok: {json.dumps({k: report.get(k) for k in ('error', 'mcpError', 'hookError')})}")
        for key, value in (prefs or {}).items():
            need(report[key]["effective"] == value, f"{key} is {report[key]['effective']}, expected {value}")
        note = home.plugin / "rules" / "mine.local.md"
        note.write_text("my own rule\n", encoding="utf-8")
        install()
        need(note.is_file() and note.read_text(encoding="utf-8") == "my own rule\n", "reinstall lost rules/mine.local.md")
        host_view(home, tools=tools)
        shim = home.shim_dir / ("agy-fast.cmd" if WINDOWS else "agy-fast")
        need(shim.exists(), f"no agy-fast command in {shim.parent}")
        (uninstall or (lambda: home.run([live, "uninstall"])))()
        self.no_leftovers(home, before)

    def no_leftovers(self, home: Home, before: dict[str, str]) -> None:
        # Saved preferences stay by design, and PowerShell keeps its own start-up cache.
        after = {k: v for k, v in tree(home.dir).items() if "cache/agy-fast/" not in k and "AppData/Local/Microsoft/" not in k}
        changed = sorted(k for k in before if after.get(k) != before[k])
        extra = sorted(k for k in after if k not in before)
        need(not changed, f"uninstall changed files of the user: {changed}")
        need(not extra, f"uninstall left files behind: {extra[:10]}")

    def project(self, home: Home) -> None:
        repo = home.workspace
        home.run([self.binary, "install", "--project", repo])
        plugin = repo / ".agents" / "plugins" / "agy-fast"
        host_view(home, plugin)
        need(not home.plugin.exists(), "a project install touched the global profile")
        need(doctor(home, self.binary, "--project", str(repo))["ok"], "doctor --project is not ok")
        home.run([self.binary, "uninstall", "--project", repo])
        need(not plugin.exists(), "project uninstall left the plugin")

    def program_of(self, which: str, shell: str) -> str:
        """The digest of the candidate, or of the program that a new home gets from a published release."""
        if which == "candidate":
            return digest(self.binary)
        if which not in self.published:
            root = pathlib.Path(tempfile.mkdtemp(prefix="published-", dir=self.work))
            home = Home(root, "home")
            self.script(home, shell, "--version", which)
            self.published[which] = digest(home.plugin / "bin" / EXE)
            shutil.rmtree(root, ignore_errors=True)
        return self.published[which]

    def crossover(self, home: Home, shell: str, first: str, second: str) -> None:
        """Moves between a published release and the candidate, in either direction."""
        def put(which: str) -> None:
            if which == "candidate":
                self.script(home, shell, "--archive", str(self.archive), "--checksum", str(self.checksum))
            else:
                self.script(home, shell, "--version", which)
            # Both can have the same version, so only the program shows which one is installed. A
            # candidate without a change to the program can even be equal to the published one.
            installed = digest(home.plugin / "bin" / EXE)
            need(installed == self.program_of(which, shell), f"the installed program is not the one of {which}")
            version = read_json(home.plugin / "plugin.json")["version"]
            need(which in ("candidate", f"v{version}"), f"installed {version}, expected {which}")

        before = tree(home.dir)
        put(first)
        host_view(home)
        home.run([home.plugin / "bin" / EXE, "config", "--tool-loading", "eager", "--spill", "off"])
        put(second)
        host_view(home)
        report = doctor(home, home.plugin / "bin" / EXE)
        need(report["ok"], "doctor is not ok after the version change")
        need(report["spillCache"]["enabled"] is False, "the version change lost a saved preference")
        home.run([home.plugin / "bin" / EXE, "uninstall"])
        # Checked before another program can clean up for the installed one.
        need(not home.plugin.exists(), "the installed program did not remove the plugin")
        if not WINDOWS:
            self.no_leftovers(home, before)
        if WINDOWS and second != "candidate":
            # Releases up to v0.8.2 leave their own copy behind on Windows. The candidate must remove it.
            put("candidate")
            home.run([home.plugin / "bin" / EXE, "uninstall"])
        # A program cannot delete itself on Windows. The next call of any other one does it.
        home.run([self.binary, "uninstall"])
        need(not any(home.tmp.glob("agy-fast-removed-*")), "a parked program stayed in the temporary directory")
        self.no_leftovers(home, before)

    @staticmethod
    def update(home: Home, *flags: str, stdin: str | None = None, names_the_limit: bool = True) -> tuple[int, str]:
        """Runs `update`. The runner shares its address, and so the GitHub API limit, with others.

        The program reads the cause from the answer of GitHub. A second request to ask for the limit
        proves nothing, because it can leave through another address. Releases up to v0.8.2 print only
        the status. Their "could not verify commit SHA" is a failure here: a missing tag gives it too.
        """
        done = home.run([home.plugin / "bin" / EXE, "update", *flags], stdin=stdin, check=False, timeout=600)
        said = done.stdout + done.stderr
        signs = ("60 anonymous requests", "GitHub slows down your network address")
        if not names_the_limit:
            signs = ("HTTP 403", "HTTP 429")
        if done.returncode != 0 and any(sign in said for sign in signs):
            raise NotRun("the GitHub API limit of this address is used up")
        return done.returncode, said

    def update_when_current(self, home: Home) -> None:
        """With nothing to download, `update` still says whether the installation works."""
        home.run([self.binary, "install"])
        code, said = self.update(home, "--check")
        need(code == 0, f"update --check exit {code}: {said[-900:]}")
        if "already up to date" not in said:
            need("Update available" in said, f"update --check has no result: {said[-900:]}")
            raise NotRun("a newer release than this source is published")
        code, said = self.update(home)
        need(code == 0, f"update of a healthy installation exit {code}: {said[-900:]}")
        # One PATH command of ours and one of somebody else: nothing is wrong with the plugin.
        home.run([self.binary, "install", "--bin-shim"])
        foreign = home.shim_dir / ("agy-fast-mcp.cmd" if WINDOWS else "agy-fast-mcp")
        foreign.unlink()
        foreign.write_text("somebody else's program", encoding="ascii")
        code, said = self.update(home)
        need(code == 0, f"update next to a foreign PATH command exit {code}: {said[-900:]}")
        need(foreign.read_text(encoding="ascii") == "somebody else's program", "update replaced a foreign PATH command")
        (home.plugin / "hooks.json").unlink()
        code, said = self.update(home)
        need(code != 0 and "agy-fast install --force" in said, f"update of a damaged installation exit {code}: {said[-900:]}")
        home.run([self.binary, "install", "--force"])
        host_view(home)

    def published_update(self, home: Home, shell: str, old: str, new: str) -> None:
        self.script(home, shell, "--version", old)

        def parts(tag: str) -> tuple[int, ...]:
            return tuple(int(part) for part in tag.removeprefix("v").split("."))

        names_the_limit = parts(old) > (0, 8, 2)
        code, said = self.update(home, "--prompt", stdin="y\n", names_the_limit=names_the_limit)
        need(code == 0, f"update exit {code}: {said[-1500:]}")
        version = read_json(home.plugin / "plugin.json")["version"]
        # The job reads `new` when it starts, and a later release can become public before this update.
        need(parts(version) >= parts(new), f"update from {old} installed {version}, expected {new} or later")
        host_view(home)
        need(doctor(home, home.plugin / "bin" / EXE)["ok"], "doctor is not ok after update")

    def refused(self, home: Home, shell: str, says: str, *flags: str, **env: str) -> None:
        """A failed install names its cause, leaves nothing behind, and does not stop the next one."""
        before = tree(home.dir)
        done = self.script(home, shell, *flags, check=False, **env)
        said = " ".join((done.stdout + done.stderr).split())
        need(done.returncode != 0, f"the install succeeded: {said[-600:]}")
        need(says.lower() in said.lower(), f"the error does not say {says!r}: {said[-900:]}")
        self.no_leftovers(home, before)
        need(not any(home.tmp.glob("agy-fast-install*")), "the script left its work directory")
        self.script(home, shell, "--archive", str(self.archive), "--checksum", str(self.checksum))
        host_view(home)

    def custom_target(self, home: Home, shell: str) -> None:
        """Only the script can uninstall this one: there is no global plugin and nothing on PATH."""
        target = home.dir / "my plugins" / "agy-fast"
        self.script(home, shell, "--archive", str(self.archive), "--checksum", str(self.checksum), "--target", str(target))
        installed = tree(target)
        need(f"bin/{EXE}" in installed and not home.plugin.exists(), "the plugin is not in the target directory")
        parked = home.tmp / "agy-fast-removed-1-2.exe"
        parked.write_text("left by an earlier uninstall on Windows", encoding="ascii")
        self.script(home, shell, "--uninstall", "--dry-run", "--target", str(target))
        need(tree(target) == installed and parked.exists(), "a dry run deleted files")
        self.script(home, shell, "--uninstall", "--target", str(target))
        need(not target.exists(), "the uninstall left the target directory")
        need(not WINDOWS or not any(home.tmp.glob("agy-fast-removed-*")), "the uninstall left a parked program")

    def unsafe_archive(self, home: Home, shell: str) -> None:
        """The listing is larger than a pipe, which once hid the bad entry from install.sh."""
        archive = self.work / f"unsafe-{shell}{'.zip' if WINDOWS else '.tar.gz'}"
        names = ["../escaped.txt", *(f"files/{'long-name-' * 10}{i}" for i in range(1500))]
        if WINDOWS:
            with zipfile.ZipFile(archive, "w") as z:
                for name in names:
                    z.writestr(name, "x")
        else:
            with tarfile.open(archive, "w:gz") as t:
                for name in names:
                    t.addfile(tarfile.TarInfo(name))
        checksum = self.work / f"{archive.name}.sha256"
        checksum.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()} *{archive.name}\n", encoding="ascii")
        self.refused(home, shell, "archive" if WINDOWS else "unsafe path", "--archive", str(archive), "--checksum", str(checksum))
        need(not list(home.dir.parent.rglob("escaped.txt")), "an archive wrote outside its directory")

    def faults(self, shell: str):
        """Boundary failures of the bootstrap script. tests/install_faults has those of the binary."""
        wrong = self.work / "wrong.sha256"
        wrong.write_text(f"{'0' * 64} *{self.archive.name}\n", encoding="ascii")
        cut = self.work / f"cut-{self.archive.name}"
        cut.write_bytes(self.archive.read_bytes()[:200_000])
        cut_sum = self.work / "cut.sha256"
        cut_sum.write_text(f"{hashlib.sha256(cut.read_bytes()).hexdigest()} *{cut.name}\n", encoding="ascii")
        yield "wrong-checksum", lambda h: self.refused(h, shell, "mismatch", "--archive", str(self.archive), "--checksum", str(wrong))
        yield "cut-archive", lambda h: self.refused(h, shell, "archive", "--archive", str(cut), "--checksum", str(cut_sum))
        yield "missing-binary", lambda h: self.refused(h, shell, "Local binary not found", "--bin", str(self.work / "no-such-file"))
        yield "unknown-version", lambda h: self.refused(h, shell, "HTTP 404", "--version", "v99.0.0")
        if shell != "powershell":  # Windows PowerShell 5.1 ignores the proxy variables
            proxy = "http://127.0.0.1:9"
            yield "offline", lambda h: self.refused(h, shell, "Cannot reach", "--version", "v0.8.2", HTTPS_PROXY=proxy, https_proxy=proxy)
        yield "unsafe-archive", lambda h: self.unsafe_archive(h, shell)
        yield "nothing-to-uninstall", lambda h: need("Nothing to remove" in self.script(h, shell, "--uninstall").stdout, "no clear message")
        if not WINDOWS:
            yield "no-temp-directory", lambda h: self.lifecycle(h, lambda: self.script(
                h, shell, "--archive", str(self.archive), "--checksum", str(self.checksum), TMPDIR=str(h.dir / "absent")))

    # --- cells -----------------------------------------------------------------------------

    def cells(self):
        homes = {"plain": "home", "unicode": "h\u00f6me \u65e5\u672c user's", "long": "/".join(["deep-directory-name"] * (4 if WINDOWS else 9))}
        arch = ("--archive", str(self.archive), "--checksum", str(self.checksum))
        for label, name in homes.items():
            for shell in self.shells:
                yield f"script-archive/{shell}/{label}", name, lambda h, s=shell: self.lifecycle(
                    h, lambda: self.script(h, s, *arch), lambda: self.script(h, s, "--uninstall"))
                yield f"script-bin/{shell}/{label}", name, lambda h, s=shell: self.lifecycle(h, lambda: self.script(h, s, "--bin", str(self.binary)))
            if not WINDOWS:
                yield f"script-piped/bash/{label}", name, lambda h: self.lifecycle(h, lambda: self.script(h, "bash", *arch, piped=True))
            yield f"native/{label}", name, lambda h: self.lifecycle(h, lambda: h.run([self.binary, "install", "--bin-shim"]))
            yield f"project/{label}", name, self.project
        yield "options/readonly-compact-lazy", "home", lambda h: self.lifecycle(
            h, lambda: self.script(h, self.shells[0], *arch, "--profile", "readonly", "--rules-profile", "compact", "--tool-loading", "lazy"),
            tools=READONLY_TOOLS, prefs={"toolProfile": "readonly", "rulesProfile": "compact", "toolLoading": "lazy"})
        yield "update/when-current", "home", self.update_when_current
        for shell in self.shells:
            yield f"custom-target/{shell}", "home", lambda h, s=shell: self.custom_target(h, s)
        if not WINDOWS:
            yield "home/dotfiles-symlink", "home", self.dotfiles
        for shell in self.shells:
            for fault, body in self.faults(shell):
                yield f"fault/{fault}/{shell}", "home", body
        if self.args.from_source:
            yield "script-from-source/plain", "home", lambda h: self.lifecycle(
                h, lambda: self.script(h, self.shells[0], "--from-source", **{k: os.environ[k] for k in ("CARGO_HOME", "RUSTUP_HOME") if k in os.environ},
                                       PATH=os.environ["PATH"]))
        for old in self.args.previous:
            for shell in self.shells:
                yield f"upgrade/{old}-to-candidate/{shell}", "home", lambda h, o=old, s=shell: self.crossover(h, s, o, "candidate")
                yield f"rollback/candidate-to-{old}/{shell}", "home", lambda h, o=old, s=shell: self.crossover(h, s, "candidate", o)
        if self.args.update_from:
            latest = self.args.previous[0]
            for shell in self.shells:
                yield f"published-update/from-{self.args.update_from}/{shell}", "home", lambda h, s=shell: self.published_update(h, s, self.args.update_from, latest)

    def dotfiles(self, home: Home) -> None:
        real = home.dir / "dotfiles" / "gemini"
        real.mkdir(parents=True)
        home.gemini.symlink_to(real)
        self.lifecycle(home, lambda: home.run([self.binary, "install", "--bin-shim"]))

    def run(self) -> int:
        for index, (name, home_name, body) in enumerate(self.cells()):
            if self.args.only and self.args.only not in name:
                continue
            root = self.work / f"c{index}"
            root.mkdir()
            started = time.monotonic()
            status, detail = "PASS", ""
            try:
                body(Home(root, home_name))
            except NotRun as err:
                status, detail = "NOT_RUN", str(err)
            except (CellError, subprocess.TimeoutExpired) as err:
                status, detail = "FAIL", str(err)
            except Exception:  # noqa: BLE001 - one broken cell must not hide the others
                status, detail = "FAIL", traceback.format_exc()
            took = time.monotonic() - started
            self.results.append({"target": self.args.target_label, "cell": name, "status": status, "seconds": round(took, 1), "detail": detail})
            print(f"{status}  {took:6.1f}s  {name}" + (f"\n      {detail[:3000]}" if detail else ""), flush=True)
            shutil.rmtree(root, ignore_errors=True)
        return sum(r["status"] == "FAIL" for r in self.results)


def report(folder: pathlib.Path, targets: list[str], minimum: int) -> int:
    """Prints one method x target table. A missing target, a FAIL or too few passes is an error."""
    results = [r for path in sorted(folder.rglob("*.json")) for r in json.loads(path.read_text(encoding="utf-8"))]
    status = {(r["cell"], r["target"]): r["status"] for r in results}
    passed = sum(s == "PASS" for s in status.values())
    lines = [f"**{passed} lifecycles passed** ({minimum} required), {len(status)} started on {len({t for _, t in status})} of {len(targets)} targets.", "",
             "| Lifecycle | " + " | ".join(targets) + " |", "|---" * (len(targets) + 1) + "|"]
    for cell in dict.fromkeys(r["cell"] for r in results):
        lines.append(f"| {cell} | " + " | ".join(status.get((cell, t), "n/a") for t in targets) + " |")
    lines += ["", *(f"- {r['status']} {r['target']} {r['cell']}: {r['detail'][:300]}" for r in results if r["status"] != "PASS")]
    text = "\n".join(lines)
    print(text)
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as out:
            out.write(text + "\n")
    missing = [t for t in targets if not any(target == t for _, target in status)]
    if missing:
        print(f"error: no results for {', '.join(missing)}")
    return int(bool(missing) or passed < minimum or "FAIL" in status.values())


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bin", help="candidate agy-fast-mcp binary")
    parser.add_argument("--report", type=pathlib.Path, metavar="DIR", help="join the --out files below DIR instead of running cells")
    parser.add_argument("--targets", nargs="+", default=[], help="with --report: every target that must have results")
    parser.add_argument("--minimum", type=int, default=100, help="with --report: how many lifecycles must pass")
    parser.add_argument("--target-label", default="local", help="name of the target in the result table")
    parser.add_argument("--previous", action="append", default=[], metavar="TAG", help="published release for upgrade and rollback cells")
    parser.add_argument("--update-from", metavar="TAG", help="published release that must update itself to the latest one")
    parser.add_argument("--from-source", action="store_true", help="add the --from-source method (needs cargo)")
    parser.add_argument("--only", help="run only the cells whose name contains this text")
    parser.add_argument("--out", type=pathlib.Path, help="write the results as JSON")
    args = parser.parse_args()
    if args.report:
        return report(args.report, args.targets, args.minimum)
    if not args.bin:
        parser.error("--bin is required")
    if not WINDOWS:
        os.umask(0o022)
    with tempfile.TemporaryDirectory(prefix="agyfm-", ignore_cleanup_errors=True) as tmp:
        matrix = Matrix(args, pathlib.Path(tmp).resolve())
        failed = matrix.run()
    if args.out:
        args.out.write_text(json.dumps(matrix.results, indent=1), encoding="utf-8")
    total = len(matrix.results)
    passed = sum(r["status"] == "PASS" for r in matrix.results)
    print(f"{passed} of {total} lifecycles passed on {args.target_label}")
    return 1 if failed or not total else 0


if __name__ == "__main__":
    sys.exit(main())

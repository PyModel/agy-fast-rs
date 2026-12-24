# Review guide

`agy-fast-mcp` edits the user's files, runs commands for an agent, and installs and updates itself
in `~/.gemini`. A change fails review when it can:

- write outside `cwd`, follow a link out of it, or leave half of an atomic batch behind;
- report success after a failure, or leave out a match without saying so;
- print anything but JSON-RPC on the stdout of the MCP server, or answer with more than 9,600 bytes;
- install or run a binary that was not verified, or replace a file that agy-fast does not own;
- stop an Antigravity session from a hook instead of printing `{}`;
- change an exit code, flag, JSON key or saved setting without `!` in the title;
- make a check pass without testing anything: a loosened assertion, a skipped test, a raised limit.

The rules behind these are in [CONTRIBUTING.md](CONTRIBUTING.md#code-standards),
[SECURITY.md](SECURITY.md#security-invariants) and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

**Evidence.** Give a file and line for every claim, the input that triggers it, and what the user
then sees. Read the caller and the test before you say that something is missing. If you could not
confirm a claim, ask it as a question. To see the behavior, follow the
[verify skill](.claude/skills/verify/SKILL.md).

**Skip.** `Cargo.lock`, `CHANGELOG.md`, `.release-please-manifest.json`, `assets/bench-*.svg`,
`site/data/benchmarks.json`, `.github/workflows/release.yml` (written by cargo-dist), and everything
that `scripts/check.sh` or a CI job decides: formatting, Clippy lints, licenses, MSRV, file length.

**Minor comments.** At most five minor or style comments per review. Give the number of the others.

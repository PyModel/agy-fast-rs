# Security Policy

English | [简体中文](docs/zh-CN/SECURITY.md)

## Reporting a Vulnerability

Please do not open a public GitHub issue for security vulnerabilities.

Report vulnerabilities privately using [GitHub Security Advisories](https://github.com/PyModel/agy-fast-rs/security/advisories/new) on `PyModel/agy-fast-rs`.

Include:
- A clear description of the issue and affected component.
- Minimal reproduction steps or a proof-of-concept test case.
- Impact assessment (e.g., path traversal, symlink escape, SSRF, DoS).

## Security Invariants

- **Memory safety:** `unsafe_code = "forbid"` in `Cargo.toml`.
- **TLS & dependencies:** Pure-Rust TLS (`rustls` via `ureq`), no OpenSSL, and `cargo-deny` enforcement for advisories, licenses, wildcards, and crate sources.
- **Filesystem confinement:** Lexical normalization with explicit component stack, `O_NOFOLLOW | O_NONBLOCK` bounded regular-file reads on Unix, step-wise `0o700` cache directory verification, and atomic `O_EXCL` temporary writes with rollback.
- **Outbound network:** Strict HTTPS-only redirects bounded to allowlisted GitHub hosts, tight connect/read timeouts, and hard streaming response caps.
- **Subprocess hardening:** Hardened read-only `git` configuration flags, non-interactive environment variables, and RAII process-group cleanup.

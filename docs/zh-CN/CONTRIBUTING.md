# 为 agy-fast-rs 贡献代码

[English](../../CONTRIBUTING.md) | 简体中文

感谢您为 `agy-fast-rs` 做出贡献。

## 前提条件

- Rust `1.100.1`（在 `rust-toolchain.toml` 中固定，包含 `clippy` 和 `rustfmt`）
- Rust `1.88.0` 最小工具链（用于验证 MSRV）：
  ```sh
  rustup toolchain install 1.88.0 --profile minimal
  ```
- `cargo-deny`（`brew install cargo-deny` 或 `cargo install --locked cargo-deny@0.22.3`）

## 验证

提交 pull request 之前，请运行标准门禁检查：

```sh
./scripts/check.sh
```

它会运行：
1. `bash -n scripts/check.sh scripts/install.sh`
2. `cargo fmt --all -- --check`
3. `cargo clippy --all-targets --all-features --locked -- -D warnings`
4. `cargo deny --locked check`
5. `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked`
6. `cargo test --locked`
7. `cargo +1.88.0 check --locked`

## 代码规范

- 使用 2024 edition，MSRV 为 `1.88.0`，通过 `Cargo.toml` 强制启用 `#![forbid(unsafe_code)]`。
- 生产代码禁止使用 `unwrap`、`expect`、`panic!`、`todo!`、`unimplemented!`、`dbg!` 和 `#[allow]`。只有确实需要抑制 lint 时，才在最小的代码项上使用 `#[expect(lint, reason = "...")]`。
- 每个问题修复和安全加固都要添加回归测试。所有测试必须能在临时目录中离线运行。
- 使用 Conventional Commits（`feat:`、`fix:`、`docs:`、`refactor:`、`test:`、`chore:`）。它们决定下一个版本号：`feat` 产生次版本，`fix` 产生修订版本。如果更改了退出码、参数、JSON 键或已保存的设置，请加上 `!`（`fix(doctor)!:`），在 1.0 之前这同样产生次版本。fix 累计达到 15 个时，发布总是产生次版本（`scripts/release_config.py`）。
- 更改文档或网站文本时，请同时更新中文版本（见[评估与基准测试](EVALS.md#中文翻译)）。如果您不会中文，请在 pull request 中说明。

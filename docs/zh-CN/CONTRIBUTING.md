# 为 agy-fast-rs 贡献代码

[English](../../CONTRIBUTING.md) | 简体中文

感谢您为 `agy-fast-rs` 做出贡献。

## 前提条件

- Rust `1.101.0`（在 `rust-toolchain.toml` 中固定，同时作为 MSRV，包含 `clippy` 和 `rustfmt`）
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
7. `cargo +1.101.0 check --locked`。如果当前 `rustc` 已经是 MSRV（即固定的默认工具链），前面的步骤已用它编译过，因此会跳过这一步。设置 `CHECK_FORCE_MSRV=1` 可强制运行。

## 代码规范

- 使用 2024 edition，MSRV 为 `1.101.0`，通过 `Cargo.toml` 强制启用 `#![forbid(unsafe_code)]`。
- `#[optimize(size)]`、`#[optimize(speed)]` 和 `#[optimize(none)]` 自 Rust `1.101.0`（即 MSRV）起已稳定，直接使用即可，不要添加 `#![feature(optimize_attribute)]`，也不要改用 nightly 工具链。基线优化由 `Cargo.toml` 中的 `[profile.*]` 决定。只有在调用频率、性能分析结果或体积限制能说明理由时，才给冷路径（启动、错误处理、很少调用的命令）加 `#[optimize(size)]`，给热路径加 `#[optimize(speed)]`，并用基准测试或二进制体积验证效果，因为内联和 LTO 会改变结果。`#[optimize(none)]` 只用于调试，提交 pull request 之前请删除。
- 生产代码禁止使用 `unwrap`、`expect`、`panic!`、`todo!`、`unimplemented!`、`dbg!` 和 `#[allow]`。只有确实需要抑制 lint 时，才在最小的代码项上使用 `#[expect(lint, reason = "...")]`。
- 每个问题修复和安全加固都要添加回归测试。所有测试必须能在临时目录中离线运行。
- 使用 Conventional Commits（`feat:`、`fix:`、`docs:`、`refactor:`、`test:`、`chore:`）。它们决定下一个版本号：`feat` 产生次版本，`fix` 产生修订版本。如果更改了退出码、参数、JSON 键或已保存的设置，请加上 `!`（`fix(doctor)!:`），在 1.0 之前这同样产生次版本。fix 累计达到 15 个，或者有两个及以上的大改动（在 `src/` 中各自至少改动 500 行的 `fix`、`perf`、`refactor` 或 `security` 提交）时，发布也产生次版本（`scripts/release_config.py`）。每次推送到 `main` 都会更新打开的发布 PR 及其版本号。
- 更改文档或网站文本时，请同时更新中文版本（见[评估与基准测试](EVALS.md#中文翻译)）。如果您不会中文，请在 pull request 中说明。

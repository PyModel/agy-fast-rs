# 安全政策

[English](../../SECURITY.md) | 简体中文

## 报告漏洞

请不要为安全漏洞创建公开的 GitHub issue。

请通过 `PyModel/agy-fast-rs` 的 [GitHub Security Advisories](https://github.com/PyModel/agy-fast-rs/security/advisories/new) 私下报告漏洞。

请包含：
- 对问题及受影响组件的清晰描述。
- 最小复现步骤或概念验证测试用例。
- 影响评估（例如路径遍历、符号链接逃逸、SSRF、DoS）。

## 安全不变量

- **内存安全：** 在 `Cargo.toml` 中设置 `unsafe_code = "forbid"`。
- **TLS 与依赖：** 纯 Rust TLS（通过 `ureq` 使用 `rustls`），无 OpenSSL，并由 `cargo-deny` 强制检查安全公告、许可证、通配符版本和 crate 来源。
- **文件系统限制：** 使用显式路径组件栈做词法规范化，在 Unix 上以 `O_NOFOLLOW | O_NONBLOCK` 对常规文件做有上限的读取，逐级验证 `0o700` 缓存目录，并通过 `O_EXCL` 临时文件原子写入，支持回滚。
- **出站网络：** 只允许 HTTPS 重定向，且限于白名单中的 GitHub 主机；连接/读取超时严格；流式响应有硬性大小上限。
- **子进程加固：** 使用加固的只读 `git` 配置参数、非交互式环境变量，以及 RAII 进程组清理。

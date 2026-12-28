# 贡献指南

> 🌐 **English** (default): [CONTRIBUTING](CONTRIBUTING.md) | 中文

感谢你有兴趣贡献！anginx 是用 Rust + io_uring 复刻 nginx 全部功能的
项目，欢迎各类贡献——功能、缺陷修复、测试、基准与文档。

> **说明**：`CLAUDE.md`（AI/开发者续作入口指南）按设计仅维护中文版。

## 许可证

提交贡献即表示你同意其以 [MIT 许可证](LICENSE) 授权——覆盖整个仓库
的许可证。

## 环境准备

anginx 需要 **Linux**（io_uring；内核 ≥ 5.10，推荐 ≥ 6.x）与 Rust
工具链。完整环境准备、日常工作流与平台限制见
[`docs/development.zh.md`](docs/development.zh.md)。

```bash
cargo build --workspace     # 构建
cargo test --workspace      # 全量测试（须在 Linux 内通过）
scripts/ci.sh               # 一键本地 CI（build/test/clippy/fmt/release）
```

发起合并请求前，请确保以下全部零警告通过：

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
scripts/ci.sh
```

## 贡献约定

1. **一个 commit 一件事**：每个功能特性 / bug 修复 / 文档更新单独
   commit。提交信息格式：`<type>: <简述>`，type ∈ {feat, fix, docs,
   refactor, test, build, chore}。
2. **每个功能特性必须有完备测试**：单元测试为源码旁 `#[cfg(test)]`
   模块；集成测试在 `crates/*/tests/` 或 workspace 级 `tests/`；
   解析/协议边界补 fuzz（见 [`docs/development.zh.md`](docs/development.zh.md)
   测试章节）。所有测试须在 Linux 内通过。
3. **文档随开发同步**：公共 API / 架构决策改动更新
   [`docs/architecture.zh.md`](docs/architecture.zh.md)；每次会话
   结束更新 [`docs/PROGRESS.zh.md`](docs/PROGRESS.zh.md)。文档为
   中英双版：英文占规范路径（默认）、中文 `<name>.zh.md` 同级并存；
   两版及其链接需同步维护。
4. **代码风格**：`cargo fmt`；`cargo clippy` 尽量零警告。
5. **对照 nginx**：复刻某 nginx 模块/行为时，在代码注释中注明对应
   nginx 源文件（如 `// 对照: nginx src/http/ngx_http_request.c ngx_http_process_request_line`）。
   与 nginx 语义的偏差记入
   [`docs/user-guide.zh.md`](docs/user-guide.zh.md) §8 偏差表。
6. **参考源码**：nginx 1.27.4 位于 `vendor/`（gitignored）——用
   `scripts/fetch-nginx.sh` 获取，核对语义以真实源码为准。

## 从哪里入手

- [`docs/ROADMAP.zh.md`](docs/ROADMAP.zh.md)——里程碑与候选开发
  任务池（P0–P3 优先级）
- [`docs/PROGRESS.zh.md`](docs/PROGRESS.zh.md)——当前状态与下一步
- [`example/`](example/README.zh.md)——演示站（一键部署 + 53 项
  断言功能测试）
- [`docs/modules.zh.md`](docs/modules.zh.md)——模块系统：编写/
  组装/增删

## 报告问题

请附上：Linux 内核版本（`uname -r`）、所用配置、确切的命令/请求、
观察结果与期望行为。基准相关报告请附多轮中位数——共享机器上单次
运行摆动可达 ±50%（见
[`docs/benchmarks/m9-report.zh.md`](docs/benchmarks/m9-report.zh.md)）。
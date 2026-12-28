# CLAUDE.md — iouring-nginx 开发指南

> **本文件是项目续作的入口。** 任何新会话开始开发前，先读这里，再读 `docs/PROGRESS.md`。

## 项目一句话

用 Rust + io_uring（Linux）复刻 nginx 的全部功能，实现异步 nginx。

## 关键决策（已定，不要重新讨论）

| 决策 | 结论 |
|---|---|
| 语言 | Rust（用户指定） |
| 异步框架 | 自研事件循环，基于 io_uring 系统调用（`io-uring` crate 或原始 syscall 绑定），不用 tokio 调度器 |
| 开发平台 | macOS 宿主机 + colima Linux VM（aarch64 Ubuntu），构建/测试全部在 VM 内 |
| 参考源码 | nginx 1.27.4（stable），位于 `vendor/nginx-1.27.4/`，gitignored，用 `scripts/fetch-nginx.sh` 获取 |
| CI | 本地 CI（`scripts/ci.sh` 五步：build/test/clippy/fmt/release）；GitHub Actions workflow 已备（`.github/workflows/ci.yml`，配置 remote 后生效） |

## 当前状态速查

- 里程碑：**M0–M9 全部 ✅ + 长期 backlog 完成**（会话 6/7/8：模块
  插件化、流式三件套、h2c proxy_pass、USR2 升级链、死连接重试、
  multipart range、h2 双层流控/PRIORITY scoped 等），详见
  `docs/ROADMAP.md`
- 测试基线：VM 内 480 测试全过；覆盖率 92.34%（会话 10 后测）
- 进度日志：`docs/PROGRESS.md`（每次开发结束必须更新）
- 下一步：见 `docs/PROGRESS.md` 顶部"下一步"一节（仅剩外部依赖项：
  CI remote 化、wrk 基准）

## 开发约定（必须遵守）

1. **Git 提交**：每个功能特性 / bug 修复 / 文档更新单独 commit。
   - 提交信息格式：`<type>: <简述>`，type ∈ {feat, fix, docs, refactor, test, build, chore}
   - 结尾加 `Co-Authored-By: Claude Code <noreply@anthropic.com>`
2. **测试**：每个功能特性必须有完备测试。
   - 单元测试：`#[cfg(test)]` 模块，跟随源码
   - 集成测试：`crates/*/tests/` 或 workspace 级 `tests/`
   - 所有测试必须在 colima VM（Linux）内通过；macOS 上无法运行 io_uring 相关测试
3. **文档**：随开发同步完善。改动公共 API / 架构决策时更新 `docs/architecture.md`；
   每个会话结束更新 `docs/PROGRESS.md`。
4. **代码风格**：`cargo fmt`；尽量 `cargo clippy` 无警告。
5. **对照 nginx**：复刻某 nginx 模块/行为时，在代码注释中注明对应的 nginx 源文件
   （如 `// 对照: nginx src/http/ngx_http_request.c ngx_http_process_request_line`）。

## 构建与测试（在 colima VM 内）

```bash
# 宿主机无 docker CLI 时必须 --runtime none（见 docs/development.md）
colima start --cpu 4 --memory 4 --disk 20 --runtime none
scripts/vm-setup.sh               # 首次：VM 内安装工具链（幂等）
scripts/dev.sh build              # cargo build
scripts/dev.sh test               # cargo test
scripts/dev.sh <任意cargo命令>
```

## 目录与模块映射（对照 nginx 源码）

| 本项目 crate | 对应 nginx 源码 | 职责 |
|---|---|---|
| `crates/ngx-core` | `src/core/`, `src/os/` | 内存/buffer（ngx_buf_t）、链表、日志、原子操作、工具函数 |
| `crates/ngx-event` | `src/event/`, `src/os/unix/` | 事件循环（epoll→io_uring）、定时器、信号、连接抽象 |
| `crates/ngx-conf` | `src/core/ngx_conf_file.c` 等 | 配置文件词法/语法解析、指令注册 |
| `crates/ngx-http` | `src/http/`, `src/http/modules/` | HTTP 解析、请求处理、各功能模块 |
| `crates/ngx-main` | `src/core/nginx.c` | main、master/worker 进程模型、信号处理 |

## 续作提示

用户会说"继续开发"或类似提示。此时：

1. 读 `docs/PROGRESS.md` 找到"下一步"
2. 读 `docs/ROADMAP.md` 确认当前里程碑的未完成任务
3. 按里程碑顺序推进；每个功能完成即 commit + 更新 PROGRESS.md
4. 若涉及 nginx 行为细节，去 `vendor/nginx-1.27.4/` 查对应源码确认语义
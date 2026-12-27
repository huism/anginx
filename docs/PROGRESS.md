# 开发进度日志

> **每次开发会话结束必须更新本文件。** 续作时先读本文件的"当前状态"和"下一步"。

## 当前状态

- **里程碑**：M0（环境与骨架）🔄 进行中
- **最后更新**：2026-12-27（会话 1）

## 下一步（按顺序）

1. **完成 colima VM 搭建**：`colima start` 后在 VM 内验证内核版本（需 ≥ 5.10，io_uring 完整支持建议 ≥ 6.x），安装 Rust 工具链与构建依赖（`scripts/vm-setup.sh`）
2. **建立 cargo workspace 骨架**：5 个 crate（ngx-core / ngx-event / ngx-conf / ngx-http / ioring-nginx），VM 内 `cargo build` 通过
3. **编写 `scripts/dev.sh`**：宿主机一键在 VM 内执行 cargo 命令
4. 进入 **M1**：从 buffer/chain 与日志系统开始（纯逻辑，可先写测试）

## 会话日志

### 2026-12-27 会话 1（初始化）

- 环境调研：macOS 26.7 arm64，无 Docker/VM 工具；确认 io_uring 为 Linux 专属
- 用户决策：语言选 **Rust + io-uring crate**；开发环境选 **colima Linux VM**
- 下载 nginx 1.27.4 参考源码至 `vendor/nginx-1.27.4/`（gitignored）
- git 仓库初始化（main 分支）
- 建立文档体系：README、CLAUDE.md、docs/{ROADMAP,PROGRESS,architecture,development}.md
- 提交：`docs: 项目初始化...`、`build: workspace 骨架...`（见 git log）
- colima 安装中（brew），VM 初始化待下个会话完成
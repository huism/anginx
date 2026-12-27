# 开发进度日志

> **每次开发会话结束必须更新本文件。** 续作时先读本文件的"当前状态"和"下一步"。

## 当前状态

- **里程碑**：M0 接近完成（colima VM 创建中），M1 进行中
- **最后更新**：2026-12-27（会话 1）

## 下一步（按顺序）

1. **完成 colima VM 搭建**：`colima start --cpu 4 --memory 4 --disk 20 --runtime none`
   （注意：必须 `--runtime none`，否则 colima 因缺少 docker CLI 启动失败；
   默认挂载 $HOME 可写，VM 内路径与宿主机一致）
2. **VM 内初始化**：`colima ssh -- bash scripts/vm-setup.sh`（内核检查 + build-essential + rustup + io_uring 探测）
3. **VM 内验证 workspace**：`scripts/dev.sh build && scripts/dev.sh test`
4. **M1 继续**：ngx-event io_uring 事件循环（Ring 封装、accept/read/write/timeout、信号）
   - 代码可先写，测试需在 VM 内跑
5. M1 收尾：主程序骨架（-c/-t/-v 命令行 + 加载配置 + 启动事件循环）

## 已完成（会话 1）

- [x] M0：git 仓库、文档体系、脚本（fetch-nginx/vm-setup/dev）
- [x] M0：cargo workspace 骨架（5 crate）
- [x] M0：colima VM 创建成功（aarch64 Ubuntu 24.04、内核 6.8.0、vz + virtiofs）
      ——踩坑：必须 `--runtime none` + `--mount /Users/huism:w`（已记录 development.md
      与宿主机 Desktop/README.md）
- [x] M1：ngx-core buffer/chain（Buf/WritableBuf/Chain/ReadChain，11 测试）
- [x] M1：ngx-core 日志系统（级别对照 ngx_log.h、时间戳/行格式、宏）
- [x] M1：ngx-conf 词法 + 指令树解析（21 测试）
- [x] M1：bin 命令行（-c/-p/-e/-t/-q/-v/-V/-h）+ 配置加载（20 测试）
- [x] M1：ngx-event ring/timer/signal 代码（io-uring crate API 经源码调研）
- [x] 决策记录：io-uring crate（tokio-rs 0.7.x）、Bytes+Vec 链设计、
      per-task Timeout、signalfd 方案（architecture.md）
- [x] M2 设计文档 + listener.rs 代码（待 VM 验证）
- [ ] VM 工具链初始化（vm-setup.sh 运行中：build-essential + rustup + io_uring 探测）
- [ ] M1 验证：VM 内全量 `cargo test`（ngx-event 测试首次执行）

**下一步**：vm-setup 完成后 → `scripts/dev.sh test` 全量验证 →
修复发现的问题 → M2（slab cookie + multi-shot accept + connection + echo server）

## 会话日志

### 2026-12-27 会话 1（初始化）

- 环境调研：macOS 26.7 arm64，无 Docker/VM 工具；确认 io_uring 为 Linux 专属
- 用户决策：语言选 **Rust + io-uring crate**；开发环境选 **colima Linux VM**
- 下载 nginx 1.27.4 参考源码至 `vendor/nginx-1.27.4/`（gitignored）
- git 仓库初始化（main 分支）
- 建立文档体系：README、CLAUDE.md、docs/{ROADMAP,PROGRESS,architecture,development}.md
- 提交：`docs: 项目初始化...`、`build: workspace 骨架...`（见 git log）
- colima 安装中（brew），VM 初始化待下个会话完成
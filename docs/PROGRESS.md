# 开发进度日志

> **每次开发会话结束必须更新本文件。** 续作时先读本文件的"当前状态"和"下一步"。

## 当前状态

- **里程碑**：M0 ✅ 完成，M1 ✅ 完成（VM 全量验证通过），**M2 进行中**
- **最后更新**：2026-12-27（会话 1）
- **测试基线**：VM 内 74 测试全过（core 17 + conf 21 + event 16 + bin 20），
  clippy 无实质警告，fmt 通过

## 下一步（按顺序，M2）

1. **multi-shot accept 集成**：Listener + `IORING_OP_ACCEPT`（MULTISHOT flag）
   常驻 SQE；CQE res = 新 fd；注意 sockaddr 缓冲生命周期（存入任务对象，
   由 slab Arc 承载——见 ring.rs push 安全契约）
2. **Connection 结构**：fd/peer/state/read(ReadChain)/write(Chain)；
   read/write SQE 注册与完成回调（对照 architecture.md M2 设计节）
3. **echo server 示例**（bin 或 example）：listen → accept → read → write 回显
4. **集成测试**（VM 内）：单客户端回显、并发 ≥100 连接、>64KB 大数据、
   半关闭/全关闭语义
5. M2 收尾后进入 M3（HTTP 解析，参考 docs/research/nginx-http-parsing.md）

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
- [x] M1：ngx-core slab（cookie 对象表：索引+世代号，6 测试）
- [x] M2 预备：listener.rs（bind/accept/非阻塞/回显，5 测试）+ 设计文档
- [x] M0：VM 工具链初始化完成（build-essential + rustup 1.101.0 + io_uring 探测通过）
- [x] **M1 验证：VM 内全量 cargo test 通过（74 测试）**，修复见
      commit `fix: ngx-event VM 验证修复`（push unsafe 契约、
      Timeout 到期 res=-ETIME 语义、AsRawFd、listener 语法）
- [x] M3 调研：docs/research/nginx-http-parsing.md（nginx HTTP 层设计要点）

## 会话日志

### 2026-12-27 会话 1（初始化）

- 环境调研：macOS 26.7 arm64，无 Docker/VM 工具；确认 io_uring 为 Linux 专属
- 用户决策：语言选 **Rust + io-uring crate**；开发环境选 **colima Linux VM**
- 下载 nginx 1.27.4 参考源码至 `vendor/nginx-1.27.4/`（gitignored）
- git 仓库初始化（main 分支）
- 建立文档体系：README、CLAUDE.md、docs/{ROADMAP,PROGRESS,architecture,development}.md
- 提交：`docs: 项目初始化...`、`build: workspace 骨架...`（见 git log）
- colima 安装中（brew），VM 初始化待下个会话完成

### 2026-12-27 会话 1（续：VM 搭建与 M1 验证）

- colima VM 创建成功；踩坑记录：`--runtime none`（无 docker CLI）+
  `--mount /Users/huism:w`（默认只读挂载）——已写入 development.md 与
  宿主机 Desktop/README.md
- VM 内工具链：内核 6.8.0-117、rustup stable 1.101.0、io_uring 探测通过
- dev.sh 修复：cargo 包装器（`dev.sh test` 曾命中 bash 内建 test 命令）
- **M1 全量验证通过：VM 内 74 测试全过**。修复：
  - `EventLoop::push` → unsafe fn（io_uring 安全契约文档化）
  - Timeout 到期 CQE res = -ETIME（非 0）；取消 = -ECANCELED
  - ring_fd 用 IoUring AsRawFd；listener 语法/cast 修正
- M2 预备完成：slab（cookie 表）、listener（bind/accept 验证通过）、
  M2 设计文档、M3 调研报告（docs/research/nginx-http-parsing.md）
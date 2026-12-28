# iouring-nginx

使用 **Rust + io_uring** 复刻 nginx 全部功能的异步 Web 服务器。

> **当前状态**：里程碑 M0–M9 与长期 backlog 全部完成
> （模块插件化 / 流式架构 / h2c proxy_pass / USR2 升级链等）；
> VM 内 432 测试全过。进度与偏差详见
> [docs/PROGRESS.md](docs/PROGRESS.md) 与
> [docs/user-guide.md](docs/user-guide.md) §8。

## 项目目标

以 nginx 为功能蓝本（参考源码：nginx 1.27.4，见 `vendor/`，通过 `scripts/fetch-nginx.sh` 获取），
用 Rust 实现一个事件驱动、基于 Linux io_uring 的高性能 HTTP 服务器，
逐步复刻 nginx 的核心能力：

- 配置系统（nginx 风格配置文件解析）
- 事件驱动网络层（io_uring：accept/read/write/timeout 全异步）
- HTTP/1.1 完整语义（keepalive、chunked、pipelining）
- 静态文件服务、虚拟主机、location 匹配
- 日志系统（access log / error log）
- 反向代理与 upstream 负载均衡
- TLS（HTTPS）
- HTTP/2
- master/worker 多进程模型与信号控制（reload / reopen / quit /
  USR2 二进制升级 / WINCH noaccept）

## 平台说明

io_uring 是 **Linux 专属**内核特性（需要内核 ≥ 5.10，推荐 ≥ 6.x）。
开发环境为 macOS + colima Linux VM（Apple Silicon aarch64 Ubuntu），
所有构建与测试均在 VM 内执行，详见 `docs/development.md`。

## 目录结构

```
ioring_nginx/
├── Cargo.toml          # cargo workspace
├── CLAUDE.md           # 开发指南与续作入口（AI/开发者必读）
├── docs/
│   ├── ROADMAP.md      # 里程碑规划（M0-M9）
│   ├── PROGRESS.md     # 开发进度日志（每次开发后更新）
│   ├── architecture.md # 架构设计（与 nginx 源码结构对照）
│   ├── development.md  # 开发环境、测试体系与日常工作流
│   ├── user-guide.md   # 用户手册（指令参考/运维/偏差表）
│   ├── examples.md     # 功能特性示例（配置 + 验证命令）
│   ├── modules.md      # 模块系统（编写/组装/增删/nginx 对照）
│   └── benchmarks/     # 基准测试报告（ab vs nginx 1.27.4）
├── crates/
│   ├── ngx-core/       # 基础设施：buffer、chain、链表、日志、工具
│   ├── ngx-event/      # 事件层：io_uring 事件循环、定时器、信号
│   ├── ngx-conf/       # 配置解析（nginx 配置文件语法）
│   ├── ngx-http/       # HTTP 协议层：解析、响应、模块
│   └── ngx-main/       # 主程序：master/worker 进程模型
├── example/            # 演示站：静态网站 + API + 一键部署/测试脚本
│   ├── deploy.sh       # 一键部署（构建 → 启动 → 自检）
│   ├── test.sh         # 功能测试套件（53 项断言）
│   └── README.md       # 功能地图与使用指南
├── scripts/
│   ├── fetch-nginx.sh  # 下载 nginx 参考源码到 vendor/
│   ├── vm-setup.sh     # colima VM 内环境初始化（幂等）
│   ├── dev.sh          # 在 VM 内执行 cargo 命令的助手脚本
│   ├── ci.sh           # 本地 CI（build/test/clippy/fmt/release）
│   └── bench-m9.sh     # 基准压测（ab vs nginx，VM 内）
└── vendor/             # nginx 参考源码（gitignored）
```

## 快速开始

```bash
# 1. 启动 Linux VM（首次需先执行，见 docs/development.md）
colima start

# 2. 初始化 VM 内工具链（幂等）
scripts/vm-setup.sh

# 3. 在 VM 内构建
scripts/dev.sh build

# 4. 在 VM 内测试
scripts/dev.sh test
```

## 文档

- [开发路线图](docs/ROADMAP.md)
- [当前进度](docs/PROGRESS.md)
- [架构设计](docs/architecture.md)
- [开发环境与测试体系](docs/development.md)
- [用户手册](docs/user-guide.md)（指令参考 / 运维 / 已知偏差）
- [功能特性示例](docs/examples.md)（配置示例 + 验证命令）
- [演示站](example/README.md)（一键部署的完整示例网站 + API + 功能测试）
- [模块系统](docs/modules.md)（插件化组装：编写 / 增删 / nginx 对照映射）
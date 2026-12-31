# anginx

> 🌐 **English** (default): [README](README.md) | 中文

使用 **Rust + io_uring** 复刻 nginx 全部功能的异步 Web 服务器。

> **当前状态**：全部开发里程碑与长期 backlog 完成
> （模块插件化 / 流式架构 / h2c proxy_pass / USR2 升级链 / FastCGI
> 模块等）；Linux 内 746 测试全过。进度与偏差详见
> [docs/PROGRESS.md](docs/PROGRESS.zh.md) 与
> [docs/user-guide.md](docs/user-guide.zh.md) §8。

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
**所有脚本/测试/压测直接在 Linux 上运行**（cargo 原生，无中间层），
详见 `docs/development.md`。

## 目录结构

```
ioring_nginx/
├── Cargo.toml          # cargo workspace
├── LICENSE             # MIT 许可证
├── CONTRIBUTING.zh.md  # 贡献指南（英文默认版：CONTRIBUTING.md）
├── CLAUDE.md           # 开发指南与续作入口（AI/开发者必读；仅中文）
├── docs/
│   ├── ROADMAP.md      # 开发路线图（里程碑与候选任务池）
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
│   ├── ci.sh           # 本地 CI 流水线（fetch/fmt∥/test/clippy/release/打包∥冒烟）
│   └── bench-m9.sh     # 基准压测（ab vs nginx，Linux 直接运行）
├── logs/               # 运行时产物（默认配置 pid/日志；gitignored）
├── html/               # 运行时产物（默认配置静态根；gitignored）
└── vendor/             # nginx 参考源码（gitignored）
```

## 快速开始

```bash
# Linux 上直接构建与测试（需 Rust 工具链，见 docs/development.md）
cargo build --workspace
cargo test --workspace

# 或一键本地 CI
scripts/ci.sh
```

## 文档

> 每份文档均有中英双版（英文为默认）；`CLAUDE.md` 按设计仅中文版。

- [开发路线图](docs/ROADMAP.zh.md)
- [当前进度](docs/PROGRESS.zh.md)
- [架构设计](docs/architecture.zh.md)
- [开发环境与测试体系](docs/development.zh.md)
- [用户手册](docs/user-guide.zh.md)（指令参考 / 运维 / 已知偏差）
- [功能特性示例](docs/examples.zh.md)（配置示例 + 验证命令）
- [演示站](example/README.zh.md)（一键部署的完整示例网站 + API + 功能测试）
- [模块系统](docs/modules.zh.md)（插件化组装：编写 / 增删 / nginx 对照映射）
- [贡献指南](CONTRIBUTING.zh.md)
- [许可证](LICENSE)（MIT）

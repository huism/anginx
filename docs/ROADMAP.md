# 开发路线图

> 总体策略：自底向上，先打通"事件循环 → TCP → HTTP"主干，再逐层复刻 nginx 功能。
> 每个里程碑结束时：测试完备、文档更新、git 提交。

## M0 环境与骨架 ✅→🔄（进行中）

- [x] 调研环境，确定技术方案（Rust + io_uring + colima VM）
- [x] git 仓库初始化
- [x] nginx 参考源码下载（vendor/nginx-1.27.4）
- [x] 文档体系建立（CLAUDE.md / ROADMAP / PROGRESS / architecture / development）
- [ ] colima VM 安装与初始化（Rust 工具链、内核版本验证 ≥ 5.10）
- [ ] cargo workspace 骨架，VM 内 `cargo build` 通过
- [ ] `scripts/dev.sh` 开发助手脚本可用

## M1 核心基础设施

对照 nginx `src/core/` + `src/event/`：

- [ ] **buffer/chain**：`ngx-core` 中实现缓冲区与缓冲链（对照 `ngx_buf_t`、`ngx_chain_t`、`ngx_cycle.c` 的 buffer 管理）
- [ ] **日志系统**：error log / 级别（对照 `ngx_log.c`、`ngx_log.h` 的 NGX_LOG_DEBUG..NGX_LOG_ERR）
- [ ] **io_uring 事件循环**：`ngx-event` 中实现 Ring 封装（SQ/CQ 管理、批量提交、完成事件分发）
- [ ] **定时器**：io_uring timeout 或时间轮（对照 `ngx_timer.c` / `ngx_event_timer` 语义）
- [ ] **信号处理**：signalfd + io_uring（对照 `ngx_signal.c`：QUIT/TERM/HUP/USR1/USR2/WINCH）
- [ ] **配置解析骨架**：`ngx-conf` 实现 nginx 配置文件词法分析（对照 `ngx_conf_file.c`），支持 `worker_processes`、`events{}`、`http{}` 块
- [ ] 单元测试：buffer、timer、conf 词法

## M2 TCP 层

- [ ] listen socket 创建（对照 `ngx_listen.c`：reuseport、backlog）
- [ ] io_uring multi-shot accept（对照 `ngx_epoll` + `ngx_accept` 流程）
- [ ] 连接生命周期管理：read/write 异步 IO（对照 `ngx_connection_t`、`ngx_readv_chain`/`ngx_writev_chain`）
- [ ] TCP echo server 示例 + 集成测试（并发连接、大数据传输）

## M3 HTTP/1.1 基础

对照 nginx `src/http/ngx_http_request.c`：

- [ ] 请求解析：请求行、header（对照 `ngx_http_parse.c` 状态机思路）
- [ ] 响应构造：状态行、常见 header、Content-Length
- [ ] keepalive 连接复用
- [ ] chunked transfer encoding（发送/接收）
- [ ] 静态文件服务：`root`、`index`（对照 `ngx_http_static_module.c`）
- [ ] 虚拟主机：`server` / `server_name` / `listen`
- [ ] location 匹配（前缀匹配优先，对照 `ngx_http_core_module.c` location 树）
- [ ] 集成测试：curl 语义对齐（200/404/400/405/414 等错误页）

## M4 HTTP 进阶功能

- [ ] access log（`access_log` 指令、日志格式、缓冲写）
- [ ] range 请求（`ngx_http_ranges`）
- [ ] ETag / Last-Modified / 304
- [ ] gzip（可后置，用 flate2）
- [ ] autoindex、alias、try_files
- [ ] client_max_body_size、body 限制类指令
- [ ] 错误页（`error_page`）
- [ ] **里程碑出口：核心功能可运行 → 开始补充 CI（GitHub Actions：VM 内 build+test）**

## M5 反向代理与 upstream

对照 `src/http/modules/ngx_http_proxy_module.c`、`ngx_http_upstream*.c`：

- [ ] proxy_pass：请求转发、响应回传（流式）
- [ ] upstream 块：server 列表、负载均衡（round-robin 起步）
- [ ] proxy buffer、超时指令（proxy_connect_timeout 等）
- [ ] keepalive 到 upstream
- [ ] 集成测试：搭真实后端验证代理语义

## M6 TLS

- [ ] HTTPS：rustls 集成（`listen 443 ssl`、证书指令）
- [ ] SNI 虚拟主机
- [ ] HTTP/1.1 over TLS 集成测试

## M7 HTTP/2

- [ ] h2 帧层（对照 nginx `src/http/v2/`）：帧解析、流管理
- [ ] 多路复用、header 压缩（hpack）
- [ ] 与 HTTP/1.1 共存（ALPN 可后置）

## M8 进程模型与运维

对照 `src/os/unix/ngx_process_cycle.c`、`src/core/nginx.c`：

- [ ] master/worker fork 模型
- [ ] 信号控制：`reload`（HUP）、`reopen logs`（USR1）、`quit`（QUIT）、`stop`（TERM）
- [ ] pid 文件、平滑重启
- [ ] worker_connections、accept_mutex（或 io_uring 时代不需要，记录决策）

## M9 质量与性能

- [ ] CI 完善：lint、测试、构建产物
- [ ] 基准测试：与 nginx 1.27.4 对比（wrk/wrk2），记录报告
- [ ] 文档完善：用户手册（配置指令参考）、开发者文档

## 远期 backlog（不承诺时间）

- HTTP/3（quiche）
- sub_filter、concat 等第三方模块等价物
- 动态模块加载
- Windows/macOS 兼容后端（kqueue，仅开发用途）
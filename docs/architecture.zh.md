# 架构设计

> 🌐 **English** (default): [architecture](architecture.md) | 中文

> 本文档随开发演进。重大设计决策在此记录；对照 nginx 源码时注明文件路径。

## 总体思路

nginx 的架构：master/worker 多进程，每个 worker 内是单线程 epoll 事件循环 +
非阻塞连接状态机 + 模块化请求处理（`ngx_http_module` 链）。

本项目保留 nginx 的**逻辑分层**（配置 → 事件循环 → 连接 → 协议 → 模块），
但把 I/O 多路复用从 epoll 换成 **io_uring**，并做如下现代化调整：

1. **Rust 所有权模型**代替 nginx 的内存池/引用计数手工管理（ngx_pool、ngx_connection 引用计数）
2. **io_uring 全异步**：nginx 中"epoll 通知 + 非阻塞 read/write 重试"的模式，
   替换为 io_uring 的 SQE 提交/CQE 完成模式，减少系统调用与唤醒次数
3. 单线程事件循环起步（对应 nginx 单 worker 模型），多进程模型（master/worker）已引入

## crate 分层

```
ngx-main (bin)              main、进程模型、信号分发
    └── ngx-http            HTTP 协议与模块（依赖 ngx-event、ngx-core、ngx-conf）
            └── ngx-event   io_uring 事件循环、定时器、连接抽象
                    └── ngx-core    buffer/chain、日志、工具
ngx-conf（独立）             配置解析，被 bin 与 ngx-http 使用
```

依赖方向严格单向，禁止循环依赖。

## ngx-core：基础设施

对照 nginx `src/core/`：

| nginx | 本项目 | 说明 |
|---|---|---|
| `ngx_buf_t` | `ngx_core::buf::Buf` | 单段缓冲区（指针+长度+标志位） |
| `ngx_chain_t` | `ngx_core::buf::Chain` | 缓冲链（侵入式链表 → Rust 用 `Vec`/链表结构） |
| `ngx_pool_t` | 暂不实现 | Rust 分配器替代；大对象用 `Bytes`/自管 arena（后续决策） |
| `ngx_log.c` | `ngx_core::log` | 级别 DEBUG/NOTICE/WARN/ERR，对照 `ngx_log.h` |
| `ngx_list_t` | `ngx_core::list` | 按需实现（header 列表等场景出现时） |

## ngx-event：io_uring 事件循环

核心设计（细节随开发细化）：

```text
EventLoop
├── Ring (io_uring fd)          # io_uring_setup，SQ/CQ mmap
├── 操作注册表                   # user_data → 回调/任务句柄
├── 定时器                        # io_uring IORING_OP_TIMEOUT 或时间轮（决策：per-task TIMEOUT）
└── 信号                          # signalfd 注册进 ring，对照 ngx_signal.c 信号集
```

关键 io_uring 用法规划：

| nginx 行为 | io_uring 方案 |
|---|---|
| epoll 监听 listen fd（`ngx_epoll_add_event`） | `IORING_OP_ACCEPT` multi-shot，一个 SQE 常驻 |
| 连接读事件 | `IORING_OP_READ`（或 readv：`IORING_OP_READV` 对应 `ngx_readv_chain`） |
| 连接写事件（写缓冲未写完挂 EV_WRITE） | `IORING_OP_WRITE`/`WRITEV`，完成即清理，无需边沿触发状态机 |
| 定时器（`ngx_add_timer`） | `IORING_OP_TIMEOUT` 每连接一个可取消 SQE，或集中时间轮 |
| epoll_wait 主循环 | `io_uring_submit_and_wait`（CQE 收割） |

- `user_data` 用 `Arc<...>` 指针或索引表映射回任务对象
- 事件循环单线程；worker 多进程模型每 worker 一个 Ring
- crate 选择：优先评估 `io-uring` crate（低层绑定）；若其维护状态不佳，
  则直接 `libc::syscall(SYS_io_uring_setup, ...)` 自写绑定（记录决策）

## ngx-conf：配置解析

对照 nginx `src/core/ngx_conf_file.c`、`ngx_conf_module.c`：

- 词法：token 流（`{`、`}`、`;`、引号字符串、`#` 注释），对照 `ngx_conf_read_token`
- 语法：指令 = 名字 + 参数列表 + 块（可选），注册表模式对照 `ngx_command_t`
- 输出：树状 `Conf` 结构，由上层（http/core）解释成语义对象
- `include`、环境变量展开（`ngx_conf_file.c` 的 `$VAR`）按需实现

## ngx-http：HTTP 层

对照 nginx `src/http/`：

- 解析状态机：对照 `ngx_http_parse.c`（`ngx_http_process_request_line`、
  `ngx_http_process_request_headers`）；Rust 中倾向用更声明式的解析器组合，
  但**语义必须对齐** nginx（含边界情况：坏请求 400、header 过大 494 等）
- 请求处理阶段：nginx 11 phase 取实义子集——PreAccess/Access/Content
  三阶段 + 输出过滤器链 + LOG 链（决策记录见 `docs/modules.md` 偏差 D4）
- 模块系统（插件化组装）：`ngx_module_t`/`ngx_http_module_t` → Rust
  trait `HttpModule`；`ngx_command_t` → `CommandDef` + `apply_command`；
  `ngx_modules[]`（auto/modules）→ `ModuleRegistry` + `default_modules()`。
  增删模块即增删功能：指令可用性（`parse_http_with` 注册表分派，未知
  指令报错）与阶段行为随注册表变化。详见 `docs/modules.md`

## TCP 层设计（listen / accept / connection）

对照 nginx `src/core/ngx_connection.c`、`src/event/ngx_event_accept.c`：

### listener（对照 `ngx_create_listen`/`ngx_open_listen`）

- `socket(AF_INET/AF_INET6, SOCK_STREAM)` + `SO_REUSEADDR`（+ `SO_REUSEPORT` 可选，
  对照 `reuseport` 指令）
- `bind` + `listen(backlog)`（对照 `NGX_LISTEN_BACKLOG = 511`）
- 非阻塞模式（对照 nginx `ngx_nonblocking`；io_uring 下非严格必需，保持语义一致）
- 类型：`Listener { fd, addr: SocketAddr }`

### accept（对照 `ngx_event_accept`）—— **决策变更：single-shot 链式**

原计划 `IORING_OP_ACCEPT` multi-shot（内核 ≥ 5.19 常驻 SQE），
**实证后改为 single-shot + 完成后重注册（链式）**。

**坑记录（2026-12-27，kernel 6.8.0-117-generic 实证）**：
内核 6.8 的 `io_accept_prep`（io_uring/net.c）改变了 SQE ABI——
multishot 标志从 `sqe->accept_flags` 移到 `sqe->ioprio`，
`accept_flags` 改为只承载 socket 标志（`SOCK_CLOEXEC|SOCK_NONBLOCK`）。
而 **io-uring crate 0.7.x 与 liburing 2.5 仍按旧 ABI** 把 MULTISHOT
写入 accept_flags → 内核校验 `accept_flags & ~(SOCK_CLOEXEC|SOCK_NONBLOCK)`
命中 → **-EINVAL**（纯 liburing C 程序复现，排除 Rust 层因素）。

single-shot 布局两代 ABI 一致、跨内核版本稳定；代价是每连接多一次
SQE push（io_uring 批量提交摊薄系统调用）。基准测试时评估
crate 适配 multishot 后切回。

其余设计不变：
- CQE `res` = 新连接 fd；peer 地址经 `getpeername(fd)` 逐连接获取
  （规避共享 addr 缓冲的覆盖竞争，即使回到 multi-shot 也建议此法）
- accept 后：`TCP_NODELAY`（对照 nginx `tcp_nodelay` 默认 on）→
  构造 Connection → 注册首个 Read SQE → 重注册下一个 accept SQE
- accept 错误（对照 ngx_event_accept 错误分支）：瞬态 errno
  （EAGAIN/ECONNABORTED/ENOBUFS/EINTR/EMFILE/ENFILE）→ 暂停接受 +
  心跳 tick 延迟重注册（500ms 退避——对照 accept_mutex_delay 定时
  器语义；避免 fd 耗尽时忙轮询或静默失聪）；其余 errno → 禁用该
  listener（对照 ngx_disable_accept_events）

### connection（对照 `ngx_connection_t`）

- `Connection { fd, peer: SocketAddr, state, read: ReadChain, write: Chain }`
- 状态：`Reading / Writing / Closed`（对照 nginx read/write handler 切换）
- **read 完成**：`res > 0` → 数据入 ReadChain → 上层回调；
  `res == 0` → 对端关闭（对照 nginx `ngx_event_closed`）；
  `res < 0` → 错误关闭（对照 `ngx_connection_error`）
- **write 完成**：`res == len` → 完成；`res < len` → 部分写，余量重提交
  （对照 `ngx_writev_chain` 循环；io_uring 下无需 nginx 的 EV_WRITE 挂接状态机）
- 生命周期：Rust 所有权管理（对照 nginx `ngx_free_connection`/`ngx_close_connection`
  的引用计数与延迟关闭——当前直接关闭，deferred close 语义需要时再引入）

### user_data cookie 方案（关键设计）

每个在途 SQE 需映射回任务对象。方案：**slab 分配器**
（`Vec<Option<Arc<...>>>`，cookie = 索引），完成事件按 cookie 取回任务、
回调后可归还或销毁。对照 nginx 用指针直存 epoll_data——Rust 用索引表替代
原始指针（安全且可调试）。

### 验证目标：echo server

- bin 示例：解析 `listen` 指令 → Listener → accept → read → write 回显
- 集成测试（Linux 内）：
  1. 单客户端回显往返
  2. 并发多客户端（≥ 100 连接）
  3. 大数据传输（> 64KB，验证多段读写与部分写重提交）
  4. 客户端半关闭/全关闭语义

## 测试策略

- 单元测试：纯逻辑（buffer、conf 词法、HTTP 解析状态机）覆盖率优先
- 集成测试：启动真实 server（随机端口），用 std::net / reqwest 客户端验证
- 所有测试在 Linux 内直接运行；CI workflow 用 GitHub Actions runner
- 与 nginx 行为对齐测试：同一请求打 nginx 与本项目，比对状态行/关键 header

## 已定决策记录

| 日期 | 决策 | 依据 |
|---|---|---|
| 2026-12-27 | 使用 `io-uring` crate（tokio-rs/io-uring 低层绑定，v0.7.x） | 官方维护、活跃更新（2026-11）、8400 万下载；tokio-uring 已停更（2024）且我们不用 tokio 调度器 |
| 2026-12-27 | buffer 数据用 `bytes::Bytes`，chain 用 `Vec<Buf>` 而非侵入式链表 | Rust 安全优先；io_uring READV/WRITEV 天然接受 iovec 数组，Vec 表示链可直接转换；nginx 侵入式链表是其 C 内存管理的产物，非功能必需 |
| 2026-12-27 | 不复刻 ngx_buf_t 的标志位（temporary/memory/buffered 等） | 这些是 C 内存池管理的实现细节；Rust 所有权 + Chain 结构本身表达链终止语义。用户可见行为（读写、分块、filter 链）保持对齐 |

| 2026-12-27 | accept 用 single-shot 链式（弃 multi-shot） | kernel 6.8 ABI 变更 + crate/liburing 未适配，见上文坑记录 |
| 2026-12-27 | CQE 处理"take-out-modify-reinsert"模式 | 旧 cookie 世代+1 自动失效，防迟到 CQE 误命中；配合 slab 世代机制 |
| 2026-12-27 | read_buf 用 UnsafeCell + no-alias 纪律 | SQE 需要 *mut；状态机保证在途期间无人访问；单线程事件循环（与 nginx worker 同构） |
| 2026-12-27 | Connection 手动 impl Send/Sync（thread confinement） | slab 中 Arc<Connection> 需 Send；对象移入事件循环线程后不再跨线程共享 |
| 2026-12-27 | master 无事件循环（阻塞 signalfd 读，对照 sigsuspend）；worker 各自独立 io_uring（fork 后创建） | master 仅编排（bind/pid/fork/信号）无 I/O；io_uring fd 不跨 fork 共享（内核绑定创建进程） |
| 2026-12-27 | accept_mutex 不需要；worker_connections ~~不强制~~ **已强制** | single-shot 链式 accept + 多 worker 共享同一 listen fd（master fork 前绑定），内核 io_uring 唤醒自然分发、无惊群；限额已实现（缺省 1024，对照 ngx_get_connection） |
| 2026-12-27 | ~~前台运行~~ **-d daemon 已实现**；-g 留偏差 | 对照 ngx_daemon 双 fork/setsid/stdio 重定向；bind 错误在 daemon 内静默退出（偏差） |
| 2026-12-27 | worker 仅"非停止期干净退出"respawn（对照 NGX_PROCESS_RESPAWN 无条件重生——偏差） | 防崩溃循环；非零退出/信号崩溃记 error 不重生 |
| 2026-12-28 | h2 proxy：独立 slab 流任务（Task::H2Stream）承载按流上游状态机 | HttpConn 所有权墙（同一 fd 不能双 slab 条目变更）；H2Shared 单活跃流 + 排队串行；单写者纪律：lead_frames SETTINGS 先行通道（RFC 7540 §6.5）+ busy 期 pending_frames 代刷。偏差：仅 h2c、无池复用、同步 resolve |
| 2026-12-28 | USR2：execv 经 std Command::exec + NGINX 环境继承 listen fd | 对照 ngx_exec_new_binary/ngx_add_inherited_sockets；不重绑（新旧代共享 open file description）；execv 手动构造 argv 曾致 EFAULT（OsStr::as_bytes 无 NUL 终止符） |
| 2026-12-30 | FastCGI 中继：专用 `FastcgiSession` slab 状态机（Connecting → Sending → Reading）对照 `ProxySession` 模式；响应全量缓冲、END_REQUEST 时组装 | v1 范围决策——缓冲组装保持记录扫描器简单，且 gzip 过滤器链无需改动即可生效；状态推断对照 ngx_http_fastcgi_process_header（状态行 → `Status:` 头 → Location→302 → 200；`Status`/`X-Accel-*` 对客户端隐藏）。偏差（user-guide §8）：仅 HTTP/1.1 客户端、无流式中继。会话 41–42 已落地（此前延后）：`fastcgi_index`（脚本尾 '/' 追加）、`fastcgi_*_timeout` 指令（分阶段，缺省 60s）、变量 `fastcgi_param` 值（请求期展开）、unix socket 目标（`fastcgi_pass unix:/path`）与 `fastcgi_keep_conn` + 专用响应端连接池（单目标复用——相对 nginx 的增强，nginx 将缓存保留给上游组；干净 END_REQUEST 将连接回入池、下一请求跳过 connect 阶段弹出复用、`MSG_PEEK` 存活探测于复用前丢弃陈旧连接） |
| 2026-12-31 | FastCGI 流式中继（余留 C1）——设计记录（会话 42）、**实现已落地（会话 43，分支 `feat/fastcgi-streaming`）** | v1 FastCGI 范围将每响应缓冲至 END_REQUEST（大 PHP body 完成前驻留 worker 内存）；nginx 增量中继。已记录设计（[`fastcgi-streaming.zh.md`](fastcgi-streaming.zh.md)）镜像代理流式中继，实现依此落地：对 FastCGI STDOUT 流的增量头部解析（`HeadParser`——可选状态行 / php-fpm `Status:` 头形态，即时校验 + 对缓冲路径的严格等价守卫）+ 复用 `StreamFraming`/`ChunkDecoder`/`stream_frame_buf`/`body_framing` + END_REQUEST 键控终止（框架完成安全阀：长度足量 / chunked 终止块的 body 无需等待迟到的 END_REQUEST 即 finalize）+ `fastcgi_gzip_applies` 缓冲回落 + 流收尾时 keep_conn 回池（干净 END_REQUEST 门）。仅 HTTP/1.x；h2 仍 501。经 vendor/nginx-1.27.4 + anginx 架构调研；FastCGI 特有关键在于 php-fpm `Status:` 头的延迟状态推断（异于代理的干净状态行）+ 转发集剥离 `Status:` 头。实现记录 + 验证：设计文档 §8 |
| 2026-12-31 | FastCGI h2 客户端——流任务携带**后端枚举**（`H2Up { Proxy, Fastcgi }`；任务更名 `H2UpstreamStream`）而非平行 fastcgi 任务类型（会话 44，分支 `feat/h2-fastcgi`） | nginx 无任何协议相关 FastCGI 代码（模块是共享 upstream 机制上的协议无关 CONTENT 处理器）；h2 侧需在流任务内承载同一中继。h2 线级管线（窗口门控、lead/pending 帧、单写者客户端写（含 TLS）、停泊/唤醒、失败路径、队列续行）后端无关——平行任务将复制它，且优先队列无论如何需要逐元素后端判别项（nginx 经同一棵树调度代理与 fastcgi 流）。上游机制在读 CQE + 回池处按后端分支；中继原样复用 HTTP/1 fastcgi 原语（`fastcgi_stream_advance` / `HeadParser` / `RecordScanner`）；缓冲回落经同一门控漏斗以合成 Length 态发射。设计 + 实现记录：[`h2-fastcgi.zh.md`](h2-fastcgi.zh.md) |
| 2026-12-31 | sub_filter × 流式中继——三处流式资格判定（fastcgi h1/h2、代理）检查 sub_filter 适用性，且 `sub_filter_filter` 在替换激活时清除框架/验证头（会话 45，分支 `fix/subfilter-streaming-gate`） | 流式中继将 body 块直写客户端、绕过响应过滤链——激活的 sub_filter 替换在 nginx 有状态 sub body filter（vendor ngx_http_sub_filter_module.c：`ctx->in` 累积 + busy 尾）亦替换流式 body 的场景被静默跳过。资格判定现镜像 gzip 门先例（GET + 生效替换非空 + content-type 对 `sub_filter_types` 匹配），激活替换时改走缓冲路径；头部清除对照 ngx_http_sub_header_filter（Content-Length / Last-Modified / ETag 丢弃——变长改写不得遗留陈旧框架/验证头；serialize 按最终体长重新派生）。anginx 缓冲回落为设计选择，与既有 gzip 门一致 |

## 未决问题（随开发记录决策）

| 问题 | 状态 | 决策 |
|---|---|---|
| 定时器：per-conn TIMEOUT op vs 时间轮 | **已决** | per-task IORING_OP_TIMEOUT + TimeoutRemove |
| phase engine 是否复刻 | **已决** | PreAccess/Access/Content 三阶段 + 过滤器链 + LOG 链（docs/modules.md D4） |
| 日志时间戳：UTC（手写 civil-from-days）vs 引入 chrono 对齐 nginx localtime | 未决 | 当前先 UTC（access log combined 时间戳为 UTC +0000） |
| multishot accept 何时切回 | 未决 | 待 crate 适配 kernel 6.8+ ABI 或自构造 SQE（基准测试未触发切回需求） |
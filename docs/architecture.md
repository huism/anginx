# 架构设计

> 本文档随开发演进。重大设计决策在此记录；对照 nginx 源码时注明文件路径。

## 总体思路

nginx 的架构：master/worker 多进程，每个 worker 内是单线程 epoll 事件循环 +
非阻塞连接状态机 + 模块化请求处理（`ngx_http_module` 链）。

本项目保留 nginx 的**逻辑分层**（配置 → 事件循环 → 连接 → 协议 → 模块），
但把 I/O 多路复用从 epoll 换成 **io_uring**，并做如下现代化调整：

1. **Rust 所有权模型**代替 nginx 的内存池/引用计数手工管理（ngx_pool、ngx_connection 引用计数）
2. **io_uring 全异步**：nginx 中"epoll 通知 + 非阻塞 read/write 重试"的模式，
   替换为 io_uring 的 SQE 提交/CQE 完成模式，减少系统调用与唤醒次数
3. 单线程事件循环起步（对应 nginx 单 worker 模型），多进程模型（master/worker）在 M8 引入

## crate 分层

```
ioring-nginx (bin)          main、进程模型、信号分发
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
| `ngx_chain_t` | `ngx_core::buf::Chain` | 缓冲链（侵入式链表 → Rust 用 `Vec`/链表结构，M1 定稿） |
| `ngx_pool_t` | 暂不实现 | Rust 分配器替代；大对象用 `Bytes`/自管 arena（后续决策） |
| `ngx_log.c` | `ngx_core::log` | 级别 DEBUG/NOTICE/WARN/ERR，对照 `ngx_log.h` |
| `ngx_list_t` | `ngx_core::list` | 按需实现（header 列表等场景出现时） |

## ngx-event：io_uring 事件循环

核心设计（M1 实现，细节随开发细化）：

```text
EventLoop
├── Ring (io_uring fd)          # io_uring_setup，SQ/CQ mmap
├── 操作注册表                   # user_data → 回调/任务句柄
├── 定时器                        # io_uring IORING_OP_TIMEOUT 或时间轮（M1 决策）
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
- 事件循环单线程；worker 多进程模型（M8）每 worker 一个 Ring
- crate 选择：优先评估 `io-uring` crate（低层绑定）；若其维护状态不佳，
  则直接 `libc::syscall(SYS_io_uring_setup, ...)` 自写绑定（记录决策）

## ngx-conf：配置解析

对照 nginx `src/core/ngx_conf_file.c`、`ngx_conf_module.c`：

- 词法：token 流（`{`、`}`、`;`、引号字符串、`#` 注释），对照 `ngx_conf_read_token`
- 语法：指令 = 名字 + 参数列表 + 块（可选），注册表模式对照 `ngx_command_t`
- 输出：树状 `Conf` 结构，由上层（http/core）解释成语义对象
- `include`、环境变量展开（`ngx_conf_file.c` 的 `$VAR`）按需实现

## ngx-http：HTTP 层（M3 起）

对照 nginx `src/http/`：

- 解析状态机：对照 `ngx_http_parse.c`（`ngx_http_process_request_line`、
  `ngx_http_process_request_headers`）；Rust 中倾向用更声明式的解析器组合，
  但**语义必须对齐** nginx（含边界情况：坏请求 400、header 过大 494 等）
- 请求处理阶段：nginx 的 11 个 phase（`ngx_http_phase_engine_t`）是否复刻，M3 时决策
  （简化方案：先实现 请求行→header→location 匹配→handler 的直线流程）
- 模块系统：nginx `ngx_http_module_t` 回调集 → Rust trait `HttpModule`

## M2 设计：TCP 层（listen / accept / connection）

对照 nginx `src/core/ngx_connection.c`、`src/event/ngx_event_accept.c`：

### listener（对照 `ngx_create_listen`/`ngx_open_listen`）

- `socket(AF_INET/AF_INET6, SOCK_STREAM)` + `SO_REUSEADDR`（+ `SO_REUSEPORT` 可选，
  对照 `reuseport` 指令）
- `bind` + `listen(backlog)`（对照 `NGX_LISTEN_BACKLOG = 511`）
- 非阻塞模式（对照 nginx `ngx_nonblocking`；io_uring 下非严格必需，保持语义一致）
- 类型：`Listener { fd, addr: SocketAddr }`

### accept（对照 `ngx_event_accept`）

- **`IORING_OP_ACCEPT` multi-shot**（内核 ≥ 5.19）：每个 listen fd 一个常驻 SQE，
  内核自动重新挂载；CQE `res` = 新连接 fd，addr 缓冲区收到 peer 地址
- 对照 nginx 的差异：nginx 需 epoll 边沿触发 + `accept4` 循环排空 accept queue；
  multi-shot 由内核维护队列排空，用户态零额外系统调用
- accept 后：`TCP_NODELAY`（对照 `ngx_event_accept` 中 nodelay 逻辑，
  nginx 由 `tcp_nodelay` 指令控制）→ 构造 Connection → 注册首个 Read SQE
- listen fd 关闭时 multi-shot accept 自然终止（CQE 报错），对照 nginx close listen

### connection（对照 `ngx_connection_t`）

- `Connection { fd, peer: SocketAddr, state, read: ReadChain, write: Chain }`
- 状态：`Reading / Writing / Closed`（对照 nginx read/write handler 切换）
- **read 完成**：`res > 0` → 数据入 ReadChain → 上层回调；
  `res == 0` → 对端关闭（对照 nginx `ngx_event_closed`）；
  `res < 0` → 错误关闭（对照 `ngx_connection_error`）
- **write 完成**：`res == len` → 完成；`res < len` → 部分写，余量重提交
  （对照 `ngx_writev_chain` 循环；io_uring 下无需 nginx 的 EV_WRITE 挂接状态机）
- 生命周期：Rust 所有权管理（对照 nginx `ngx_free_connection`/`ngx_close_connection`
  的引用计数与延迟关闭——M2 先直接关闭，deferred close 语义需要时再引入）

### user_data cookie 方案（M2 关键设计）

每个在途 SQE 需映射回任务对象。方案：**slab 分配器**
（`Vec<Option<Arc<...>>>`，cookie = 索引），完成事件按 cookie 取回任务、
回调后可归还或销毁。对照 nginx 用指针直存 epoll_data——Rust 用索引表替代
原始指针（安全且可调试）。

### M2 验证目标：echo server

- bin 示例：解析 `listen` 指令 → Listener → accept → read → write 回显
- 集成测试（VM 内）：
  1. 单客户端回显往返
  2. 并发多客户端（≥ 100 连接）
  3. 大数据传输（> 64KB，验证多段读写与部分写重提交）
  4. 客户端半关闭/全关闭语义

## 测试策略

- 单元测试：纯逻辑（buffer、conf 词法、HTTP 解析状态机）覆盖率优先
- 集成测试：启动真实 server（随机端口），用 std::net / reqwest 客户端验证
- 所有测试在 colima VM（Linux）内运行；CI 阶段（M4 后）用 GitHub Actions runner
- 与 nginx 行为对齐测试：同一请求打 nginx 与本项目，比对状态行/关键 header

## 已定决策记录

| 日期 | 决策 | 依据 |
|---|---|---|
| 2026-12-27 | 使用 `io-uring` crate（tokio-rs/io-uring 低层绑定，v0.7.x） | 官方维护、活跃更新（2026-11）、8400 万下载；tokio-uring 已停更（2024）且我们不用 tokio 调度器 |
| 2026-12-27 | buffer 数据用 `bytes::Bytes`，chain 用 `Vec<Buf>` 而非侵入式链表 | Rust 安全优先；io_uring READV/WRITEV 天然接受 iovec 数组，Vec 表示链可直接转换；nginx 侵入式链表是其 C 内存管理的产物，非功能必需 |
| 2026-12-27 | 不复刻 ngx_buf_t 的标志位（temporary/memory/buffered 等） | 这些是 C 内存池管理的实现细节；Rust 所有权 + Chain 结构本身表达链终止语义。用户可见行为（读写、分块、filter 链）保持对齐 |

## 未决问题（随开发记录决策）

| 问题 | 状态 | 决策 |
|---|---|---|
| 定时器：per-conn TIMEOUT op vs 时间轮 | 未决 | M1 |
| phase engine 是否复刻 | 未决 | M3 |
| 日志时间戳：UTC（手写 civil-from-days）vs 引入 chrono 对齐 nginx localtime | 未决 | M1 先 UTC |
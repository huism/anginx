# FastCGI 中继的 HTTP/2 客户端支持

> 🌐 **English** (default): [h2-fastcgi](h2-fastcgi.md) | 中文

> **状态**：调研 + 设计记录于 2026-12-31（会话 44）；**实现已落地
> 2026-12-31（会话 44，分支 `feat/h2-fastcgi`）**——实现记录（§7）
> 收录构建期发现与验证结果。经 `vendor/nginx-1.27.4`
> （`ngx_http_fastcgi_module.c`、`ngx_http_upstream.c` 头部表、
> `ngx_http_v2.c` / `ngx_http_v2_filter_module.c`）与 anginx h2
> 流任务架构调研。所有锚点为撰写时树（main @ 会话 43 合并，
> 69d37b4）上的 `file:line`；编辑前若树已移动需重新定位。

## 1. 背景与目标

FastCGI 中继服务 HTTP/1.x 客户端；h2 客户端命中 `fastcgi_pass`
location 得到 **501**（`crates/ngx-http/src/http_server.rs`
`serve_h2_request` 的 `PhaseOutcome::Fastcgi` 臂——"h2 流任务中继
扩展延后"）。这是 FastCGI v1 的最后余留（问题台账："FastCGI v1
范围余留——h2 客户端支持"第 2 项）。

nginx **没有任何协议相关的 FastCGI 代码**：`ngx_http_fastcgi_handler`
（`vendor/nginx-1.27.4/src/http/modules/ngx_http_fastcgi_module.c:681`）
是 CONTENT 阶段处理器，填充共享 `ngx_http_upstream` 机制
（`u->create_request` / `u->process_header` / `u->recreate_request`
回调，`:724-726`），对 HTTP/1 与 HTTP/2 客户端运行完全一致——h2
模块创建请求、阶段引擎分发同一处理器、v2 输出路径将响应序列化为
HEADERS/DATA 帧。**目标**：让 h2 客户端的 `fastcgi_pass` 请求在 h2
流任务内运行同一 FastCGI 管线，以 h2 帧中继响应——合格响应流式
（会话 43 对齐）、其余缓冲——并应用 h2 线规（头部过滤、窗口门控）。

## 2. 调研结论

### 2.1 nginx：fastcgi 在 upstream 层协议无关

- `ngx_http_fastcgi_handler` → `ngx_http_upstream_init_request` +
  模块回调；模块内无任何 h2 分支。
- h2 侧完全在 `ngx_http_v2.c`（流 → 请求 → 阶段引擎）+
  `ngx_http_v2_filter_module.c`（响应序列化）——anginx 的 h2
  连接/流任务机制已镜像两者。

### 2.2 nginx：h2 下的响应头部语义

upstream 头部表（`ngx_http_upstream.c`
`ngx_http_upstream_headers_in[]`，约 `:199-330`）决定上游响应哪些
头部进入 `r->headers_out`：

| 上游头部 | 处理 | 复制到 headers_out |
|---|---|---|
| `Connection` | `process_connection` | **从不**（`ignore_header_line`） |
| `Keep-Alive` | 忽略 | **从不** |
| `Transfer-Encoding` | `process_transfer_encoding`（chunked 标志；CL+TE 同现 → INVALID_HEADER，`:5240`） | **从不** |
| `Content-Length` | `process_content_length`（→ `content_length_n`） | **从不**——由头部过滤器从 `content_length_n` 重发 |
| `Status` | fastcgi：经 `ngx_http_fastcgi_hide_headers[]` 隐藏（`ngx_http_fastcgi_module.c:648`） | 从不 |
| 其余（Content-Type、ETag 等） | 逐条处理器 | 复制 |

v2 头部过滤器（`ngx_http_v2_filter_module.c`
`ngx_http_v2_header_filter`，`:101`）将 `headers_out`（跳过
`hash == 0` 条目）序列化为 HPACK 并**终止头部过滤链**（从不调用
`ngx_http_next_header_filter`）。推论：

- chunked 过滤器在注册序中位于 v2 **之下**（`auto/modules` "the
  filter order is important"：write → header → chunked → v2 → … →
  gzip → … → headers），因此 h2 下**从不运行**——`Transfer-Encoding`
  永不抵达 h2 客户端；未知长度上游体为 END_STREAM 收尾的 DATA 帧。
- gzip 过滤器位于 v2 **之上**（后注册 → 先运行），故压缩仍适用于
  h2 下的代理/fastcgi 响应（v2 过滤器读取 `r->gzip_vary`）。
- `Content-Length` 仅在 `content_length_n >= 0` 时发出
  （`ngx_http_v2_header_filter` 的显式 CL 推送）——chunked 上游响应
  不带 CL。

### 2.3 anginx：h2 流任务机制（勘察）

- `H2Shared`（`http_server.rs:272`）：连接级共享状态——单活动流
  `busy`/`active`、优先 `queue`、延迟帧缓冲（`lead_frames` = 首喂
  SETTINGS、`pending_frames`）、TLS 会话、发送窗口镜像
  （`win_conn`/`win_stream` + `relay_spent_*` 真值吸收计数）、
  `win_blocked` + `wake_cookie`（停泊/唤醒）、`abort`（RST / 连接
  关闭）。
- `H2Op`（`:454`）：Connect / UpstreamWrite / UpstreamRead /
  ClientWrite / WindowWait / WriteWait——流任务操作状态机。
- `H2ProxyStream`（`:477`）：流任务——`Box<ProxySession>` 上游 +
  h2 线态（`hdr_sent`、`dead`、`out_pending`、`relay_hold`、
  `end_stream_sent` 等）。
- `H2Queued`（`:437`）/ `H2ReqOutcome`（`:419`）/ `dispatch_h2_proxy`
  （`:4621`）：队列元素、服务阶段产物、busy/队列分发（共享装配 +
  `ensure_stream_window`）。
- `spawn_h2_stream`（`:4677`）→ 目标解析 → 异步 DNS →
  `spawn_h2_stream_connect`（`:4794`，池复用 / 新套接字）→
  `spawn_h2_stream_ready`（`:4980`，任务装配 + 首个 SQE）。
- `on_h2_stream`（`:5425`）：CQE 分发——Connect（failover）、
  UpstreamWrite、UpstreamRead（`proxy_parse` → Complete 快路径 /
  `h2_init_framing` → `stream_advance` → `h2_append_data_frames`）、
  WindowWait / WriteWait / ClientWrite（EAGAIN → POLLOUT、延迟帧
  冲刷、停泊检查、收尾判定）。
- 线级助手：`h2_fail`/`h2_fail_wa`（`:5089`/`:5097`——HEADERS 前
  错误帧、之后 RST）、`h2_error_frames_resp`（`:5049`）、
  `h2_init_framing`（`:5177`）、`h2_append_data_frames`（`:5242`——
  窗口门控 DATA 发射、≤16384 分块、`relay_hold` 停泊、END_STREAM
  随末块、零长终止 DATA）、`h2_resume_or_park`（`:5972`）、
  `h2_park_window_wait`（`:5997`）、`h2_begin_client_write`（`:6007`）、
  `register_h2_client_write`（`:5881`，TLS 加密遍）、
  `push_h2_client_write_sqe`（`:5940`）、`h2_stream_complete`
  （`:5324`——LOG 阶段 + busy 释放 + 队列续行 + upstream 回池）。
- 期限：`DeadlineKind::H2Connect/H2Send/H2Read` 按任务 `op` 校验
  （`fire_deadline`，`:2565-2573`）——op 属任务级、后端无关。
- 分发器：`Task::H2Stream` → `Action::H2Stream` → `on_h2_stream`
  （`:2626`/`:2677`）——任务内后端枚举不为其带来变化。

### 2.4 anginx：HTTP/1 FastCGI 管线（中继模板）

会话 43 在 HTTP/1 连接路径落地流式中继；每件均为会话基
（接受 `&mut FastcgiSession`）、可从流任务复用：

- `FastcgiSession`（`:959`）：sockaddr/sa_len/fd/phase/read_buf/
  req_buf/req_off/scanner（`RecordScanner`）/timeouts/pool_key/head
  （`HeadParser`）/stream（`FastcgiStreamState`）。
- `start_fastcgi`（`:7651`）：`FastcgiTarget::parse`（IP 字面量 TCP
  或 `unix:/path`——配置期校验、无 DNS）→
  `build_request(params, body, keep_conn)` → 池复用
  （`pop_live_fastcgi_conn`）/ 新套接字 → connect → 发送。
- `on_fastcgi_read`（`:7995`）：流式臂（scanner 喂入 → END_REQUEST
  闩锁 → `fastcgi_stream_advance` → 客户端写 → ping-pong）+ 缓冲臂
  （`scanner.finished()` → 回池 + `finish_fastcgi`；否则
  `head.feed` → 合格 → `fastcgi_stream_start`）。
- `fastcgi_stream_eligible`（`:8224`）：框架携字节 + 非 0.9 +
  `!fastcgi_gzip_applies`。
- `fastcgi_stream_advance`（`:8305`）：逐框架提取 →
  `Ok(terminal)` / `Err(malformed)`；END_REQUEST 键控终止 + 框架
  完成安全阀。
- `fastcgi_stream_start`（`:8362`）：头部 → 客户端响应头
  （`filter_response_headers` + 规范 TE/CL 推送）+ 框架初始化 +
  首批 advance。
- 回池：干净 END_REQUEST 门（`fastcgi_stream_finalize`，`:8517`）。
- 阶段引擎本已协议无关：`fastcgi_content_handler`
  （`modules/builtin.rs:1583`）从 `PhaseCtx`（req/server/loc/root）
  构建 `FastcgiPlan`——h2 路径对合成的 h2 请求运行相同阶段
  （`serve_h2_request`），故计划（含 `SERVER_PROTOCOL` =
  `HTTP/2.0` 的参数、来自 h2 头部的 CONTENT_LENGTH、用户参数、
  超时、keep_conn）现成抵达。

### 2.5 当前的 501 门

`serve_h2_request`（`:3915-3935`）：`PhaseOutcome::Proxy` →
`H2ReqOutcome::Proxy`（流任务接管）；`PhaseOutcome::Fastcgi(_)` →
`error_page(version, 501, keep_alive)`。

## 3. 设计决策

### D1. 既有流任务内的后端枚举（而非平行任务类型）

h2 线级管线——窗口门控、lead/pending 帧消化、单写者客户端写
（含 TLS）、停泊/唤醒、失败路径（错误帧 vs RST）、队列续行——
**后端无关**（`h2_append_data_frames`、`h2_begin_client_write`、
`register_h2_client_write`、`push_h2_client_write_sqe`、
`h2_resume_or_park`、`h2_park_window_wait`、`h2_fail*`、
ClientWrite/WriteWait/WindowWait 臂与完成前缀合计约 450 行）。平行
`H2FastcgiStream` 任务类型要么全部复制、要么需要沉重 trait 机制；
且优先队列本就 Need 后端判别项（nginx 经同一棵流树调度代理与
fastcgi 流）。

决策：流任务携带 `backend: H2Up`：

```rust
enum H2Up {
    Proxy(Box<ProxySession>),
    Fastcgi(Box<FastcgiSession>),
}
```

`H2ProxyStream` 更名为 `H2UpstreamStream`（名称不得自称仅代理）。
`Task::H2Stream`、`Action::H2Stream`、`on_h2_stream`、`register_h2_*`、
`h2_*` 助手保持（本已通用的）名称。`H2Queued` 增益
`backend: H2Backend`（计划侧判别项：
`Proxy { pass, upstream_uri, timeouts, retry }` /
`Fastcgi(FastcgiPlan)`）；`H2ReqOutcome` 增益 `Fastcgi` 变体；
`dispatch_h2_proxy` 泛化为 `dispatch_h2`。期限种类与分发器不动
（校验基于 op）。

两种会话共享 connect/write 面（`fd`、`sockaddr`、`sa_len`、
`req_buf`、`req_off`、`timeouts`）——小型访问器助手保持 SQE 注册
后端无关；读 CQE 与完成回池按后端分支（机制在此分歧：
`proxy_parse` vs scanner/HeadParser；池键类型不同）。

### D2. 无新任务类型 / 分发器动作 / 期限种类

见 D1——任务变体、`Action` 映射与 `DeadlineKind::H2Connect/H2Send/H2Read`
（op 校验）全部沿用。新增一个 `H2Op::UpstreamWriteWait`（D5）。

### D3. 流式对齐 + 缓冲回落（h2 门）

镜像 HTTP/1 合格性、适配到流任务：

- **流式**：`head.feed` → `Ready` 且框架携字节（Length n>0 /
  Chunked / UntilClose）、响应方版本非 0.9、gzip 不适用。
  `h2_fastcgi_gzip_applies` 镜像 `fastcgi_gzip_applies`、取流任务
  上下文（`t.req` 的 method + accept-encoding；server/loc 经共享
  `server_idx`/`listener_idx` + 请求 host/uri 解析——与
  `h2_intercept_hit` 同一解析）。
- **缓冲累积**：其余（gzip 合格、无体框架、0.9、整响应单次到达
  ——`scanner.finished()` 检查先于头部喂入，HTTP/1 次序）：完成时
  `assemble_response` + 响应过滤链（gzip 适用——v2 等价序列化运行
  过滤器、与 h1 缓冲路径一致）→ HEADERS + 窗口门控 DATA，经合成
  `FastcgiStreamState { framing: Length{total}, sent: total,
  finishing: true }` 走同一 `h2_append_data_frames` 发射漏斗
  （END_STREAM 随末块；停泊/续行经既有机制）。
- 整到达情形走缓冲路径（HTTP/1 对齐——"整响应单次到达"是文档化
  的缓冲回落）；流中完成的响应增量中继。

### D4. 响应方响应的 h2 线级头部规则

- `filter_response_headers`（共享上游过滤器：隐藏
  `date`/`server`/`x-pad`/`x-accel-*`/逐跳）——C1 流式路径与 h2
  代理路径所用的同一过滤器。（nginx 从不向客户端发出 X-Accel-*
  ——它们是内部指令；h1 缓冲 fastcgi 路径的透传是文档化偏差，h2
  路径在此跟随 nginx。）
- 移除连接相关五件套（`connection` / `keep-alive` /
  `transfer-encoding` / `upgrade` / `proxy-connection`）——RFC
  7540 §8.1.2.3 + 既有 anginx h2 路径。
- 名称小写化（RFC 7540 §8.1.2——HeadParser 产物本已小写；缓冲路径
  重新小写化）。
- `Content-Length`：仅 Length 框架发出（应用 CL——按构造等于框架
  总量——或缺失时规范推送）；chunked/until-close 从不发出（nginx：
  CL 由 `content_length_n` 携带，chunked 上游响应使其未设；TE 在 h2
  下从不携带）。
- `Status:` 由 HeadParser 推断剥离（fastcgi_hide_headers 对齐）。

### D5. 上游写 EAGAIN → POLLOUT 重试（两后端）

HTTP/1 写路径从不丢弃暂时性 EAGAIN（`ngx_retry_write` 语义——会话
38 加固）；h2 代理的 UpstreamWrite 臂当前对其失败 502。新增
`H2Op::UpstreamWriteWait`：EAGAIN → 上游 fd 上 POLLOUT → 恢复
`UpstreamWrite`。该臂后端无关（两会话均 own `req_buf`/`req_off`），
故代理后端也获得重试——顺带修复潜在 502（记入问题台账）。

### D6. 原样 carried 的 FastCGI 特性

- **无 DNS / 无重试 / 无 failover**：目标为配置期校验的 IP 字面量
  或 unix 套接字（`FastcgiTarget::parse`）；connect 失败路径直达
  `h2_fail`（既有 failover 条件——`dns_candidates` 非空——永不满足）。
- **回池**：`fastcgi_pool`（String 键 `tcp:host:port` /
  `unix:/path`）、干净 END_REQUEST 门、死流不回池规则、
  `pop_live_fastcgi_conn` 的 MSG_PEEK 存活探测——在 h2 完成处镜像
  （代理完成的回池分支保留）。
- **STDIN**：h2 请求体在 `RequestComplete` 已全量缓冲（事件携带）
  → `build_request(params, body, keep_conn)`——同一 32KiB 分块 STDIN
  装配。
- **超时**：计划的 `fastcgi_*_timeout` 三元组 rides 会话；H2
  connect/send/read 期限原样适用。
- **intercept / 401 携带**：仅代理（`proxy_intercept_errors` 是代理
  指令）——fastcgi 不接线（HTTP/1 对齐）。
- **TLS-h2**：客户端写加密遍后端无关（`register_h2_client_write` 对
  `out_pending`）——TLS-h2 fastcgi 经同一路径工作。

## 4. 接线清单

1. `H2Backend` 枚举 + `H2Queued.backend` + `H2ReqOutcome::Fastcgi`；
   `serve_h2_request` 返回计划（移除 501 臂）；事件循环经
   `dispatch_h2` 分发。
2. `H2ProxyStream` → `H2UpstreamStream`（+ `H2Up` 枚举、访问器助手）；
   `spawn_h2_stream` 按后端分支；`spawn_h2_fastcgi_stream`（目标解析
   → build_request → 池复用 / 新套接字 → ready）镜像
   `start_fastcgi` 的装配。
3. `on_h2_stream`：读臂按后端 split——`on_h2_read_fastcgi`（scanner
   喂入 → END_REQUEST 闩锁 → 流式 advance/发射或缓冲累积/完成）；
   写臂增益 EAGAIN 重试；完成按后端回池。
4. `h2_fastcgi_stream_start`（HEADERS 构建 + 框架初始化 + 首批）/
   `h2_fastcgi_complete`（assemble + 过滤链 + 合成态 + 门控发射）/
   `h2_fastcgi_gzip_applies`。
5. `H2Op::UpstreamWriteWait` + pollout 续行。
6. 测试 + 文档（本文件 §6/§7 记录、user-guide §8、问题台账、架构
   ADR、PROGRESS）。

## 5. 记录的偏差（h2 fastcgi vs nginx）

- 单活动流 + 队列（既有 h2 偏差——nginx 跨流并发运行 upstream）。
- h1 缓冲 fastcgi 路径透传 X-Accel-*/逐跳头部；h2 路径隐藏（nginx
  对齐——见 D4）。
- 流式路径头部名称小写化转发（HeadParser 产物——RFC 7540 线级本就
  要求小写）。
- 无重试 / 无健康标记（v1 fastcgi 范围，HTTP/1 对齐）。

## 6. 测试计划

集成（既有 harness：`spawn_fake_fpm` / `spawn_keepalive_fpm` +
`fcgi_config*` + `curl --http2-prior-knowledge` + 窗口边界测试的
原始帧客户端）：

1. 基本 GET → 200 + 精确体、`Status:` 隐藏、头部转发；
2. 大体量 chunked 响应 → 流式 DATA 帧、精确体、END_STREAM；
3. POST 体 → STDIN（capture 断言）+ CONTENT_LENGTH 参数；
4. keep_conn 回池 → 两请求、一个响应方连接（`spawn_keepalive_fpm`
   计数）；
5. gzip 合格响应 → 缓冲压缩；
6. 上游失败（静默关闭）→ 502 错误帧；
7. 流中过早关闭（HEADERS 已发）→ RST_STREAM；
8. 窗口边界（原始帧客户端、不消费）→ DATA 止于额度；
9. 排队流（两个并发）→ 均完成（串行化）；
10. 无体响应（204/HEAD）→ HEADERS END_STREAM、无 DATA；
11. unix 套接字目标；
12. 混合队列（一连接上代理 + fastcgi 流）。

双环境活体 e2e（会话 43 方法论）：本地 VM（aarch64）+ 演示服务器
（x86_64）对真实 php-fpm——h2c（`curl --http2-prior-knowledge`）：
流式体精确性、回池可观测、gzip 回落、增量送达。

## 7. 实现记录

落地于分支 `feat/h2-fastcgi`（会话 44）。接线按 §4 清单顺序完成；
§5 记录的偏差如设计所述成立。

### 7.1 落地内容

- **D1/D2**——更名后的 `H2UpstreamStream` 上携带
  `H2Up { Proxy(Box<ProxySession>), Fastcgi(Box<FastcgiSession>) }`
  （访问器助手 `fd`/`close_fd`/`timeouts`/`connect_parts`/
  `write_parts`/`bump_req`/`set_sending`/`set_connecting` 保持 SQE
  注册后端无关）；`H2Queued` 上 `H2Backend`；`H2ReqOutcome::Fastcgi`；
  `dispatch_h2_proxy` → `dispatch_h2`；`spawn_h2_fastcgi_stream` +
  `spawn_h2_preset_fail`（装配失败预设——目标解析 / sockaddr /
  套接字 → 502，参数列表超限 → 500）。无新任务变体 / 分发器动作 /
  期限种类（基于 op 的校验沿用）；新增一个 `H2Op::UpstreamWriteWait`。
- **D3**——`on_h2_read_fastcgi`（scanner 喂入 → END_REQUEST 闩锁 →
  流式中继 / 缓冲累积，镜像 HTTP/1 `on_fastcgi_read` 次序：
  `finished()` 检查先于头部喂入）；`h2_fastcgi_stream_start` /
  `h2_fastcgi_complete` / `h2_fastcgi_stream_eligible` /
  `h2_fastcgi_gzip_applies`；代理读逻辑原样移入 `on_h2_read_proxy`
  （读 CQE 分支；`res < 0` 失败路径提升为后端无关）。
- **D4**——`h2_fastcgi_stream_start` 的 HEADERS 构建（共享过滤器 +
  五件套移除 + 小写化；CL 仅 Length 框架携带）与
  `h2_fastcgi_complete`（过滤链后的集合——gzip 在序列化前调整
  CL/CE）。
- **D5**——UpstreamWrite EAGAIN 分支 → `UpstreamWriteWait`（上游 fd
  上 POLLOUT → 恢复）；后端无关，故代理后端同样获得重试（潜在
  502 修复——台账行）。
- **D6**——`h2_stream_complete` 的回池按后端分支（fastcgi 键 +
  干净 END_REQUEST 门）；`relay_view` 助手（后端无关的中继进度）
  供给门控漏斗、ClientWrite 收尾判定与 LOG `sent_bytes`。

### 7.2 构建期发现（合并前已修；trace 按 CI-flake 纪律移除）

1. **缓冲累积期首版遗漏了 scanner 喂入**——每个 h2 fastcgi 请求在
   EOF 处 502 失败（流从未见到 END_REQUEST；头部解析跑在空的
   STDOUT 累积上）。经失败路径的临时 `eprintln` trace 定位（会话 38
   纪律；合并前移除）。
2. **流式转场次序**——首批 advance 必须在流态置好**之后**运行
   （advance 读取它——`流态` expect）；HEADERS 仍在 advance 之后排队
   （首批畸形 chunked 的 502 保持零发送）。最终次序：流态 →
   advance → HEADERS → 终止闩锁 + stdout 清空。

### 7.3 测试

12 项新集成（§6 清单——全部落地）：基本 + 参数（含
SERVER_PROTOCOL=HTTP/2.0）、`Status:` 形态 404 推断、流式大体量
精确体、POST STDIN、keep_conn 回池、gzip 缓冲、上游失败 502、过早
关闭 RST、窗口边界止于额度（65535）、排队流串行化、混合代理 +
fastcgi 队列、无体 204。workspace 786 → 798；fmt/clippy/release
清洁；既有 h2 + fastcgi 套件全绿（后端枚举重构零回归）。

### 7.4 双环境活体 e2e（真实 php-fpm）

两台机器的独立实例（运行中的演示部署未动；单次 ssh 调用方法论按
会话 43 记录）。两侧**全部检查通过**——

- h2c 流式体精确（100 KB，sha256——until-close 框架重帧为 DATA）；
- 头部：`HTTP/2 200` + 仅 `content-type`（线上无 TE/CL）；
- `Status:` 形态 404 推断 + 精确体尺寸；
- gzip 回落（`content-encoding: gzip` + 解压体精确）；
- POST/STDIN（`POST HTTP/2.0 3 3`——方法 / 协议参数 / CONTENT_LENGTH /
  输入长度）；
- 多路复用请求（两个 URL、一条连接——第二传输复用）；
- keep_conn 回池可观测（一个 responder 连接跨两请求复用——
  established 连接计数 1 → 1）；
- 增量送达（1s 块间隔——首块经 h2 立即抵达）。
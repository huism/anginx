# FastCGI 流式中继设计

> 🌐 **English** (default): [fastcgi-streaming](fastcgi-streaming.md) | 中文

> **状态**：设计记录于 2026-12-31（会话 42）；**实现已落地
> 2026-12-31（会话 43，分支 `feat/fastcgi-streaming`）**——实现记录
> （§8）收录构建期决策与验证结果。经 `vendor/nginx-1.27.4`
> （`ngx_http_fastcgi_module.c` + 共享 `ngx_http_upstream` /
> `ngx_event_pipe` 响应路径）与 anginx 架构（代理流式中继为模板）
> 调研、并以 nginx upstream 流式模型的网络综述交叉验证。所有锚点为
> 撰写时树（main @ 会话 42 合并）上的 `file:line`；编辑前若树已移动
> 需重新定位。

## 1. 背景与目标

FastCGI 中继（v1 范围）**全量缓冲**每个响应：`RecordScanner` 累积全部
STDOUT 载荷至 END_REQUEST 记录，随后 `assemble_response` 构建完整 HTTP
响应、缓冲路径运行过滤链并写出（`crates/ngx-http/src/fastcgi.rs:208`
`RecordScanner`、`:420` `assemble_response`；
`crates/ngx-http/src/http_server.rs:7941` `on_fastcgi_read` →
`:8023` `finish_fastcgi`）。因此大 PHP 响应在完成前将整个 body 驻留于
worker 内存。

nginx **增量中继**：FastCGI STDOUT 流*即* HTTP 响应（状态行 + 头部 +
body）；`ngx_http_fastcgi_process_header` 解析头部、框架由头部而定、body
随记录到达经标准输出过滤链转发。（注：
`vendor/nginx-1.27.4/src/http/modules/ngx_http_fastcgi_module.c:1393`
的 `ngx_http_fastcgi_body_output_filter` 是**请求**侧 STDIN 构建器，
**非**响应中继——响应路径经共享 `ngx_http_upstream` / `ngx_event_pipe`
机械，fastcgi 模块提供 `process_header` / `input_filter` 回调。）

**目标**：将 FastCGI 响应增量转发至客户端、而非缓冲至 END_REQUEST，
镜像 anginx 既有**代理流式中继**（同一 io_uring ping-pong 形态：
上游读 → 成帧 → 客户端写 → 重armed 读），同时保留缓冲路径作为需要时
的回落（gzip 适用响应、空 / HEAD body）。

## 2. 验证依据

- **FastCGI STDOUT = HTTP 响应流。** 响应端将状态行（可选）+ 头部块 +
  body 作为 STDOUT 记录写出；记录分帧已增量（扫描器跨 feed 边界，
  `fastcgi.rs:251` `feed`），但 **HTTP 头部解析是缺失环节**——今日于
  END_REQUEST 之后在 `assemble_response`（`fastcgi.rs:420`）一次性完成。
- **nginx 经共享上游路径流式。** `process_header` 解析头部；框架
  （Content-Length / chunked / until-close）由已解析头部而定；body 随到
  经输出过滤链转发。框架（`ngx_http_upstream`）负责 connect / retry /
  body 流式 / 缓冲 / finalize；协议模块（fastcgi、proxy）插入
  `create_request` / `process_header` / `input_filter` / `abort_request` /
  `finalize_request`。
- **anginx 已有模板。** 代理流式中继（`http_server.rs`）是完整的 io_uring
  流式实现、头部经 `resp_buf` 增量解析。FastCGI 流式镜像之，以
  `RecordScanner.stdout` 替代 `resp_buf` 喂入。

## 3. 设计——镜像代理流式中继

复用泛型件（注明与会话无关处）：

| 组件 | 锚点 | 复用 |
|---|---|---|
| `StreamFraming`（Length / Chunked / UntilClose） | `http_server.rs:699` | 共享 |
| `ChunkDecoder` | `chunked.rs:399`（`feed` `:445`） | 共享 |
| `stream_frame_buf(out, client_chunked, finishing)` | `http_server.rs:1564` | 共享（纯函数） |
| `proxy::body_framing(method, status, headers)` | `proxy.rs:227` | 共享（框架决策） |
| `find_header_end(buf, from)` | `http_server.rs:981` | 共享 |
| `HeadersParser` / `StatusLineParser` / `parse_status_line` | 头部解析助手 | 共享 |

新增 FastCGI 特有组件：

1. **`FastcgiStreamState`**——镜像 `ProxyStreamState`
   （`http_server.rs:727`）：`framing: StreamFraming`、`sent: usize`、
   `finishing: bool`、`version`、`status`、`headers`（过滤后，供日志项）、
   `keep_alive`。持于 `FastcgiSession`（`:927`）为
   `stream: Option<FastcgiStreamState>`、与 `scanner` 并列。
2. **对 `scanner.stdout` 的增量头部解析**——镜像 `proxy_parse`
   （`http_server.rs:7303`）：喂状态行校验器 + `parse_status_line`
   （当存在 `HTTP/` 状态行时），继而 `find_header_end` +
   `HeadersParser::feed_progress` 于增长的 stdout → 置
   `status_consumed` / `hdr_end` / `hdr_done` / `body_expect`。
   **FastCGI 变数**：php-fpm 常以 `Status:` 头而非状态行携带状态——故
   头部解析须容忍*无状态行*、推断状态（状态行 → `Status:` 头 →
   `Location`→302 → 200，镜像 `assemble_response` 推断于
   `fastcgi.rs:495-518`）、并于转发集剥离 `Status:` 头。向
   `FastcgiSession`（或子结构）增头部解析字段：`status_consumed`、
   `hdr_done`、`hdr_end`、`body_expect`、已解析 `status` / `headers`。
3. **`on_fastcgi_read` 中的流式转换**——镜像代理转换
   （`http_server.rs:7064-7140`）：一旦 `hdr_done` + 合格（见 §4 门）→
   映射 `body_expect`→`StreamFraming`、以过滤头部构建 `HttpResponse`
   （`proxy::filter_response_headers` `proxy.rs:197`；`client_chunked`
   时推 `Transfer-Encoding: chunked`、否则 `Content-Length`）、
   `serialize` HEAD（`response.rs:213`）、`stream_advance` 首批 body、
   `write_buf = head + stream_frame_buf(batch)`、
   `state = ConnState::FastcgiStreaming`、`register_write`。
4. **`on_fastcgi_stream_write`**——镜像 `on_proxy_stream_write`
   （`http_server.rs:7212`）：EAGAIN → WriteWait / POLLOUT；部分 →
   重提余量；完成 → `stream_advance` 下一批 + 重armed
   `register_fastcgi_read`（`:7906`），或收尾（见 §4 终止）→ 回池 fd、
   `run_log_phase`、`finish_response`。
5. **`fastcgi_gzip_applies` 门**——镜像 `proxy_gzip_applies`
   （`http_server.rs:6511`）：gzip 适用响应走缓冲路径（流式中继绕过
   执行压缩的过滤链）。

## 4. FastCGI 特有难点（关键）

1. **延迟状态推断 + `Status:` 剥离。** 异于代理（状态直接取自状态行），
   php-fpm 可能不发状态行 + 发 `Status:` 头。HEAD 无法写出直至**整个
   头部块**解析完（见空行）——与代理同款 `hdr_done` 式门——且 `Status:`
   头须从转发集移除。状态来源为 状态行 OR `Status:` 头 OR `Location`→302
   OR 200。
2. **终止信号是 END_REQUEST、非框架完成。** 代理流式止于框架完成
   （`sent >= total`、chunked `0\r\n\r\n`、UntilClose EOF）。FastCGI 止于
   **END_REQUEST 记录**（`scanner.finished()` / `end_request`，
   `fastcgi.rs:351`），其可在 STDOUT body 之后到达。`finishing` 触发器
   键于 `scanner.end_request`；Content-Length 框架 body 恰于 END_REQUEST
   结束；until-close 式 body 由 END_REQUEST（非 socket EOF）界定。
   `res == 0`（socket EOF）**无** END_REQUEST = 提前关闭 → 502
   （`http_server.rs:7992-8005`）。
3. **无重试 / 健康机械。** 代理流式启动运行状态类重试 + intercept-errors
   + peer 健康标记；FastCGI v1 无（错误 → `fastcgi_failed` 502/504）。
   FastCGI 流式转换省略全部——较代理块更简单。
4. **gzip 门 + 框架头重 framed。** 向合格合取式增 `fastcgi_gzip_applies`
   （镜像 `http_server.rs:7001-7016`）。FastCGI body 为应用输出；
   `Content-Type` / `Content-Length` / `Transfer-Encoding` 来自应用、须
   如代理般过滤 / 重 framed（`filter_response_headers` + TE/CL 推入）。
   注意 FastCGI 头部今日除 `Status` 外原样保留（`assemble_response`）
   ——框架头今日**未**隐藏，异于代理 `is_hidden_response_header`
   （`proxy.rs:58`）。
5. **keep_conn 回池时机。** 于**流收尾**（END_REQUEST 消费时）回池上游
   fd、非框架长度完成时——镜像缓冲路径的干净 END_REQUEST 回池
   （`http_server.rs:7977-7982`）+ 会话 42 keepalive 工作。干净结束的
   流式响应将其连接归还 `fastcgi_pool`。
6. **h2——已被取代（会话 44）。** 本设计撰写时 h2 + fastcgi 为 501
   （仅 HTTP/1.x 中继在范围）。余留项已于会话 44 了结（分支
   `feat/h2-fastcgi`）：h2 流任务携带 fastcgi 后端，中继在 h2 线级
   机制内镜像本文档的 HTTP/1 路径——设计 + 实现记录见
   [`h2-fastcgi.zh.md`](h2-fastcgi.zh.md)。

## 5. 实现计划（接线清单）

镜像代理模式，具体接线：

- `ConnState::FastcgiStreaming`（`http_server.rs:548` 枚举）+
  `Action::FastcgiStream`（`:2561`）+ dispatch 臂（`:2595-2603`、
  `:2624-2633`）+ write-wait 恢复臂（`:4432-4443`）。
- `FastcgiStreamState` 于 `FastcgiSession`（`:927`）——增
  `stream: Option<FastcgiStreamState>` + 头部解析字段。
- 对 `scanner.stdout` 的增量头部解析（镜像 `proxy_parse` /
  `find_header_end` / `HeadersParser` / `StatusLineParser`）→
  `hdr_done` / `body_expect` / `hdr_end`；复用 `proxy::body_framing`
  + `StreamFraming` + `ChunkDecoder` + `stream_frame_buf`。fastcgi 形态
  的 `stream_advance`（代理 `stream_advance:6819` 读
  `ProxySession.resp_buf`；写 fastcgi 类比于 `scanner.stdout`、或泛化
  代理的）。
- `on_fastcgi_read` 中的流式转换（镜像 `:7064-7140`）。
- `on_fastcgi_stream_write`（镜像 `on_proxy_stream_write:7212`）：
  EAGAIN / 部分 / 完成；止于 END_REQUEST 或框架；回池 fd；
  `run_log_phase`；`finish_response`。
- `fastcgi_gzip_applies` 门（镜像 `:6511`）于合格合取式（镜像
  `:7001-7016`）。
- 写完成之间重armed `register_fastcgi_read`（`:7906`）。

## 6. 测试与 e2e 计划

- **单元**：增量头部解析（状态行形态 + `Status:` 头形态 + Location→302
  + 畸形 → 502）；框架决策（推断状态上的 `body_framing`）；
  `stream_advance` / `stream_frame_buf` chunked + length + until-close
  框架；`fastcgi_gzip_applies` 门（gzip 适用 → 缓冲）。
- **集成**（镜像会话 42 假响应端 harness）：一流式多块 STDOUT body +
  END_REQUEST 的假响应端；断言客户端增量收到响应（先头后 body）、框架
  正确（CL / chunked / until-close）、`Status:` 头被剥离、keep_conn 于
  收尾回池 fd。负对照：提前关闭（EOF 无 END_REQUEST）→ 502；gzip 适用
  → 缓冲（压缩）；畸形头部 → 502。
- **双环境活体 e2e**（开发 VM aarch64 + 演示服务器 x86_64，真实
  php-fpm）：一流式 PHP 端点（大 / chunked 输出）→ 客户端增量收到
  （头 + body）、框架正确、`fastcgi_keep_conn` 回池于流式响应后仍工作；
  缓冲回落（gzip 适用）仍压缩。

## 7. 分阶段

1. **阶段 1——头部解析 + 框架 + 状态**：对 `scanner.stdout` 的增量头部
   解析（两种状态形态 + `Status:` 剥离 + 推断）、`FastcgiStreamState`、
   头部解析字段、+ 单元测试。中继前编译 + 单元绿。
2. **阶段 2——中继**：流式转换 + `on_fastcgi_stream_write` +
   ConnState/Action/dispatch 接线 + END_REQUEST 终止 + keep_conn 回池；
   集成测试。
3. **阶段 3——gzip 门 + 框架头**：`fastcgi_gzip_applies` + 合格合取式 +
   框架头过滤 / 重 framed；测试。
4. **阶段 4——e2e + 文档**：双环境活体 e2e + 双语文档（user-guide §8
   偏差更新、ISSUES、架构 ADR → 已落地、PROGRESS）+ commit / PR / CI /
   merge。

每阶段编译 + 测试绿后进入下一阶段（头部解析最 intricate——最先获最深
单元覆盖）。

## 8. 实现记录（会话 43）

中继已按 §5 接线清单落地于 `feat/fastcgi-streaming`（阶段 2+3 实际
合并——gzip 门与框架头重 framed 同流式转换不可分割）。构建期决策与
发现记录如下：

1. **vendor 复核——状态行被 nginx 上游头部解析忽略**。
   `ngx_http_parse_header_line` 的 `sw_name` 状态带 IIS 特例
   （`ngx_http_parse.c`：上游响应中以 `HTTP` + `/`（偏移 4）开头的行
   → `sw_ignore_line`——该行被丢弃），故 nginx 的 FastCGI 状态仅来自
   `Status:` 头 / Location→302 / 200 推断。anginx 缓冲路径扩展了
   vendor（状态行被采纳——`assemble_response`）；流式头部解析镜像
   anginx 缓冲推断（§3.2 如设计），使两路径在任意流上等价。nginx
   非缓冲 copy loop 亦影响终止语义：框架满足的 body 无需等待上游
   EOF 即 finalize。
2. **`HeadParser`（fastcgi.rs）**——增量首行分类（5 字节处的 `HTTP/`
   前缀，或首个 LF——更短的行不可能是状态行）、逐字节状态行校验器
   （代理路径的即时 502 特性）、空行扫描与一次性严格块解析。针对共享
   `HeadersParser` 的两道等价性守卫：严格冒号分隔符预校验
   （`validate_head_lines` 镜像 `assemble_response` 的
   MalformedHeader——宽容解析器把无分隔符行当空值头收下，缓冲路径
   则拒绝）与失败闩锁（结果单调；测试暴露的非幂等：推断破坏性剥离
   `Status:`，无闩锁时重喂的流会回落 200）。分类与状态行解析在同一次
   feed 内重匹配（整个头部可能一次到达）。
3. **终止语义（§4.2 实现形态）**——END_REQUEST 定界 Length/UntilClose
   body（截断的 Content-Length body 以 END_REQUEST 结束——缓冲路径的
   短 body 等价）；框架满足的 body（Content-Length 足量 / chunked 终止
   块）无需等待迟到的 END_REQUEST 即 finalize（nginx copy loop 的长度
   完成 finalize——避免死响应挂起客户端）；chunked 解码器在
   END_REQUEST 时未完成的 → 畸形 → 关闭（头部已发出）。回池插入仍以
   finalize 时的干净 END_REQUEST 为门（§4.5）——无它的框架完成 finalize
   改为关闭 fd。
4. **偏差记录**（user-guide §8）：流式路径转发的头部名小写化（共享
   解析器产物——缓冲路径保留 responder 原 casing；RFC 7230 §3.2
   等价）；框架头按代理方式重 framed（应用的 `Transfer-Encoding` 不过
   滤器——推送单一规范框架头；未知长度 body 到客户端为 chunked，缓冲
   路径则给 Content-Length）。
5. **验证**——7 个头部解析单元测试（两种状态形态 + 推断/框架 + 跨 feed
   分块的 assemble 等价语料 + 错误 + 不完整头部 + 断行/幂等）；9 个流式
   集成测试（大体量 until-close / chunked 应用 / Status 头形态、过早
   关闭、畸形头部、gzip 门、finalize 时 keep_conn 回池、部分写会话
   存活、responder 停顿下的增量送达）；双环境活体 e2e（VM aarch64 +
   演示服务器 x86_64，真实 php-fpm）：流式 chunked 重 framed + 体精确、
   keep_conn 回池/复用（responder 侧 established 连接数可观测）、
   gzip 适用缓冲回落（压缩）、`Status:` 头 404 推断、增量送达（首块在
   1s responder 停顿前可读）。workspace 770 → 786。
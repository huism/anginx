# 开发路线图

> 🌐 **English** (default): [ROADMAP](ROADMAP.md) | 中文

> 总体策略：自底向上，先打通"事件循环 → TCP → HTTP"主干，再逐层复刻 nginx 功能。
> 每个里程碑结束时：测试完备、文档更新、git 提交。

## M0 环境与骨架 ✅（2026-12-27 完成）

- [x] 调研环境，确定技术方案（Rust + io_uring + Linux）
- [x] git 仓库初始化
- [x] nginx 参考源码下载（vendor/nginx-1.27.4）
- [x] 文档体系建立（CLAUDE.md / ROADMAP / PROGRESS / architecture / development）
- [x] Linux 环境安装与初始化（内核 6.8.0 ≥ 5.10 ✓、rustup 1.101.0、io_uring 探测通过）
- [x] cargo workspace 骨架，Linux 内 `cargo build`/`cargo test` 通过
- [x] 开发助手脚本可用（历史产物，现已不入库；入库脚本均 Linux 直接运行）

## M1 核心基础设施 ✅（2026-12-27 Linux 验证通过，74 测试全过）

对照 nginx `src/core/` + `src/event/`：

- [x] **buffer/chain**：`ngx-core::buf`（Buf/WritableBuf/Chain/ReadChain；
      决策：Bytes+Vec 链，不复刻 C 标志位——architecture.md）
- [x] **日志系统**：`ngx-core::log`（级别对照 ngx_log.h，格式对照 ngx_log_error，宏）
- [x] **slab**：`ngx-core::slab`（cookie 对象表：索引+世代号，替代 nginx
      epoll_data 指针直存）
- [x] **io_uring 事件循环**：`ngx-event::ring`（EventLoop：push/flush/wait/CQE 分发；
      push 为 unsafe fn，安全契约文档化）——Linux 验证通过
- [x] **定时器**：`ngx-event::timer`（决策：per-task IORING_OP_TIMEOUT + TimeoutRemove，
      对照 ngx_add_timer/ngx_del_timer；到期 res=-ETIME、取消 -ECANCELED）——Linux 验证通过
- [x] **信号处理**：`ngx-event::signal`（决策：signalfd 替代 nginx 信号管道，
      master/worker 信号集对照 ngx_signal.c）——Linux 验证通过
- [x] **配置解析**：`ngx-conf`（词法对照 ngx_conf_read_token + Directive 树解析）；
      主程序 `-t/-c/-v/-V/-h` 完成；指令语义分派（worker_processes/events/http）
      移入 M2/M3
- [x] 单元测试：Linux 内 74 个全过（core 17 + conf 21 + event 16 + bin 20）

## M2 TCP 层 ✅（2026-12-27 Linux 验证，79 测试全过）

- [x] listen socket 创建（`ngx-event::listener`：SO_REUSEADDR/backlog=511/非阻塞，
      对照 ngx_open_listen；Linux 验证通过）
- [x] io_uring accept（**决策变更：single-shot 链式**——kernel 6.8 ABI 变更
      致 crate/liburing 的 multi-shot 布局 EINVAL，纯 liburing C 实证；
      坑记录见 architecture.md；对照 ngx_event_accept 流程）
- [x] 连接生命周期管理：read/write 异步 IO（`ngx-event::echo::Connection`，
      对照 ngx_connection_t / ngx_readv_chain / ngx_writev_chain 语义；
      take-out-modify-reinsert + slab 世代失效机制）
- [x] TCP echo server 示例 + 集成测试（单客户端/同连接多轮 keepalive/
      50 并发/256KB 大数据/slab 槽位复用，5 测试全过）

## M3 HTTP/1.1 基础 ✅（2026-12-27 完成，Linux 验证 180 测试全过）

对照 nginx `src/http/ngx_http_request.c`：

- [x] 请求解析：请求行、header（对照 `ngx_http_parse.c` 状态机思路；
      增量跨任意字节边界；0.9 无 header 阶段）
- [x] 响应构造：状态行、常见 header、Content-Length、内置错误页
- [x] keepalive 连接复用（Connection 头决策 + 强制关闭状态码集）
- [ ] chunked transfer encoding（发送/接收）→ **移 M4/M5**
      （M3：chunked 请求 → 501；发送侧随 range/gzip 一并做）
- [x] 静态文件服务：`root`、`index`（对照 `ngx_http_static_module.c`；
      同步读，io_uring 异步读移 M4）
- [x] 虚拟主机：`server` / `server_name` / `listen`（M3 简化：精确匹配
      优先 + 首 server 默认；**server_name 全语义与多 listener 均
      已完成——远期 backlog 批次**：通配/正则/优先级/配置期校验；
      listen 地址数组（同地址共享 socket + per-listener 默认 server））
- [x] location 匹配（M3 仅前缀最长优先；精确/通配/正则 + radix tree 移 M4）
- [x] 错误语义：400/405/414/501/505 + URI 归一化 400（调研文档第 3 节）
- [x] 集成测试：200/404/405/400/501/505、HEAD、keepalive、
      Connection: close、HTTP/0.9、分片请求、路径遍历、多连接轮转（15 测试）

## M4 HTTP 进阶功能 ✅（2026-12-27 完成，Linux 全量测试通过）

- [x] 请求体读取/discard（CL body 阶段 + consumed 偏移区分 header/body）
- [x] client_max_body_size（三级继承，缺省 1m，k/m 后缀；超限 413）
- [x] access log（`access_log` 指令、combined 格式、4k 缓冲写）
- [x] range 请求（单区间 206/416；多区间 multipart/byteranges
      **已完成——会话 8**：boundary 分段字节级对照
      ngx_http_range_multipart_header/body；偏差：body 物化而非
      in-file 分段、max_ranges 指令未实现）
- [x] ETag / Last-Modified / 304（条件请求全组：IMS/INM/IM/IUS）
- [x] gzip（flate2；gzip/gzip_types/min_length/comp_level/gzip_vary
      指令组，三级合并；**gzip_vary 已完成——远期 backlog 批次**；
      types 为精确哈希匹配——对照 nginx ngx_http_test_content_type，
      通配非 nginx 特性）
- [x] autoindex（简化列表）、alias（前缀替换）、try_files
      （$uri/$uri/ =CODE /uri fallback；@name **已完成——远期
      backlog 批次**：error_page/try_files 内部重定向）
- [x] 错误页（`error_page`：内部页/状态覆盖/外部重定向；三级继承）
- [x] **里程碑出口：CI workflow 已编写（.github/workflows/ci.yml，
      ubuntu-latest x86_64 双架构验证）；仓库推送 GitHub 后生效
      （待用户配置 remote）**
- [ ] **移入 M5**：chunked 发送（随 proxy 流式响应）、io_uring 异步
      文件读（随 proxy 流式架构一并设计）、pipelining、location
      完整匹配（radix tree/正则，随 M7 HTTP/2 需求评估）

## M5 反向代理与 upstream ✅（2026-12-27 完成，Linux 全量测试通过）

对照 `src/http/modules/ngx_http_proxy_module.c`、`ngx_http_upstream*.c`：

- [x] proxy_pass：请求转发、响应回传（M5.1 缓冲转发；流式**已完成
      ——会话 6/7**：CL/chunked/UntilClose + io_uring 异步文件读）
- [x] upstream 块：server 列表、负载均衡（M5.2 round-robin；加权
      调度**已完成——会话 6**：rr_pick 忠实移植加权轮询）
- [x] 超时指令（M5.4 proxy_connect/read/send_timeout → 504；
      proxy_buffer 随流式架构移 M9）
- [x] keepalive 到 upstream（M5.5 空闲连接池；死连接重试**已完成
      ——会话 8**：对照 test_next/next 的 cached 重试——响应头未达前
      error/timeout 换对等重连，预算 = 组服务器数 + cached 递增）
- [x] chunked 接收（请求体）（M5.3 全缓冲解码）
- [x] 集成测试：搭测试内 TCP 后端验证代理语义（e2e x14：转发/头替换/
      chunked/UntilClose/HEAD/502/前缀替换/继承/轮询/超时/keepalive）
- [ ] **移入 M9（性能阶段）**：流式架构三件套——io_uring 异步文件
      读/写、流式 proxy 回传、chunked 发送（缓冲架构下无功能缺口：
      响应恒 CL 帧化、静态同步读）；pipelining；location 完整匹配

## M6 TLS ✅（29baef3）

- [x] HTTPS：rustls 集成（`listen 443 ssl`、ssl_certificate/
      ssl_certificate_key 指令；io_uring 非阻塞握手状态机）
- [x] SNI 虚拟主机——**已完成（会话 6）**：精确 + 首段通配 + default
      回退（对照 ngx_http_ssl_module；正则 server_name 留偏差）
- [x] HTTP/1.1 over TLS 集成测试（rcgen 自签 + rustls 客户端 x2）

## M7 HTTP/2 ✅（230edaf 帧层/状态机 + ad883ee 集成）

- [x] h2 帧层（对照 nginx `src/http/v2/`）：帧解析、流管理
      （HEADERS/CONTINUATION/DATA 累积、流完成判定、RST/GOAWAY）
- [x] 多路复用（e2e：单连接双请求）、header 压缩（**自研 HPACK**：
      静态表对照 ngx_http_v2_table.c；hpack 0.3 crate 编码器不可
      互通弃用，Huffman 解码复用其公开 HuffmanDecoder）
- [x] 与 HTTP/1.1 共存：h2c prior-knowledge 检测 + TLS ALPN h2
      （curl --http2-prior-knowledge / --http2 e2e x4）
- [x] h2 下 proxy_pass——**h2c scoped 已完成（会话 7）**：独立流
      任务 + 单活跃流排队（TLS-h2 → 501 偏差）；发送侧流控——
      **已完成（会话 6）**；PRIORITY 调度——**scoped 已完成
      （会话 8）**：串行队列依赖/权重排序

## M8 进程模型与运维 ✅（ef00128）

对照 `src/os/unix/ngx_process_cycle.c`、`src/core/nginx.c`：

- [x] master/worker fork 模型（master 绑定 listen/pid/fork/信号；
      worker 继承 fd + 独立 io_uring；daemon 模式 **-d 已完成
      （会话 6）**：对照 ngx_daemon 双 fork/setsid/stdio；-g 全局指令
      **已完成（会话 8）**：对照 ngx_conf_param 内存串解析 + reload 沿用）
- [x] 信号控制：`reload`（HUP）、`reopen logs`（USR1）、`quit`
      （QUIT）、`stop`（TERM）+ `-s` 选项（对照 ngx_signal_process）；
      USR2 二进制升级 / WINCH noaccept——**均已完成（会话 6/7）**
      （WINCH：noaccept 广播；USR2：execv + listen fd 继承 +
      .oldbin 让位）
- [x] pid 文件（pid 指令 + 写入/删除/`-s` 读取）、平滑重启（HUP
      新一代 fork + 100ms + 旧代优雅退出；listen 复用/重绑；pid 路径
      变化创新删旧——对照 ngx_init_cycle）
- [x] worker_connections、accept_mutex——**决策记录**：worker_connections
      **已强制（会话 6**，缺省 1024，对照 ngx_get_connection）/
      accept_mutex 不需要（single-shot 链式 accept + 多 worker 共享
      同一 listen fd，内核 io_uring 唤醒自然分发，无惊群语义）

## M9 质量与性能 ✅

- [x] CI 完善：lint（clippy -D warnings）、测试、构建产物（release
      步骤——scripts/ci.sh 五步 + workflow 镜像；77054d2）
- [x] 基准测试：与 nginx 1.27.4 对比——ab 压测（wrk/wrk2 因外部
      仓库构建安全策略受阻，官方仓库 ab 替代并记录）；同机回环
      84%–98% 吞吐（M9 时期数据——已被会话 22 测量取代，现行比值
      见报告会话 22 节）；报告 docs/benchmarks/m9-report.md（a3fbea6）
- [x] 文档完善：用户手册 docs/user-guide.md（指令参考/运维/偏差
      表；5cae1bf）；开发者文档 = architecture.md/PROGRESS 同步
- [x] 附加功能：TLS close_notify（5318676）、location 精确/^~/正则
      匹配（39467bd）、HTTP/1.1 pipelining（8044c36）
- [x] 原移入长期 backlog 项——**会话 6/7 全部完成**：流式架构
      三件套、h2c proxy_pass、SNI 多证书、daemon（-d）、USR2、
      WINCH、QUIT 排空、加权轮询、异步 DNS、h2 流控、
      worker_connections、chunked pipelining 超出字节
      ——偏差记录于 user-guide §8

## 远期 backlog（不承诺时间）

已完成项不再列出（状态见上方里程碑注记与 docs/PROGRESS.md）。
开放的代码/文档问题跟踪于 [`ISSUES.zh.md`](ISSUES.zh.md)（截至会话
23 开放三项：超时 SQE 累积、B/D 热路径差距、listener.rs reuseport
注释过时；首项的重构范畴见下方突发流量应对方案）。
余留 backlog：

- **突发流量应对方案**（2026-12-29 起草，会话 23——
  [`burst-handling.zh.md`](burst-handling.zh.md)；实施按用户决定
  排队）：P0 统一 ring push 失败策略（panic/停摆 → 干净退出 + master
  重启）、P1 心跳 deadline 消除超时 SQE（= ISSUES 开放条目 #1）、P2
  reuseport 每 worker accept 分发（可选——重评估已记录的共享 fd
  偏差）、P3 防御项
- **外部依赖项**——**全部了结（会话 45）**：CI remote 化已确认
  （GitHub Actions 已启用；ci.yml 在每个 PR 与每次 main push 运行
  ——run 历史核实含会话 44 合并）；演示套件已在两环境（VM + 演示
  服务器）以最新 main 二进制重跑（example 套件 101/101 + 部署冒烟）；基准：
  wrk 经发行版官方包解锁（历史阻碍为"构建外部克隆仓库"——发行版
  包无需该构建）；`scripts/bench-m9.sh` 新增 `GEN=wrk`（keep-alive
  原生 B/D 交叉验证，时长制）+ `ONLY=` 场景过滤；ab 保留为默认
  全覆盖生成器（wrk2 无发行版包——仅 wrk）
- ~~h2 PRIORITY 调度~~（**scoped 已完成——远期 backlog 批次**：
  串行队列依赖满足 + 权重大优先 + `priority_limit` DoS 限速；
  余留 = 并发帧权重调度——nginx 按 rank/rel_weight 对输出帧队列
  与等待队列排序，anginx 串行 h2 仅键控等待队列，§8 h2×代理偏差）；
  ~~h2 流级窗口~~（**已完成——远期 backlog 批次**：连接/流双层
  窗口 + INITIAL_WINDOW_SIZE 设置生效）
- ~~正则捕获变量~~（alias `$1..$9` **已完成——远期 backlog 批次**；
  `${name}` 多字符变量名余留）
- ~~多 listener/多 server 路由~~、~~命名 location `@name`~~——
  **已完成（远期 backlog 批次）**
- ~~sub_filter、concat 等第三方模块等价物~~（**已完成——远期 backlog
  批次**：sub_filter 响应体替换 + concat 合并交付，scoped——偏差见
  user-guide §8）
- ~~DNS resolver TTL / 多地址轮询~~（**已完成——远期 backlog 批次**：
  30s TTL 缓存 + 地址级轮询/失败切换——§8 偏差行）
- ~~结构化模块配置~~（**已评估——维持现状**：类型化字段 + module_kv
  双层结构为最优解，分析见 `docs/modules.md` §4.1）
- **HTTP/3（quiche）**：延后——见下节分析（里程碑级工程）；
  动态模块加载 / kqueue 后端同样见下节（不做）

### 远期延后项分析（评估结论：诚实延后，非增量可做）

- **动态模块加载**（nginx `--with-compat` + dlopen `.so`）：**不做**。
  理由：(1) Rust 无稳定 ABI——`HttpModule` trait 对象跨动态库边界
  不可保证（符号修饰/分配器/类型布局均不稳定），cdylib 插件契约在
  语言层面不存在；(2) nginx 动态模块的前提是核心结构体跨版本 ABI
  兼容承诺，Rust 生态无此机制；(3) 本项目已提供等价能力——
  `ModuleRegistry` 运行期组装（进程启动时任意增删模块改变指令集与
  阶段行为，`docs/modules.md` §3），差异仅在"不重启热加载"。若未来
  出现脚本化需求，方向是嵌入解释器（ngx_http_lua 模式）而非 dlopen。
- **kqueue / macOS 开发后端**：**不做**。理由：(1) ngx-event 与
  io_uring 深度耦合——SQE/CQE 语义（注册文件、超时 SQE、accept 多发）
  直接织入 http_server/h2/master 的信号与连接状态机，抽象出
  epoll/kqueue/io_uring 三态事件接口是对 ngx-event 及全部使用方的
  重构级改动（nginx 的 `ngx_event_module_t` 抽象层无对应物）；
  (2) 边际价值低——项目工作流即 Linux 直接运行（CLAUDE.md，
  2026-12-28 决策 Linux 直接运行），非 Linux 平台原生运行非需求。
  若未来需要，前置工作 = ngx-event 事件原语抽象层 + 各使用方
  改造清单。
- **HTTP/3（quiche）**：**延后**（里程碑级工程，非 backlog 增量）。
  评估：(1) 传输层——QUIC 面向 UDP 数据报（recvmsg/sendmsg + 每包
  AEAD + 丢包/拥塞由 quiche 管理），与现有 io_uring TCP 请求/响应
  状态机是不同 I/O 模式，ngx-event 需新增 UDP 事件源与包缓冲管理；
  (2) TLS——quiche 依赖 rustls QUIC API（密钥抽取/0-RTT），当前
  rustls+ring 组合的 QUIC 支持需先行验证（aws-lc-rs 因 cmake 依赖
  已被排除，见 §8 PQ 行）；(3) 协议映射——h3 = quiche 流上的 h3
  帧 + QPACK（QUIC 禁 HPACK 动态表，需独立 QPACK 实现）；(4) 参考
  实现——nginx HTTP/3 依赖 QUIC-capable OpenSSL/BoringSSL（quictls），
  vendor 快照（1.27.4 裁剪版）不含 quic 模块可对照。推进路径：
  quiche 最小集成验证（UDP 回环 + TLS 握手）→ ngx-event UDP 事件源
  → h3 映射层 → 与 h2 conn 逻辑复用评估。
## 候选开发任务池（优先级分析——2026-12-28 整理；**2026-12-28 已全部完成——P0–P3 全数落地，会话 14**）

> 里程碑与远期 backlog 已全部了结；本节为剩余可开发任务的候选池
> 与优先级分析。**未经确认不启动开发。**

### 优先级总览

| 优先级 | 主题 | 理由 |
|---|---|---|
| **P0 快速清尾** | 小任务打包（确定性高、成本小） | 单项 ≤1 天，一次批量清掉指令/语义差距，测试与文档同步可控 |
| **P1 生产可用性** | upstream 完善 + log_format + TLS 完善 | 真实部署最常用能力（重试策略/调度算法/健康检查/日志定制） |
| **P2 解锁与性能** | 变量解析层、gzip 完善、sendfile、h2 完善 | 中大型；变量层是多项任务的解锁前置；性能项收益明确但需对照基准验证 |
| **P3 工程化** | 打包安装、覆盖率补强 | 非功能差距，按需排期 |
| **待重评估** | HTTP/3（quiche） | 里程碑级；启动前需先做 rustls+ring QUIC 支持验证 |
| **不做/已排除** | 动态模块加载、kqueue、CI remote、wrk、PQ 套件 | 结论见"远期延后项分析"与既定排除项 |

### P0 快速清尾（建议第一批）

| # | 任务 | nginx 对照 | 规模 | 依赖/备注 |
|---|---|---|---|---|
| 1 | 杂项语义批：`if_modified_since exact\|substring`、301 Location URI 转义、autoindex 表格（Mtime/Size + 转义）、`keepalive_timeout 0` 强制、chunked trailer、状态行流式解析、getopt 合并短选项 | 各模块 | 小（打包） | 相互独立，可逐项独立 commit |
| 2 | `resolver valid=` TTL 指令化（现固定 30s）+ resolver 指令组 | ngx_resolver | 小 | — |
| 3 | `max_ranges` 指令（multipart 区间上限） | range 模块 | 小 | — |
| 4 | error_log 多条指令 + `server_name default_server` 标志 | core/ssl | 小 | — |
| 5 | ngx-event echo EMFILE 瞬态错误处理（代码内 TODO） | — | 小 | — |
| 6 | 基准方法学：多轮取中位 + 调度对冲（会话 10 实证 run 间方差 ±50%） | — | 小 | 脚本层；为 P2 性能项提供可信度量 |

### P1 生产可用性（建议第二批）

| # | 任务 | nginx 对照 | 规模 | 依赖/备注 |
|---|---|---|---|---|
| 7 | `proxy_next_upstream`/`_tries`/`_timeout` 指令组 + `max_fails`/`fail_timeout`/`down` 健康标记 | ngx_http_upstream | 中 | 重试骨架已有（PeerMeta），补指令与状态机 |
| 8 | upstream 调度算法：`least_conn` / `ip_hash` / `hash` / `random` | upstream 算法模块 | 中 | 与 #7 同域，宜同批 |
| 9 | `log_format` 自定义格式（含时区换算） | ngx_http_log_module | 中 | 完整变量版依赖 P2 #10；先做固定段+已知变量子集 |
| 10 | TLS 完善：SNI 优先选 server、正则 server_name、最长后缀优先 | ngx_http_ssl_module | 小-中 | — |
| 11 | `SO_REUSEPORT` / `reuseport` 指令 | listener | 小 | — |

### P2 解锁与性能（建议第三批）

| # | 任务 | nginx 对照 | 规模 | 依赖/备注 |
|---|---|---|---|---|
| 12 | **变量解析层**（`$host`/`$uri`/`${name}` 字母名、sub_filter/proxy 变量） | ngx_http_variables + script 引擎 | 大 | **解锁项**：完成后 #9 全量版、sub_filter `$var`、proxy_pass 变量 URI 一并打通 |
| 13 | gzip 完善：流式文件压缩、`gzip_types` 通配、206 交互 | ngx_http_gzip_filter | 中 | 流式压缩需与输出过滤链协调（现互斥回退） |
| 14 | TLS-h2 proxy_pass（现 501）+ h2 上游池复用 + 异步 DNS | h2c 实现扩展 | 中 | — |
| 15 | h2 PRIORITY 带宽分配 + priority_limit（现 rank/rel 仅排序） | ngx_http_v2 优先级树 | 中 | — |
| 16 | **sendfile/splice 零拷贝**（io_uring splice） | — | 中 | 大文件性能根因项；用 P0 #6 的方法学验证收益 |

### P3 工程化（按需）

| # | 任务 | 说明 |
|---|---|---|
| 17 | 安装/打包：install 脚本、systemd unit、deb/rpm | 现仅裸二进制 |
| 18 | 覆盖率补强：master.rs fork/kill 故障注入测试（现 92.34%，余留集中于此） | 测试基建 |

### 建议执行顺序

**P0（#1–#6 一批）→ P1（#7+#8 同批、#9–#11）→ P2（#12 变量层先行，
随后 #13/#14/#15/#16）→ P3**。每批完成即全量测试 + CI + 文档同步 +
独立 commit（沿用既有约定）。

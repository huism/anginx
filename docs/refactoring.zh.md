# 重构专项：nginx 对照的模块组织

> 🌐 **English** (default): [refactoring](refactoring.md) | 中文

> **状态：2026-12-31（会话 46）已批准。** 用户授权本专项自主执行
> ——无需逐步确认；给出设计方案、在此保存纪律，随后直接执行开发/
> 测试等全部工作。本文件记录设计方案、不可突破底线、阶段计划与
> 进度日志。**续作任何重构工作前先读本文件。**

## 1. 目标

用户定义（2026-12-31），并参考 `rust-code-review` skill 检视清单
作为补充检视输入：

1. **nginx 对照组织**——模块与代码组织方式参考 nginx 源码结构
   （`vendor/nginx-1.27.4/`）
2. 功能模块之间**低耦合高内聚**
3. **避免大文件**——沿职责边界拆分。注意 skill 的细化：目标是
   职责对齐的文件，不是行数阈值——nginx 自身也有大型单职责文件
   （`ngx_http_core_module.c` 约 7.7k 行）；反模式是 22k 行混合
   八个域的单文件
4. 功能不变的前提下**更加 Rust 语言特性化**（所有权/借用、枚举
   状态机、类型系统、零成本抽象——遵循项目"Rust 最优复刻"约定）
5. **必要的模块抽象**隔离真实的变化边界——不做凭感觉的
   trait/层级堆砌；抽象必须减少重复变化或隔离真实边界
6. **测试随功能特性模块化**、高覆盖率（单元测试跟随模块、
   集成/e2e 入 `tests/`、共享 harness 去重）

## 2. 不可突破底线（invariants）

1. **功能不能改错。** 可观察语义保持一致：错误语义、边界值、
   顺序、序列化、并发行为、公共 API、热路径开销。现有 workspace
   测试套件即行为锁；仅在发现覆盖缺口时（证据驱动）补
   characterization 测试。
2. **每次修改代码前充分调研**——阅读对应 nginx 源码 + 协议语义
   相关处网络搜索（项目纪律第 10 条）。调研结论带证据记录
   （含被证伪假设）到切片 commit/PR 描述与进度日志（§8）。
3. **双环境验证**——阶段门禁在开发 VM（colima）跑全量套件，**并**
   验证演示服务器环境（部署最新二进制 + example 套件 + 冒烟）。
   每个阶段边界跑 VM example 套件。
4. **仓库纪律照常适用**——从最新 main 新建分支；commit 格式
   `<type>: <简述>` + trailer；commit 卫生（一个完整改动、合并前
   整理中间提交）；squash 合并主题不带 `(#N)`；双语文档同一
   commit 同步；代码注释英文；经 PR 合入 main。

## 3. 基线盘点（会话 46 证据）

| 文件 | 行数 | 内容 | 内联测试 |
|---|---|---|---|
| `ngx-http/src/http_server.rs` | 22,438 | 类型定义 ~1,930 行；`impl HttpServer` ~8,760 行（150 方法）；自由函数 ~320 行；内联测试 ~11,290 行 | 193 |
| `ngx-http/src/config.rs` | 5,160 | 配置类型 ~640；server/location 匹配+合并 ~620；指令解析 ~990；`ConfigError` ~120；测试 ~2,480 | 66 |
| `ngx-http/src/modules/builtin.rs` | 2,483 | 10 个模块 struct + phase/filter/log 处理器（core/ssl/access_log/gzip/sub_filter/try_files/proxy/fastcgi/static/concat） | — |
| `ngx-http/src/h2/conn.rs` | 2,183 | `H2Conn` 线级状态机 + 帧分发 | 29 |
| `ngx-http/src/static_mod.rs` | 1,824 | 静态服务：路径映射/alias/range/autoindex/etag/304 | 32 |
| `ngx-http/src/fastcgi.rs` | 1,415 | FastCGI 协议层（记录帧/请求组装/响应扫描器/头部解析器） | 21 |
| `ngx-main/src/master.rs` | 1,397 | master/worker 进程周期 + 信号 | 16 |
| `ngx-main/tests/master_e2e.rs` | 1,310 | master/worker e2e | 18 |

- 测试基线：workspace 803 通过（会话 45 libtest 计数）；源码中
  `#[test]`/`#[tokio::test]` 属性 710 个（差值含文档测试与
  harness 计数口径）。
- `http_server` 对外表面极窄：文件外仅引用 `HttpServer`、
  `ServerHandle`、`WORKER_SIGNAL_SET`（`ngx-main/src/master.rs`、
  `ngx-http/tests/modules_assembly.rs`）——内部重组风险可控。
- 覆盖率基线：行 91.99% / 区域 91.77%（会话 28 llvm-cov）——
  阶段 E 复测。

## 4. 支配拆分策略的私有限制

`HttpServer` 携带 ~35 个**私有**字段，跨多个域：事件核心
（ring/slab/listeners）、生命周期（draining/noaccept/
max_connections）、DNS（dns_tx/rx/cache/waiters）、deadline、
访问日志缓冲、上游调度（rr_state/peer_health）、连接池
（upstream_pool/fastcgi_pool）、在途读保留（armed_reads）、TLS
（tls_listeners/default_server_idx/listener_groups）。

Rust 可见性规则：私有项仅在其定义模块**及后代模块**可见。因此
任何触碰这些字段的 `impl HttpServer` 方法必须住在 `http_server`
模块树内。对计划的推论：

- **阶段 A 是树内纯搬移**：`http_server.rs` 变为 `http_server/`
  目录子树；类型、impl 块、常量、测试移入子模块（后代保持对父
  私有项的全部访问）。**零可见性变化、零签名变化、零逻辑变化**
  ——编译器即门禁（任何意外的耦合变化都会编译失败），测试套件
  即行为锁。
- 深度解耦（字段可见性放宽、组件 struct、trait 边界）属**阶段
  D**，证据驱动，热路径保持简单零成本。

## 5. 目标组织

### 5.1 crate 级（已对照 nginx——保持）

| crate | nginx 源码 | 职责 |
|---|---|---|
| `ngx-core` | `src/core/`、`src/os/` | 内存/buffer、链表、日志、原子、工具 |
| `ngx-event` | `src/event/`、`src/os/unix/` | 事件循环（io_uring）、定时器、信号、监听器 |
| `ngx-conf` | `src/core/ngx_conf_file.c` 等 | 配置词法/语法解析、指令注册 |
| `ngx-http` | `src/http/`、`src/http/modules/` | HTTP 解析、请求处理、功能模块 |
| `ngx-main` | `src/core/nginx.c`、`src/os/unix/ngx_process_cycle.c` | main、master/worker 模型、信号 |

### 5.2 阶段 A 目标：`ngx-http/src/http_server/` 子树

每个文件带英文 doc 注释注明 nginx `cf.` 对照。下树为目标形态而
非束缚——具体放置按内聚原则逐切片决定：

```text
http_server/
  mod.rs        — 模块文档、共享 imports/常量、Task、AcceptCtx、
                  SignalTask、HttpServer + Drop、ServerHandle、
                  WORKER_SIGNAL_SET、生命周期（bind/with_*/run/
                  handle/limits）、accept/heartbeat/signal 注册、
                  dispatch（CQE 路由）、空闲清扫、监听器组助手
                  （cf. ngx_http.c + ngx_http_request.c 骨架）
  deadline.rs   — DeadlineKind/DeadlineEntry/DeadlineTable、
                  arm/fire/check（cf. ngx_add_timer/ngx_del_timer
                  语义；心跳驱动）
  conn.rs       — ConnState、HttpConn（+Drop）、on_read/
                  feed_read_data、on_write、写完成 + 同步写快路径、
                  finish_response、commit_write、body_complete、
                  GzSink/GzStream 写路径助手
                  （cf. ngx_http_request.c 处理流 +
                  ngx_http_write_filter_module.c）
  request.rs    — 请求校验、错误页、phase/log-phase 运行器、
                  keep-alive 判定、content-length 与 URI 助手
                  （cf. ngx_http_process_request_* +
                  ngx_http_special_response.c）
  tls.rs        — TlsSession、握手完成、SNI 解析与配置构建、TLS
                  材料加载、加密路径（cf. ngx_http_ssl_module.c）
  upstream.rs   — ProxySession/phase/流状态、peer meta/health、
                  上游 RR + least-conn + hash 调度、上游连接池、
                  代理状态机全部方法（connect/send/receive/relay/
                  retry/finalize）（cf. ngx_http_upstream.c/.h +
                  ngx_http_upstream_round_robin.c）——命名取
                  upstream 而非 proxy（规避与 crate::proxy 模块别名
                  冲突 E0255，且更贴近 ngx_http_upstream.c 对照）；
                  ~2.2k 行保持单文件（单一职责——nginx 自身
                  ngx_http_upstream.c ~3.9k 行先例，判断优先于
                  行数阈值）
  fastcgi.rs    — FastcgiSession/phase/流状态、responder 池、
                  fastcgi 状态机（connect/send/receive/stream/
                  finalize）（cf. ngx_http_fastcgi_module.c）
  h2/           — 已落地为子目录（该域超 ~2k 行阈值）：
    mod.rs      — h2 任务/流类型（H2Shared、H2Op、H2Up、
                  H2UpstreamStream、H2Queued、H2ReqOutcome、
                  H2Backend）、dispatch_h2/feed_h2/
                  serve_h2_request/write_h2_frames 布线
    stream.rs   — 流 spawn/ready/complete/park/窗口机制
    upstream.rs — h2 读中继（proxy/fastcgi 后端）
                  （cf. src/http/v2/ngx_http_v2_stream.c + v2 请求
                  处理器）
  file_io.rs    — FileSess/SpliceSess、文件读与 splice 波、同步
                  文件快路径、流式启动（cf. sendfile-off 静态处理
                  路径 + ngx_http_copy_filter_module.c）
  dns.rs        — DnsJob/DnsResult/DnsCache/DnsWait/H2DnsWait、
                  drain_dns（cf. ngx_resolver 集成层；线级协议留在
                  crate::dns）
  util.rs       — socket/地址助手、fnv1a、小型自由函数
                  （peer_addr_of、set_nodelay、make_upstream_socket、
                  ci_contains、utf8_view ...）
  tests/        — 已落地为 12 文件树（193 个内联测试全数归位：
                  显式域分配表 + helper 跨域使用分析；测试零逻辑
                  变化，共享 harness 留 mod.rs——测试树仍为父模块
                  后代，私有项访问全保留）
    mod.rs      — 共享 harness（服务器构建器、HTTP 客户端助手、
                  临时目录/夹具）+ 全部域模块声明
    h1.rs       — HTTP/1.x 处理、keepalive、pipelining
    h2.rs       — HTTP/2 帧、多路复用、h2c 上游
    upstream.rs — 代理/上游/轮询/重试/连接池
    fastcgi.rs  — fastcgi 中继/池/参数/流式
    tls.rs      — TLS 握手/SNI/材料
    static_file.rs — 静态服务、range、autoindex、etag
    filters.rs  — 头部/体过滤链（gzip、sub_filter、chunked、
                  headers-last 等）
    timeout.rs  — deadline、keepalive/请求头超时、drain
    request.rs  — 请求行/头部解析边界、方法/URI 处理、错误页
    server.rs   — 服务器级行为（虚拟主机、listen 选项、
                  worker/生命周期面）
    misc.rs     — 工具、日志、池、杂项单元级测试
```

线级协议模块保持原位：`parse/`（cf. `ngx_http_parse.c`）、
`h2/{frame,hpack,conn}`（cf. `src/http/v2/`）、顶层 `proxy.rs`/
`fastcgi.rs` 协议层、`chunked.rs`、`uri.rs`、`response.rs`、
`access_log.rs`、`gzip.rs`、`http_date.rs`、`variables.rs`、
`dns.rs`、`static_mod.rs`、`modules/`。

### 5.3 阶段 B 目标

```text
config/                     （cf. ngx_conf_file.c + core 模块配置侧）
  mod.rs   — pub 再导出（crate::config::* 路径保持稳定）
  types.rs — 配置 struct 与 override
  server.rs— ServerConfig/LocationConfig + 名字/location 匹配
  parse.rs — 指令解析（parse_http*、unknown_directive 等）
  error.rs — ConfigError
  tests/   — 66 个内联测试按域拆分

modules/                    （cf. src/http/modules/——每模块一文件）
  mod.rs        — 注册表、phase 引擎、scope、上下文、plan
  core.rs       — CoreModule（cf. ngx_http_core_module.c）
  ssl.rs        — SslModule（cf. ngx_http_ssl_module.c 指令侧）
  access_log.rs — AccessLogModule（cf. ngx_http_log_module.c）
  gzip.rs       — GzipModule（cf. ngx_http_gzip_module.c）
  sub_filter.rs — SubFilterModule（cf. ngx_http_sub_filter_module.c）
  try_files.rs  — TryFilesModule
  proxy.rs      — ProxyModule（cf. ngx_http_proxy_module.c）
  fastcgi.rs    — FastcgiModule（指令/参数侧）
  static.rs     — StaticModule（cf. ngx_http_static_module.c）
  concat.rs     — ConcatModule
```

### 5.4 阶段 C 目标（逐项评估、证据驱动）

- `fastcgi.rs` → `fastcgi/` 目录（协议层文件）——若阶段 A 的服务
  机制拆分后其内聚度足够
- `static_mod.rs`（1,824）→ 沿 range/autoindex/etag/alias 边界拆分，
  或移入 `modules/`——按使用分析决定
- `h2/conn.rs`（2,183）——nginx 自身 `ngx_http_v2.c` 约 4.6k 行；
  仅在跨越职责边界时拆分
- `ngx-main/src/master.rs`（1,397）——cf. `ngx_process_cycle.c`
  （nginx 约 1.7k 行）；仅在有真实边界证据时拆分
- DNS 整合审查：`crate::dns`（线级）vs `http_server/dns.rs`
  （缓存/集成）vs `config` resolver 类型——一个连贯的 resolver 叙事

## 6. 阶段计划

| 阶段 | 分支 | 范围 | 门禁 |
|---|---|---|---|
| A | `refactor/split-http-server` | `http_server.rs`（22.4k）拆解为 §5.2 子树；其 193 个内联测试按域拆入 `tests/` | VM 全量套件绿；fmt/clippy 清洁；VM example 套件；演示服务器部署 + 套件 + 冒烟 |
| B | `refactor/split-config-modules` | `config.rs`（5.2k）→ `config/`；`modules/builtin.rs`（2.5k）→ 每模块一文件 | 同上 |
| C | `refactor/split-remaining-large` | §5.4 各项，证据驱动 | 同上 |
| D | `refactor/decouple-server-state` | `HttpServer` 内耦合削减：状态组件化（池/deadline/DNS 为带行为的自有子结构），trait 边界仅隔离真实变化原因；热路径保持零成本 | 同上 + 基准 sanity（相对会话 45 数字无回归） |
| E | `refactor/rust-idiomatic-coverage` | rust-code-review 清单审查（错误处理、枚举状态机、迭代器机会、`unsafe` 逐点论证审计）；测试覆盖审计 + llvm-cov 复测；最终双环境验证 | 同上 + 覆盖率报告 |

阶段按序执行；前一阶段合入后下一阶段才开始（main 保持绿色）。
每阶段自身再分小可验证切片。

## 7. 切片工作流与验证矩阵

每个切片：

1. **调研**——被搬移代码的 nginx `cf.` 对照（协议语义相关处 +
   网络搜索）；结论记录。
2. **搬移**——纯代码移动；无签名/逻辑变化；注释语言纪律（注释
   英文、字符串中文）。
3. **VM 门禁**——`cargo check` → 定向测试 → workspace 全量套件
   （`scripts/dev.sh test --workspace`）；`cargo fmt`；
   `cargo clippy` 无警告。
4. 阶段边界追加：VM example 套件（`example/deploy.sh` +
   `example/test.sh`）；演示服务器环境（部署最新二进制、example
   套件、冒烟）。
5. **整理 + 合并**——中间提交 squash 为少量准确提交（主题不带
   `(#N)`），双语文档同一 commit 同步，PROGRESS.md 会话记录，
   发现的问题（含未修改）记 ISSUES.md，PR → CI → squash 合并。

性能注记：重构不得使已测基线回归（会话 45：B 74–79% / D
89–92% of nginx，中位数）。阶段 D/E 门禁含基准 sanity 运行；
触碰热路径的切片视可行用 bench harness 交叉核对。

## 8. 进度日志

- **会话 46（2026-12-31）**：盘点（§3）+ 设计 + 纪律记录；改动前
  在开发 VM 复跑基线 workspace 套件。阶段 A 启动：`http_server.rs`
  向 §5.2 子树分解。
- **会话 46，阶段 A 落地**：`refactor/split-http-server` 上 6 切片
  （脚手架 → 叶子域 → 大域 → 测试迁移 → 测试按域拆分 → h2 细分）；
  最终形态 `http_server/` 下 25 文件（最大 2,325 =
  `tests/upstream.rs`），mod.rs 1,071 行。相对 §5.2 目标树的偏差
  均已在上方记录：`upstream.rs` 命名（E0255 vs `crate::proxy` 别名，
  ~2.2k 行保持单文件）、`h2/` 按计划细分、`tests/` 落地多 3 个域
  文件（filters/request/server）。每切片门禁：workspace 套件
  803/803 ×6、lib/unittests 双模式零警告、clippy
  `--all-targets -D warnings`、fmt 清洁。双环境验证通过：VM（套件 +
  example 101/101 + 演示站重启冒烟）与演示服务器（重建 + 套件
  101/101 + 演示站重启 + 部署冒烟含公网端点）。完整叙事见
  `docs/PROGRESS.md` 会话 46 记录；PR #45。
- **会话 46，阶段 B 启动**：PR #44/#45 已合入 main
  （5c00e86/dc6ea3a）；分支 `refactor/split-config-modules` 自 main
  创建。盘点：`config.rs` 5,160——常量 ~19 / HttpConfig struct ~79 /
  配置 struct+override+resolver ~560 / ServerConfig·LocationConfig·
  CompiledRegex+匹配 ~490 / impl HttpConfig ×2（effective_* 解析 +
  find_* 查找）~375 / ConfigError ~119 / 解析入口+指令助手 ~980 /
  **66 内联测试 ~2,483**。`modules/builtin.rs` 2,483——10 模块
  struct+命令表+处理器（Core 420 / Fastcgi 323 / Proxy 198 /
  TryFiles 189 / SubFilter 158 / Concat 138 / Gzip 123 / AccessLog
  119 / Static 56 / Ssl 55）/ default_modules+default_registry 装配
  ~25 / **7 内联测试 ~645**。`modules/mod.rs` 843（注册表/phase
  引擎/scope/上下文/助手 + 5 测试 + `pub use builtin::*`）。切片
  计划：**B1** 脚手架（config.rs → config/mod.rs 纯移动）→ **B2**
  config 子树（mod.rs 再导出 / types.rs / http.rs——HttpConfig+解析+
  查找，与 struct 属不同变化原因，故 §5.3 树按内聚增加 http.rs /
  server.rs / parse.rs / error.rs；再导出逐项镜像原可见性——
  `pub use` 与 `pub(crate) use` 区分——`crate::config::*` 路径与 API
  面保持稳定）→ **B3** config 测试按域拆分（66）→ **B4** builtin
  按模块文件（先小六件，后 core/proxy/fastcgi；
  default_modules/default_registry → mod.rs 作注册装配点，cf.
  ngx_http.c 的 `ngx_http_modules[]`；模块 struct 再导出保持
  `crate::modules::*` 路径稳定）。注意项：`static` 是 Rust 关键字
  ——modules/static.rs 需 `mod r#static;` 或改名（B4 时验证）；
  私有助手函数须与使用者同驻或加 `pub(in crate::config)` 供跨子
  模块/测试访问（阶段 A E0624 教训）；config 测试位于
  config::tests（config 的后代），parse/server 子模块的私有项对其
  不可见，须按需放宽。- **会话 46，阶段 B 落地**：`refactor/split-config-modules` 上 5 提交
  （启动盘点 → B1 脚手架 → B2 config 子树 → B3 config 测试按域拆分 →
  B4 builtin 每模块文件）；PR #46。最终形态：`config/` = mod.rs 94 行
  （模块文档 + 可见性镜像再导出 + 6 个 DEFAULT_* 常量 + tests 声明）+
  error 112 / http 469 / types 590 / server 579 / parse 965 + tests/ 6
  文件（共享 harness mod 33 + parse 29 / server 8 / http 7 / upstream
  14 / fastcgi 8 = 66 测试）。`modules/` = 10 模块文件（core 433 /
  fastcgi 514 / sub_filter 372 / gzip 243 / proxy 206 / try_files 197 /
  access_log 192 / concat 139 / static 64 / ssl 61——每文件英文 doc 头 +
  nginx cf. 对照）+ testkit.rs（#[cfg(test)] 共享 harness：5 个构建器，
  pub 注入）+ mod.rs（注册表/phase 引擎/scopes + 10 个 mod 声明 + 10 个
  struct 再导出 + default_modules/default_registry 装配——注册装配点，
  cf. ngx_modules[] 顺序契约）+ 内联注册测试保持。相对 §5.3 设计树
  偏差：config 增 http.rs（HttpConfig + effective 解析/查找与 struct
  属不同变化原因）；7 个 builtin 测试同址驻留 4 个受测模块（直接调用
  簇私有 handler——同址保持私有零放宽，单元测试跟随源码）；5 个共享
  构建器入 testkit.rs 而非 tests/ 树；`static` 模块 = `mod r#static;`
  （关键字——rustc 文件查找经临时实验验证）。机制与教训：可见性镜像
  再导出（pub use 与 pub(crate) use 逐项对应原可见性——crate::config::*
  与 crate::modules::* 路径及 API 面稳定）；rustfmt 折叠长 use 组（表面
  扫描须支持多行组）；测试块缩进导入对行首导入解析不可见（仅去缩进
  测试头部区域——函数体内局部 use 不提升）；`use super::*;` 解析 base
  为 "super::*"（须过滤以 "*" 结尾的 base，否则 glob 泄漏进渲染导入）；
  重复 pool 条目渲染两次 → E0252（按 (base, members) 去重）；仅测试
  使用导入置测试本地（lib/test 双模式警告分离）；需求分析的注释误报
  逐文件修剪；QUIT 重启运维教训（细节存本地记忆不入仓库）：须向
  MASTER pid 发信号——QUIT worker 会令 master 存活并重生旧二进制
  worker 占住端口（新实例 bind EADDRINUSE）；排干等待须在 master 或
  worker 存活期间轮询、确认端口释放后再重启。每切片门禁：workspace
  套件 803/803 ×4、双模式零警告、clippy --all-targets -D warnings、fmt
  清洁。双环境验证通过：VM（套件 + example 套件 101/101 + 演示站实例
  重启、部署冒烟通过、新鲜 inode）与演示服务器（重建 + deploy 退出码
  0 + 套件 101/101 + 演示站重启 + 部署冒烟含公网端点通过、新鲜
  inode）。

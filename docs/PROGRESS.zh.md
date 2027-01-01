# 开发进度日志

> 🌐 **English** (default): [PROGRESS](PROGRESS.md) | 中文

> **每次开发会话结束必须更新本文件。** 续作时先读本文件的"当前状态"和"下一步"。

## 当前状态

- **里程碑**：**M0–M8 全部 ✅**；**M9 ✅**（质量与性能：CI 完善/
  基准测试/用户手册 + 附加功能 close_notify、location 精确/^~/正则
  匹配、HTTP/1.1 pipelining）。架构性遗留项（流式三件套、h2
  proxy_pass 等）移入长期 backlog——依据见基准报告（缓冲架构无
  功能缺口；吞吐数据已被会话 22 更新——见报告会话 22 节与下方
  "最后更新"条目）
- **最后更新**：2026-12-31（会话 46：**重构专项——阶段 A + B 落地：http_server.rs（22,438 行）→ nginx 对照模块树（25 文件、最大 2,325；已合并 PR #44/#45）；config.rs（5,160）→ config/ 子树（mod 94 + error/http/types/server/parse + tests/ 66 按域）与 modules/builtin.rs（2,483）→ 10 每模块文件 + testkit.rs + mod.rs 注册装配（PR #46）——纯代码搬移零逻辑变化；每切片 workspace 套件 803/803；双环境验证通过；设计+纪律存 docs/refactoring.md——详情见下方会话 46 记录**。会话 45：**外部依赖项了结——CI remote 化已验证（Actions 启用、ci.yml 于每个 PR 与 main push 运行）；演示套件两环境以最新 main 二进制重跑（example 套件 101/101 + 部署冒烟）；wrk 基准经发行版官方包解锁——harness `GEN=wrk`（keep-alive 原生 B/D 交叉验证）+ `ONLY=` 过滤落地；同日 3 轮中位数：B 74-79% / D 89-92%（nginx 对比），两生成器相差 ~4.5pp 内；同会话补遗落地 sub_filter 流式门修复（三处流式中继资格判定扩展 sub_filter 适用检查——gzip 门先例，激活替换时改走缓冲路径而非静默跳过；`sub_filter_filter` 头部清除对齐 nginx；+5 测试，workspace 798 → 803）——详情见下方会话 45 记录**。会话 44：**FastCGI h2 客户端支持——FastCGI v1 的最后余留项：h2 流任务携带 fastcgi 后端（共享 h2 线级管线上的后端枚举）、流式中继对齐 + 缓冲回落（h2 线级头部规则）、h2 完成处 keep_conn 回池、上游写 EAGAIN 重试；测试驱动 + 双环境真实 php-fpm e2e；workspace 786 → 798、clippy/fmt 清洁——详情见下方会话 44 记录**。会话 43：**FastCGI 流式中继（余留 C1）——镜像代理中继的增量响应中继：增量头部解析（可选状态行 / php-fpm `Status:` 头形态）、END_REQUEST 键控终止、gzip 门控缓冲回落、流收尾时 keep_conn 回池；测试驱动 + 双环境真实 php-fpm e2e；workspace 770 → 786、clippy/fmt 清洁——详情见下方会话 43 记录**。会话 42：**FastCGI keepalive——`fastcgi_keep_conn` + 响应端连接池（单目标复用，相对 nginx 仅上游组缓存的增强），测试驱动 + 双环境真实 php-fpm e2e；workspace 765 → 770、clippy/fmt 清洁——详情见下方会话 42 记录**。会话 41：**七 PR 弧线——reload 监听集 EADDRINUSE 修复 + fork 测试挂起根因（PR #29/#30）、虚拟主机 SNI/Host 监听器作用域 + 端口剥离（#31）、FastCGI 模块补全：`fastcgi_index`（#32）、`fastcgi_*_timeout` 分阶段指令（#33）、变量 `fastcgi_param` 值（#34）与 unix socket `fastcgi_pass` 目标（#35）；workspace 746 → 765、clippy/fmt 清洁；逐项双环境（开发 VM + 演示服务器）真实 php-fpm e2e——详情见下方会话 41 记录**。会话 40：**FastCGI 模块（形态B）落地——完整协议层（记录帧 / 请求组装 / 增量响应扫描器 / 状态推断含 php-fpm `Status:` 头形态）、`fastcgi_pass` / `fastcgi_param` / `fastcgi_split_path_info` 指令与继承、`FastcgiSession` 管线状态机（gzip 过滤链生效；h2 → 501）；workspace 722 → 746、clippy/fmt 清洁；开发 VM 真实 php-fpm 8.3 e2e 验证（参数精确、404 透传、split path info）；演示站点经 anginx 部署于 VM（安装向导自动化、首页 / 文章 / feed / 管理控制台全验证）；PR #25 已合并、服务器以新 main 重部署（套件 101/101 + QUIT 排干 PASS + 存活全 200）且演示站点同步部署于服务器（公网暴露待安全组放行 18098）——详情见下方会话 40 记录**。会话 39：**example 数据量测试扩展——后端 `/api/data` 确定性批量载荷端点 + test.sh J 组（13 项断言：1MiB 代理响应 h1/h2c/TLS-h2 sha256、256KiB chunked 流式、gzip 大 JSON 代理、1MiB 请求体 CL/chunked/h2c、client_max_body_size 边界、并发 4×1MiB 下载、h2 多路复用）→ 套件 88 → 101 全过；新测试暴露三个真实缺陷并全部修复：h2 流级接收窗口从不补给（单流上传超 64KiB 停滞）、chunked 请求体限制按原始编码缓冲判定（nginx 按解码总量）、gzip 从不作用于代理响应（过滤链被绕过——流式资格门 + finish_proxy 过滤链 + CL/TE 清除）；workspace 719 → 722 测试全过；详情见下方会话 39 记录**。会话 38：**CI h2 窗口测试 flake 根因定位并修复——curl ≥ 8.16 建流时即补充流接收窗（opening 批次内两条 WINDOW_UPDATE，各 +10420225）；anginx 的流窗表项原在 dispatch 时懒创建——两条更新按未知流被丢弃，门控中继发满恰好一个窗口（65536 字节 = CI 签名）后停放于 truth 0，客户端缓存已达目标永不再补充；修复：表项随流打开创建（`on_headers`）——增量随到随落，真正未知流仍丢弃（RFC §6.9）；作为加固保留：EAGAIN→POLLOUT 写路径对齐（ngx_retry_write）+ 停放决策 credit 复查；回归单元测试（负对照已验证）+ 3 项 socket 压力测试；CI 负载复现 7–9/10 → 0/5；workspace 715 → 719 测试全过；详情见下方会话 38 记录**。会话 37：**台账尾部两项——（1）gzip 偶发失败观察以不可复现关闭（连续 10 轮全量套件并行运行，测试代码审查为构造性确定性）；（2）B/D 余差以静态文件 open-first 重构推进——`serve_path` 先 open 并 fstat 句柄（每请求一次路径查找，ngx_http_static_handler 形态），句柄随响应携带（`StreamedFile.fh`）贯通全部消费方；strace 验证机制、server-bound 计量 ut 持平 / st −7.1% / total −5.1%（12/12 对一致），对 nginx 差距 +29.5% → +24% 收窄；workspace 713 → 715 测试全过；详情见下方会话 37 记录**。会话 36：**无分配 `HttpResponse::serialize` 重写重始于 server-bound 协议下落地——直接字节写入替换逐行 `format!`/`to_string` 路径；计量 B 类 ut −25.4% / st 持平（−3.4%）/ total −13.1%，12/12 对一致，RPS 235k → 262k；会话 25 净回归确认为配给搅动伪影；workspace 710 → 713 测试全过；ISSUES serialize 条目了结——批次最后一项；详情见下方会话 36 记录**。会话 35：**h2 中继窗口门控——发射漏斗消耗共享镜像 credit（min(连接, 流) 窗口），窗口耗尽停放流（`H2Op::WindowWait` + `relay_hold`），conn task 于 WINDOW_UPDATE 以 NOP SQE 唤醒；单一来源记账：truth 存于 H2Conn（中继流经 dispatch 取得表项）、镜像由 stream task 递减、每次 feed 吸收消耗并覆写镜像；END_STREAM 仅骑末尾块；原始帧边界测试 + 负对照已验证；workspace 707→710 测试全过；详情见下方会话 35 记录**。会话 34：**master 无论死因均重生 worker（对照 NGX_PROCESS_RESPAWN——信号致死/非零退出）+ 崩溃循环守护（1s 窗口/连续 5 次快速死亡 → 停止重生 + 错误日志；健康间隔重置计数）；单次崩溃后服务保持可用——重生 e2e 覆盖 SIGKILL；workspace 704→707 测试全过；详情见下方会话 34 记录**。会话 33：**proxy_intercept_errors 指令——可选上游错误拦截接入全部三条上游完整响应路径（缓冲 `finish_proxy`、流式启动转发前、h2 流任务经新 `h2_fail_wa`）；命中 = 指令 on + 状态 ≥ 300 + error_page 列表匹配（会话 29 继承链）；401 拦截携带上游 WWW-Authenticate 值；默认 off 透传不变；workspace 698→704 测试全过；详情见下方会话 33 记录**。会话 32：**client_header_timeout 指令 + 请求等待 deadline——`DeadlineKind::ClientHeader` 固定绝对窗口（accept/TLS 握手、握手完成、后续周期首次部分读取、h2 预首请求等待武装；请求头完成与首个 h2 流清除）；触发：h2 → GOAWAY(PROTOCOL_ERROR)、部分请求 → 408、无请求字节 → 静默关闭——触发路径先 SHUT_RD 关读侧，armed-read 的 io_uring 文件引用不再吞掉 FIN；workspace 689→698 测试全过；新记开放台账条目一项（gzip 测试负载下偶发失败一次）；详情见下方会话 32 记录**。会话 31：**fd 关闭验证易感单元测试加固——2026-12-29 两 `proxy_session` 测试经 socketpair 对端探测关闭（`MSG_DONTWAIT` recv → EOF）替代裸 fd 编号断言——并行套件下无竞态；生产代码不变；proxy_session 组连续 10 轮全量并行负载全绿，workspace 689/689；ISSUES 台账批量了结由此开启（用户指示“全部完成”）；详情见下方会话 31 记录**。会话 30：**空闲 h2 连接的优雅排干 + 心跳空闲回收——`H2Shared.idle_since` 于末流完成时盖章（对照 ngx_http_v2_handle_connection 的 keepalive 武装），≈1s 心跳扫描回收空闲超过 keepalive_timeout 的连接（排干期间立即关闭，对照 ngx_exiting），`close_idle_connections` 纳入空闲 h2 连接（QUIT 排干不再悬挂于浏览器空闲 keepalive）；修复排队延续的单活动流约束缺口（busy/active 重申）；conn 读缓冲保留加固（Box→Arc + armed_reads——会话 28 模式的 conn 侧）；workspace 687→689 测试全过；演示服务器 QUIT 排干验证随下次重部署执行**。会话 29：**error_page 拦截上游产生的 5xx——合成失败路径（代理超时、h2 流、chunked body 错误、h2 请求错误）经 location 继承链解析 error_page 列表（此前仅 http 级——server/location 配置被静默跳过）；缓冲代理完整路径对真实上游响应原样透传（`proxy_intercept_errors` off 默认——与流式路径一致）；`=code` 覆盖 + 自定义页发送经 h1 + h2c 验证；workspace 683→687 测试全过；4 项新单元测试；演示套件期望更新（检查 86 → 88，服务器重部署 + 运行待执行）；新记开放台账条目一项（`proxy_intercept_errors` 指令未实现）；详情见下方会话 29 记录**。会话 28：**演示站浏览器级修复——h2 帧层（HEADERS 内联 PRIORITY 剥离 + 优先级折叠、PRIORITY 帧长度 RFC 合规 5 字节）、h2 发送窗口余量推送（复用连接传输死锁）、失败流上游 fd 不回池（池污染 → 静默 502）、TLS 大 body 截断（rustls 64 KiB 发送缓冲限额 → feed-and-drain 循环）、armed-read buffer UAF（armed_reads registry → worker SIGSEGV）、EINTR 重试、chunked release panic、TLS 演示 conf 功能镜像 + 套件扩展；新记开放观察两项（error_page 不拦截上游 5xx——vendor 核实偏差；master 不重生信号致死 worker——刻意偏差）；分支 `fix/h2-gzip-materialize`；workspace 672→679 测试全过；演示套件 86/86 ×3 轮 + Edge 浏览器测试全绿；详情见下方会话 28 记录**。会话 27 之二：**演示站 HTTPS 修复——h2 + gzip 物化修复（空白页层：`materialize` 在已宣告 `Content-Encoding: gzip` 下压缩 body）+ TLS ALPN 双协议修复（h2 + http/1.1——此前 http/1.1-only 客户端握手被拒）+ 演示套件扩展 70 → 81（浏览器场景 HTTPS 回归）；新记开放台账条目一项（优雅排干排除空闲 h2 连接——QUIT 悬挂于浏览器 keepalive）；分支 `fix/h2-gzip-materialize`；workspace 669→672 测试全过；详情见下方会话 27 记录（二）**。会话 27 之一（分支 `fix/h2-browser-compat`，PR #10——已合并）：h2 帧层修复（跨读边界帧重组 + 协议错误 GOAWAY；内联 PRIORITY 字段剥离已随合并去重、以会话 28 的 conn.rs 折叠为准——合并后 workspace 683/683）。会话 26（2026-12-29）：**B/D 专项——余留目标全部落地（解析/查找常数因子 + 代理每请求机械，一组零分配热路径改动）；server-bound（并行 ab）计量协议消除配给搅动伪影——B ut −13.4% / total −5.8%、D ut −13.3% / total −2.6%，全对一致；分支 commit 已合并并推送**——分支 `perf/bd-hotpath-microopt`；workspace 665/665；详情见下方会话 26 记录）。会话 25：**B/D 微优化专项开启——系统调用合并落地（每请求文件调用 6 → 3，B 类 CPU/req −16.5%）+ 构造侧分配清理落地（计量中性、按机械保留）；无分配 serialize 重写经调查回退（净回归——perf 后续定位机制候选：ab 配给负载下的配给搅动）**——分支 `perf/bd-hotpath-microopt`；workspace 664/664；详情见下方会话 25 记录）。会话 24：**问题台账条目——心跳驱动 deadline 跟踪替换每请求超时 SQE**（分支 `perf/timeout-sqe-heartbeat`）：台账"超时 SQE 累积"与"listener.rs 过期注释"两条目落地；新记开放条目一项（`close_fd` 单元测试易感——fd 复用竞态，先于本改动存在）；workspace 664→668 测试全过；演示套件 70/70；详情见下方会话 24 记录）。会话 23：**io_uring 突发语义核验 + 突发流量应对方案起草**——仅文档会话；方案见 `docs/burst-handling.zh.md`，实施按用户决定排队；详情见下方会话 23 记录）。会话 22：**性能专项——可复现性基建 +
  handler 上下文 IO 优化**（分支 `perf/bench-repro-static-fastpath`）：
  bench-m9.sh 升级（CPU 钉核、足量预热、≥3s 运行时长、合理性过滤、
  CV% 指标、环境快照）；四项波次模型优化对照 nginx handler 上下文
  IO——同步文件快路径（≤64KiB 内联读）、同步写快路径（≤64KiB 非
  TLS 直接 `write(2)` + 内联完成转移，管道深度界限 16）、256KiB
  FileSess 块缓冲、同步上游请求写（D：4→3 波）。结果（ROUNDS=5
  中位数、钉核）：A 102.2 / B 89.9 / C 101.3 / D 94.0 / F 99.1 /
  G 98.2%（会话起始基线：A 91.1 / B 65.4 / C 88.2 / D 96.8 /
  F 80.9 / G 97.0）——六场景中四个处于 ≥99% 线或线上；B/D 低于线，
  根因定位为每请求 CPU（实测 +68%：12.6 vs 7.5µs），目标已识别、
  专项后续已排队。新记开放问题两项（超时 SQE 累积；B/D 热路径
  差距）。workspace 661→663 测试全过；clippy 零警告；可视化压测组件
  追加于 `example/bench`（仪表盘 + 控制面，双语 README）。会话 21：**http_429 类缺口修复——
  FT_HTTP_429（0x400，nginx 值）+ 解析 token + 状态臂；`updating`
  token 有意不接纳（cache 专属——无 proxy_cache 时空转，常量处
  注记）；directive-group 测试扩展 + 429 重试集成测试。ISSUES
  开放区现空**。workspace 660→661 测试全过。会话 20：**上游健康计数修复（用户
  确认继续）——状态码类重试按类标记（5xx 计入 max_fails；403/404
  不计）、连接级失败无重试 follow 时也计数、送达复位条件化（仅
  重探测）；Complete 路径状态重试死代码发现并修复（parse 将状态
  行 take 进产品）；新开放问题入账：http_429 类缺失（指令面扩大
  ——待用户决策）**。workspace 656→660 测试全过。会话 19：**四项
  整理问题全部修复
  （`fix/issues-roadmap-followup`）——流式路径状态码类重试
  （决策移至流式启动处、体达客户端前；>8KB 流式 502 回归
  测试）；cached 重试 bump 门控于单服务器组（多服务器预算
  保持 N——tried 掩码等价）；proxy_pass 变量 args 透传按用户
  决策保留为有意偏差（代码注释 + user-guide §8 成文）；
  user-guide §8 priority_limit 行修正（中英）+ 新增 proxy_pass
  URI 偏差行；流式部分写会话丢失修复（worker panic 易感根因——
  附回归测试）。新开放问题入账：5xx 健康计数（nginx 将 5xx 计入
  max_fails；anginx 清零 fails）**；workspace 653→656 测试全过。
  会话 18：**ROADMAP/ISSUES 整理——
  梳理两份文档的当前开放问题与后续任务；记录一项新开放文档准确性
  bug（user-guide §8 称 priority_limit 未实现——实已实现，经代码+
  测试证实），对照 vendor 澄清 ROADMAP h2 PRIORITY 任务池与
  backlog 矛盾（priority_limit + 串行等待队列权重排序已落地；nginx
  对输出帧队列与等待队列均按 rel_weight 排序）；CI remote 解锁
  （SSH remote + ci.yml + PR #1–#4）。代码修复待用户确认**。
  会话 17：**example demo 检视——三处
  修复（带回归覆盖）：deploy.sh 相对路径致证书/演示大文件写出
  example/ 外；proxy_pass 变量模板泄漏 location 尾部进末位查询
  参数（nginx 原样使用求值后 URI）；upstream 重试 cached 连接
  bump 应用于所有类（nginx 仅 FT_ERROR——单服务器组读超时不再
  重试**；demo 套件 64→65 断言、workspace 651→653 测试全过。
  另将**问题记录与 commit 卫生纪律**成文（新增双语文问题台账
  `docs/ISSUES.zh.md`；本分支 commit 按新规审视并合并为 1 个）。
  会话 16：**分支纪律成文；example 初次部署测试失败根因定位——
  worker SIGSEGV：io_uring 武装 read 延迟拷贝堆损坏——shutdown-
  first 修复；daemon 模式 bind 失败改为前台可见（bind 前置
  daemonize，对照 ngx_init_cycle→ngx_daemon）**，各带回归测试。会话 15：示例站更新至当前功能特性集；h2 失败切换
  diff 代码评审——P2 fd 双重关闭 + 三项 P3 修复（带回归测试）；
  全仓库代码注释英文化（~2450 行）；注释语言规则扩展至全部代码
  注释。会话 14：候选任务池全部完成——P0 #1–#6、P1 #7–#11、
  P2 #12–#16、P3 #17–#18 全数落地，逐项独立 commit。会话 13：
  双语文档、英文默认。会话 12：程序统一命名 `anginx`。会话 11：
  rustdoc 全量英文化。会话 10：测试补强 + 压测 + 环境解构——
  覆盖率 91.64%→92.34%；脚本/测试/压测改为 Linux 直接运行，
  本地辅助不入 git）
- **crate 命名**：内部 crate 统一 `ngx-*` 功能域命名——
  原 `crates/ioring-nginx` 已更名 `crates/ngx-main`；产物二进制名即
  统一程序名 **`anginx`**（2026-12-28 用户定名；版本横幅 /
  Server 头 / 文档一致；仓库目录名不变。沿革：`ioring-nginx` →
  `iouring-nginx`（12-27）→ `anginx`（12-28））
- **测试基线**：Linux 内 **664 测试全过**（workspace 单元 + 集成 +
  doctest，会话 25 计数——main 基；改动 #1 为行为保持优化，不增测试）；宿主机纯逻辑子集跨平台；clippy
  --all-targets 零警告；cargo fmt 通过；**区域覆盖率 91.71% /
  行 92.31%（会话 14 复测；master.rs 经 fork/收割故障注入强化至
  83.61% 区域——会话 10 基线行 92.34%）**

## 下一步

> **会话 46（重构专项）**：阶段 A 落地并已合并——http_server.rs
> （22,438 行）分解为 nginx 对照模块树（25 文件；193 内联测试按域
> 拆入 http_server/tests/）；设计与纪律见 docs/refactoring.zh.md。
> PR #44（设计）/ #45（实现）已合入 main（5c00e86 / dc6ea3a），
> 合并分支已清理。阶段 B 落地并已合并——config.rs（5,160）→
> config/ 子树（mod.rs 94 + error/http/types/server/parse + tests/
> 66 按域）与 modules/builtin.rs（2,483）→ 10 每模块文件 +
> testkit.rs + mod.rs 注册装配（PR #46）；纯代码搬移零逻辑变化、
> 每切片门禁 803/803 + 双环境验证通过（详情见下方会话 46 记录）。
> 后续按专项计划（docs/refactoring.zh.md §6）：C（余项大文件，
> 证据驱动）、D（服务器状态解耦）、E（Rust 特性化审查 + 覆盖率
> 复测）。下方功能/性能优先队列继续有效。
>
> **候选开发任务池已全部完成（会话 14）：P0 #1–#6、P1 #7–#11、
> P2 #12–#16、P3 #17–#18 全数落地**——见 ROADMAP.zh.md 任务池表
> 与下方会话 14 记录。**优先队列**：（1）B/D 微优化专项——**基本完成**
> （会话 25–26，分支 `perf/bd-hotpath-microopt`）：目标 1（同步文件
> 路径系统调用合并）落地——每请求文件调用 6 → 3，B 类 CPU/req
> −16.5%；构造侧分配清理落地（计量中性、按机械保留）；目标 3+4
> （解析/查找常数因子、代理每请求机械）会话 26 以一组零分配热路径
> 改动落地——server-bound 协议计量：B ut −13.4% / total −5.8%、D ut
> −13.3% / total −2.6%（全对一致）；无分配 serialize 重试**会话 36
> 落地**（分支 `perf/serialize-rewrite-retry`——直接字节写入替换逐行
> `format!` 路径；server-bound 计量 B ut −25.4% / st 持平 / total
> −13.1%，12/12 对一致；会话 25 回退确认为配给搅动伪影）；会话 37
> 以静态文件 open-first 重构推进余差（分支 `perf/bd-open-first-file-path`
> ——每请求一次路径查找 + fstat，st −7.1% / total −5.1%，12/12 对
> 一致）——余留差距已刻画（~1.0µs 用户侧常数 + ~0.7µs 环形结构侧；
> 需 perf 剖析驱动，暂缓）；（2）**突发流量
> 应对方案**（会话 23 起草——[`burst-handling.zh.md`](burst-handling.zh.md)；
> 实施按用户决定排队）：**P1 超时 SQE 重构已落地（会话 24，分支
> `perf/timeout-sqe-heartbeat`——心跳驱动 `DeadlineTable` 替换每请求
> `Timeout` SQE）**；P0 统一 ring push 失败策略（panic/停摆 →
> 干净退出 + master 重启）、P2 reuseport 每 worker accept 分发
> （可选——重评估已记录的共享 fd 偏差）与 P3 防御项按 2026-12-29
> 暂缓决定继续排队。
> 其余外部依赖项：**全部了结（会话 45）**——CI remote 已验证
> （Actions 启用；ci.yml 在每个 PR 与每次 main push 运行，run
> 历史核实含会话 44 合并）；演示套件已在两环境（VM + 演示服务器）
> 以最新 main 二进制重跑（example 套件 101/101 + 部署冒烟）；wrk 经发行版官方包
> 解锁——harness `GEN=wrk`（keep-alive 原生 B/D 交叉验证）+ `ONLY=`
> 场景过滤已落地，同日 ab 交叉核对记入基准报告会话 45 节；开放
> 代码/文档问题跟踪于 ISSUES.zh.md（截至会话 45 开放：B/D 热路径余差（~1.0µs 用户侧常数 + ~0.7µs
> 环形结构侧，需 perf 剖析驱动）；会话 44 了结 FastCGI h2 客户端
> 余留（分支 `feat/h2-fastcgi`；设计 + 实现记录见
> [`h2-fastcgi.zh.md`](h2-fastcgi.zh.md)）——FastCGI v1 范围余留
> 全部了结；会话 43 了结流式中继余留（C1——分支
> `feat/fastcgi-streaming`；设计 + 实现记录见
> [`fastcgi-streaming.zh.md`](fastcgi-streaming.zh.md)）；会话 42 了结
> FastCGI 上游 keepalive 池余留（`fastcgi_keep_conn` + 响应端连接池）；
> 会话 41 了结四项 FastCGI 台账余留——`fastcgi_index`、分阶段超时、
> 变量参数、unix socket 目标；gzip 偶发失败观察已以不可复现关闭——
> 10 轮全量套件）。HTTP/3 待重评估；动态模块/kqueue
> 不做；PQ 已排除。

以下为历史"下一步"记录（均已完成/了结）：

1. ~~流式架构三件套~~ **已完成（会话 6/7）**：io_uring 异步文件读、
   流式 proxy 回传（CL/chunked/UntilClose）、chunked 响应发送
   （基准：大文件 84% nginx——sendfile 缺位余留）
2. ~~h2 下 proxy_pass~~ **h2c scoped 实现（会话 7）**：独立流任务 +
   单活跃流 + 排队串行；偏差见 user-guide §8（TLS-h2 → 501、无池
   复用、同步 resolve）。~~无流级窗口强制~~ **已完成（会话 8）**：
   连接/流双层窗口 + INITIAL_WINDOW_SIZE 生效；~~PRIORITY 受理不调度~~
   **scoped 已完成（会话 8）**：队列依赖/权重排序
3. ~~小项清理~~ **已完成（会话 6 backlog 批次）**：SNI 多证书、
   daemon 模式、WINCH noaccept、QUIT 在途排空、chunked
   pipelining 超出字节、upstream 加权轮询、异步 DNS、h2 发送侧
   流控、worker_connections 强制；USR2 二进制升级（会话 7——
   execv + listen fd 继承 + .oldbin 让位）。余留：h2 PRIORITY
   调度（会话 8 scoped 完成）
4. CI remote 化（GitHub Actions 生效——待配置 git remote，用户已
   排除）；基准换 wrk/wrk2（外部仓库构建受安全策略限制，维持 ab）
5. 远期 backlog 其余项**已评估收官（会话 9）**：h2 PRIORITY 树 /
   alias 变量 / DNS TTL / sub_filter / concat 已完成；结构化模块
   配置维持现状（modules.md §4.1）；动态模块加载 / kqueue /
   HTTP/3 延后分析见 ROADMAP"远期延后项分析"

## M5 完成记录（2026-12-27，会话 4）

- **M5.1 proxy_pass 缓冲转发**（88955d6）：proxy.rs 纯逻辑层
  （build_proxy_request 对照 proxy_create_request：$proxy_host 端口
  规则、排除头集合、空值头跳过；响应头过滤对照 hide_headers +
  hop-by-hop；body 帧判定）；http_server 代理状态机
  （ProxyConnecting/Sending/Receiving + io_uring Connect/Read/Write；
  上游响应增量解析：状态行 + 头块行扫描 + chunked 解码/CL/UntilClose；
  502 失败路径 + error_page 后处理）；e2e x8
- **M5.2 upstream 块 + 轮询**（ed61632）：upstream 指令组
  （server addr[:port] [weight=N]，IPv6）；取模轮询；$proxy_host =
  组名（vendor 1141 行 set_vars(&url) 核对）；keepalive 重置残留清理
  fix
- **M5.3 chunked 请求体接收**（531db15）：TE: chunked 放行；全缓冲
  累积 + decode_chunked 完成解码；proxy 解码后 CL 转发（对照
  proxy_request_buffering on）；413/400 路径
- **M5.4 proxy 超时指令组**（ba95f15）：proxy_connect/read/send_timeout
  （逐指令继承，缺省 60s）；Timeout SQE 每操作重臂（世代失效免取消）；
  -ETIME → 504
- **M5.5 upstream keepalive**（87c2077）：keepalive N 指令；空闲连接池
  （入池条件：帧完整 + 上游未 close + 队列未满）；复用路径跳过
  connect；Connection: keep-alive 请求头
- **偏差记录（留 M9 性能阶段）**：流式架构三件套——io_uring 异步文件
  读（静态同步读维持）、流式 proxy 回传（缓冲转发维持）、chunked
  发送（缓冲响应恒 CL，无功能缺口）；死空闲连接复用不重试；阻塞 DNS
  resolve（首地址）；加权轮询（weight 已解析未调度）；pipelining；
  location 完整匹配（radix tree/正则）

## M6 完成记录（2026-12-27，会话 4 续）

- **TLS（29baef3）**：rustls 0.23（ring 后端）+ io_uring 集成——
  `listen ... ssl` 参数 + ssl_certificate/ssl_certificate_key 指令
  （PEM，bind 期加载）；TlsSession + ConnState::TlsHandshake 专用
  握手状态机（读/写 SQE 共用 user_data 按 expecting_write 消歧）；
  握手完成转明文管线（读解密/写加密复用 write_buf；对照
  ngx_ssl_read 解密后走同一 handler）
- **调试中固化语义**（代码注释记录）：pump 空 in_buf 即退出
  （wants_read 空转死锁）；握手完成时 rustls 可能已缓存首请求明文
  （Finished 同包到达）——立即排空；read_plain 容忍 WouldBlock；
  应用数据先入 writer() 队列再 write_tls 加密产出
- 测试 x2：TLS GET 200（rcgen 自签 + AcceptAny）、同连接 keepalive
  两请求
- **偏差记录**：单证书无 SNI 多证书选择；无 close_notify；
  proxy_pass https 上游留后续；ring 后端（PQ 套件需 aws-lc/cmake）

## M7 完成记录（2026-12-27，会话 4 续）

- **M7.1 帧层 + 连接状态机（230edaf，纯逻辑宿主机可测 x18）**：
  frame.rs 9 字节帧头解析/构造 + padding 剥离 + SETTINGS/
  WINDOW_UPDATE payload；conn.rs H2Conn——preface 校验、SETTINGS ACK、
  PING 回显、HEADERS/CONTINUATION 块累积、流完成判定、伪头分解、
  响应帧构造
- **M7.2 http_server 集成（ad883ee）**：h2c prior-knowledge 检测
  （首块 preface 前缀累积）+ TLS ALPN h2（握手完成 alpn_protocol
  判定；preface 跨记录分片——feed_h2_tls 累积剥离）；
  serve_h2_request 复用 HTTP/1 校验/静态管线；write_h2_frames
  TLS 下加密输出；服务器 SETTINGS 首帧（RFC 7540 §6.5）
- **自研 HPACK（h2/hpack.rs）**：hpack 0.3 crate 编码器与 nghttp2
  不可互通（静态表 15 错误 + 名字索引碰撞）——自研解码器/编码器；
  静态表逐项对照 vendor ngx_http_v2_table.c（61 条目）核对无误；
  **关键修复**：整数逃逸后续字节权重 2^0（对照
  ngx_http_v2_parse_int 的 shift=0）——此前误自 2^7 起，curl POST
  头块索引爆炸（InvalidIndex）致 POST 超时；Huffman 解码仍复用
  crate HuffmanDecoder（公开 API，真实输入验证）
- 测试：e2e x4（h2c GET/多路复用/POST + TLS ALPN h2，curl 8.5 +
  nghttp2 驱动）；hpack 回归 x5（真实 curl POST 块/逃逸索引/动态表/
  roundtrip）；纯逻辑合计 23
- **偏差记录**：h2 下 proxy_pass → 501（上游状态机按连接组织，与
  多路复用冲突，留后续）；access log 即时记录（对照 HTTP/1 写完成
  后）；发送侧流控不约束；PRIORITY/ENABLE_PUSH 忽略；编码器无
  Huffman/动态表（互操作正确、压缩率略低）

## M8 完成记录（2026-12-27，会话 4 续）

- **master/worker 进程模型（ef00128）**：对照 ngx_master_process_cycle
  /ngx_worker_process_cycle/ngx_start_worker_processes/ngx_signal_process/
  ngx_create_pidfile——
  - master：listen 绑定（fd fork 继承）→ pid 文件（"%P%N" 语义）→
    fork worker_processes 个 worker → 阻塞 signalfd 主循环（对照
    sigsuspend；master 无事件循环）
  - worker：重置信号掩码（继承 master 块集 → worker 集——对照
    ngx_worker_process_init）→ 继承 fd 构造 HttpServer（独立 io_uring，
    fork 后创建）→ 事件循环 → exit
  - 信号分支：CHLD 收割（当前代干净退出 respawn——对照 RESPAWN；
    非零退出不重生防崩溃循环）、TERM/INT 终止（worker 即时 exit）、
    QUIT 优雅（master 关监听 fd——对照 ngx_close_listening_sockets）、
    HUP reload（重读失败保留旧代；成功 fork 新一代 + ngx_msleep(100)
    + 旧代 QUIT；listen 不变复用 fd/变则重绑；pid 路径变化创新删旧）、
    USR1 reopen（worker access log 按路径 close+open + error log 经
    ngx_core::log::reopen 保存路径重开）
  - worker 信号语义升级：QUIT 优雅停止 / TERM/INT 立即终止 / USR1
    重开日志（原 QUIT/TERM/INT 同语义）
  - cli `-s stop|quit|reopen|reload`（对照 ngx_os_signal_process
    signals 表）；worker_processes（缺省 1/auto/<1 报错）+ pid 指令
    （缺省 logs/nginx.pid 相对 prefix）
- **偏差记录**：前台运行（无 daemonize/setsid，-d/-g 留后续）；
  USR2 二进制升级、WINCH noaccept 留后续；无 SIGALRM 50ms
  escalation/KILL（worker 对 TERM 即时响应）；QUIT 在途连接不排空
  （留 M9 流式阶段）；reload 不重初始化 error_log（logger 进程级
  OnceLock）；worker_connections 不强制、accept_mutex 不需要
  （single-shot 链式 accept + 多 worker 共享 listen fd，内核 io_uring
  唤醒自然分发）
- 测试：e2e x5（fork 计数 pgrep/QUIT/TERM/`-s stop`/HUP reload 新
  配置生效/USR1 日志轮转）+ pid x5 + cli/config/log reopen 单元 +
  signal 映射 x2——Linux 全量 326 通过

## M9 完成记录（2026-12-27，会话 4 续）

- **基准测试**（a3fbea6）：scripts/bench-m9.sh（Linux 内一键：origin
  8081 + 双被测 8082/8083 同构）；ab 2.3 压测（wrk/wrk2 路线因
  外部克隆仓库构建被安全策略阻止——Ubuntu 官方 apache2-utils
  替代，安装记录追加宿主机 Desktop/README.md）；nginx 1.27.4 Linux 内
  构建对照。**结果：A 静态小文件无 keep-alive 98.3% / B keep-alive
  86.1% / C 1MB 大文件 83.9% / D 代理 95.5%**（0 失败）；报告
  docs/benchmarks/m9-report.md（差距归因：sendfile 缺位、热连接
  常数开销；局限：单线程压测器、单次运行）
- **用户手册**（5cae1bf）：docs/user-guide.md——构建/命令行/配置
  结构/全指令参考（四级上下文，语法/缺省/nginx 对照）/error_page
  语义/进程模型与信号表/协议功能范围/偏差限制表/测试入口；示例
  配置经 -t 冒烟验证
- **CI 完善**（77054d2）：scripts/ci.sh 五步（build/test/clippy/
  fmt/release 构建产物）+ workflow 镜像
- **附加功能**：
  - TLS close_notify（5318676）：HttpConn Drop 前 send_close_notify
    + best-effort 写（对照 ngx_ssl_shutdown）；rustls 客户端
    IoState::peer_has_closed 粘性标志断言
  - location 匹配增强（39467bd）：`=精确 / ^~ / ~正则 / ~*不敏感`
    （regex crate——PCRE 等价）；find_location 对照
    ngx_http_core_find_location 算法（精确 > ^~ > 声明序首个正则 >
    最长前缀）；nginx 对照配置期校验（正则 location 禁 proxy_pass
    URI——ngx_http_proxy_module 4427-4446 EMERG 语义；alias 捕获
    变量不支持报错；非法正则解析期报错）——单元 x5 + e2e x2
  - HTTP/1.1 pipelining（8044c36）：同段批量请求尾字节留存
    pipeline_buf（无 body/CL 超出/body 阶段续读三存储点；proxy
    body_buf 截断至 CL 防污染）→ keepalive 转换重喂（对照
    ngx_http_keepalive_handler）；e2e x2（同段双 GET、POST(CL)+GET
    上游 body 纯净断言）；偏差：chunked 终止块后超出字节仍丢弃
- 测试增长：Linux 326 → 336（http 230 → 240）；宿主机纯逻辑 179

## 会话 46 记录（2026-12-31：重构专项——阶段 A：http_server.rs（22.4k 行）→ nginx 对照模块树（已合并 PR #44/#45）；阶段 B：config.rs（5.2k）→ config/ 子树 + modules/builtin.rs（2.5k）→ 每模块文件（PR #46）；分支 `refactor/split-http-server` / `refactor/split-config-modules`）

用户批准重构专项（2026-12-31）并授权自主执行（无需逐步确认）：模块
与代码组织参考 nginx 源码、功能模块间低耦合高内聚、避免大文件、功能
不变前提下更加 Rust 语言特性化、必要的模块抽象、测试随功能特性模块化
+ 高覆盖率；rust-code-review skill 检视清单作为补充检视输入。设计与
纪律（目标/底线/基线盘点/阶段计划 A–E/切片工作流与验证矩阵）保存于
[`refactoring.md`](refactoring.zh.md)（docs 分支，PR #44）。底线：功能
不能改错（行为锁 = 现有套件）；每次代码修改前充分调研（nginx 源码 +
网络搜索，证据记录）；双环境验证（开发 VM + 演示服务器）。

**关键约束（调研发现，支配拆分策略）**：`HttpServer` 携带 ~35 私有
字段，跨事件核心/DNS/超时/日志/上游调度/连接池/TLS/虚拟主机域——Rust
可见性规则（私有项仅定义模块及后代可见）使 `impl HttpServer` 方法只能
住在 http_server 模块树内。阶段 A 因此为**树内纯搬移**：后代模块保持
对父私有项的全部访问；可见性仅在树边界需要处放宽（`pub(super)` /
`pub(in crate::http_server)`）；对外公共面不变（仅
`HttpServer`/`ServerHandle`/`WORKER_SIGNAL_SET`）。

**切片（每切片门禁 = VM workspace 全量 803/803 + lib/unittests 双模式
零警告 + clippy --all-targets -D warnings + fmt --check）**：

1. 脚手架：http_server.rs → http_server/mod.rs（纯文件移动，git rename
   100%）。
2. 叶子域分解（2a）：deadline/util/dns/tls/file_io/request——六子模块
   （~2.1k 行搬移）。
3. 大域分解（2b）：conn（1,436）/upstream（2,233）/fastcgi（1,277）/
   h2（3,247）。命名注记：子模块名 upstream 而非 proxy——规避 mod.rs
   `use crate::proxy::{self}` 别名冲突（E0255），且更贴近
   ngx_http_upstream.c 对照（proxy 模块指令/纯函数层仍在 crate::proxy）。
4. 测试整体迁移（3a）：11,304 行内联 `mod tests` → http_server/tests/
   mod.rs（mod.rs 12,374 → 1,073 行）。
5. 测试按域拆分（3b）：12 文件（共享 harness 885 行 + h1/h2/upstream/
   fastcgi/tls/static_file/filters/timeout/request/server/misc）——193
   测试全数归位（脚本驱动分类：显式域分配表 + helper 跨域使用分析 +
   shared 引用 domain-local 提升）。
6. h2 子目录细分（2c）：h2/（mod 849 类型+连接级布线 / stream 1,598
   流生命周期 / upstream 851 上游中继）。upstream.rs（2,233）保持单
   文件——略超 ~2k 阈值但单一职责，对照 nginx ngx_http_upstream.c
   （~3.9k 行）先例（检视标准：不以行数阈值代替判断）。

**最终形态**：http_server/ 下 25 文件（最大 2,325 = tests/upstream.rs）；
mod.rs 1,071 行（生命周期/注册/dispatch/挂载）。测试零逻辑变化（测试树
仍为 http_server 后代——私有项访问全部保留）；测试基线 803 不变（搬移
非新增）。

**机制与教训记录**（手术脚本为本地 /tmp 工具，不入库）：脚本化区块提取
（doc/attr/空行/注释回扫 + 花括号匹配方法收尾；trait impl 方法不注入
可见性——E0449 教训）；按文件需求分析的 import 重分配 + **trait 作用域
陷阱**（方法调用形态对名字分析不可见：ToSocketAddrs 经
`.to_socket_addrs()`、BufRead 经 `.read_line()`——两现，逐文件修复）；
双模式警告采集（cargo check lib + test --lib --no-run）区分"仅测试使用"
（移入测试本地导入）与"真未用"（剪除）；E0624 教训（h2 子模块
pub(super) 仅达 h2 及后代——http_server 祖父模块（dispatch/heartbeat）
调用需 `pub(in crate::http_server)`）；glob 链不确定 → 子测试文件预置
`crate::http_server` 表面名显式导入。

**双环境验证（底线 3）**：VM——cargo workspace 803/803（每切片 fmt 后
复跑）+ example 套件 101/101（重构后二进制）+ 演示站实例重启（冒烟
通过）；演示服务器——最新树 rsync + release 重建 + example 套件 101/101
+ 演示站实例 QUIT→重启 + 部署冒烟通过（含公网直连）+ 全进程新鲜
inode。重部署卫生教训（细节存本地记忆，不入库）：套件绿 ≠ 新二进制
验证——须核部署退出码与运行进程 inode 新鲜度（旧二进制可掩盖构建
失败）。

**阶段 B（同会话，分支 `refactor/split-config-modules`，PR #46）**：
config.rs（5,160）→ config/ 子树：mod.rs 94 行（模块文档 +
可见性镜像再导出——pub use 与 pub(crate) use 逐项对应原可见性，
crate::config::* 路径与 API 面稳定 + 6 个 DEFAULT_* 常量 + tests
声明）+ error 112 / http 469 / types 590 / server 579 / parse 965
（设计树按内聚增加 http.rs——HttpConfig 及其 effective 解析/find
查找与配置 struct 属不同变化原因）；66 内联测试 → config/tests/
按域拆分（共享 harness mod 33 + parse 29 / server 8 / http 7 /
upstream 14 / fastcgi 8；子文件 use super::* + 显式 crate::config
表面导入——不依赖 glob-of-glob 链）。modules/builtin.rs（2,483）→
10 每模块文件（cf. ngx_http_*_module.c；`static` 经 `mod r#static;`
——Rust 关键字，rustc 文件查找经验证）+ testkit.rs（#[cfg(test)]
共享 harness：5 个构建器，pub 注入）+ mod.rs 注册装配
（default_modules/default_registry 移入——注册装配点，cf.
ngx_modules[] 顺序契约）+ 10 struct 再导出（crate::modules::*
稳定）；7 个 builtin 测试同址驻留 4 个受测模块（直接调用簇私有
handler——同址保持私有零放宽，单元测试跟随源码）。机制与教训
记录：rustfmt 折叠长 use 组（表面扫描须支持多行组）；测试块缩进
导入对行首解析不可见（仅去缩进测试头部区域——函数体内局部 use
不提升）；`use super::*;` 解析 base 为 "super::*"（过滤 "*" base
否则 glob 泄漏进渲染导入）；重复 pool 条目渲染两次 → E0252（按
(base, members) 去重）；仅测试使用导入置测试本地（lib/test 双模式
警告分离）；需求分析注释误报逐文件修剪；QUIT 重启运维教训（细节
存本地记忆不入仓库）：须向 MASTER pid 发信号——QUIT worker 令
master 存活并重生旧二进制 worker 占住端口。每切片门禁：workspace
套件 803/803 ×4 + 双模式零警告 + clippy --all-targets -D warnings +
fmt。双环境验证通过：VM（example 套件 101/101 + 演示站实例重启、
部署冒烟通过、新鲜 inode）与演示服务器（deploy 退出码 0 + 套件
101/101 + 演示站重启 + 公网冒烟通过 + 新鲜 inode）。

**下一步**：阶段 C `refactor/split-remaining-large`（§5.4 余项，
证据驱动）；阶段计划见 docs/refactoring.zh.md §6。

## 会话 45 记录（2026-12-31：外部依赖项了结——CI remote 验证 + 演示套件两环境重部署 + wrk 基准解锁；分支 `feat/bench-wrk`）

- **CI remote 化——验证了结**：GitHub Actions 已启用；ci.yml 在每个
  PR 与每次 main push 运行（run 历史核实——会话 44 合并 run 与
  PR #40 run 全绿；fmt/test/clippy/release job + deb artifact）。
- **演示套件重部署——两环境换最新 main 二进制**（`23640a3`，会话 44
  代码）：所有在运行部署均持陈旧（deleted）inode。服务器：repo 树
  rsync（既定排除项清单）→ `example/deploy.sh` 全量 release 重建 +
  套件重启 → example 套件 101/101。VM：debug+release 重建 →
  deploy.sh 套件重部署 → 101/101。全部 anginx 进程核实新鲜 inode
  （无 `(deleted)`）。
- **wrk 基准——解锁 + 集成**：历史阻碍为构建外部 git 仓库；发行版
  官方包（Ubuntu noble/universe wrk 4.1.0）无需该构建——VM 经 apt
  安装。`scripts/bench-m9.sh` 新增 `GEN=wrk`（wrk 无按请求建连模式，
  语义保真子集为 keep-alive 对 B/D；时长制 `-t 4 -c 50 -d 10s/5s`
  运行；wrk 形态合理性重试 + 指标解析）+ `ONLY=` 场景过滤；ab 保留
  默认全覆盖生成器（wrk2 无发行版包）。活体运行发现并修复的 harness
  缺陷：空 `ONLY` 成员判定（空过滤会跳过全部场景）与 wrk 合理性过滤
  （完成行有缩进；有界瞬时突发超时 <1% 容忍）。
- **计量（3 轮中位数，VM aarch64 4CPU，零失败）**：B——wrk 78.7% /
  ab 74.2%（nginx 对比）；D——wrk 89.3% / ab 91.7%；两生成器相差
  ~4.5pp 内（交叉验证目标达成）。单轮 ab D 读数（48%）为短运行
  伪影——中位数落于历史带内。wrk 时延列在未钉核超卖下为生成器侧
  膨胀（Little 定律界定被测侧 B 真实均值远低于 wrk Avg 14ms；ab
  单线程 0.216ms 一致）——对比指标以 RPS 中位数为准。表格 + 分析：
  基准报告会话 45 节。
- workspace 不变（798 测试——无 Rust 代码改动；本会话为 harness +
  运维 + 文档；`sh -n` 清洁）。
- 记录后补遗（同会话）：响应投递诊断发现一项 anginx 偏差——
  sub_filter 替换仅在缓冲完成路径生效；流式中继（fastcgi h1/h2、
  代理）绕过响应过滤链，在 nginx 有状态 sub body filter 仍会替换的
  场景下替换被静默跳过。已记入 ISSUES 新开放条目（机制证据 + 修复
  方向：三处流式资格判定按既有 gzip 门先例扩展"sub_filter 激活 →
  缓冲路径"检查）。
- 记录后补遗（同会话，修复已落地）：偏差已于同日在分支
  `fix/subfilter-streaming-gate` 修复——三处流式资格判定
  （`fastcgi_stream_eligible` / `h2_fastcgi_stream_eligible` / 代理
  内联门）新增 sub_filter 适用性检查（镜像 gzip 门先例：GET +
  生效替换非空 + content-type 对 `sub_filter_types` 匹配），激活
  替换时该些响应改走缓冲路径、过滤链对全体生效。同分支将
  `sub_filter_filter` 头部清除对齐 nginx——替换激活时丢弃
  Content-Length / Last-Modified / ETag（对照
  ngx_http_sub_header_filter），serialize 按最终体长重新派生
  （vendor 对照：nginx sub 模块为有状态 body filter——`ctx->in`
  累积 + busy 尾——对流式 body 亦替换；anginx 缓冲回落为设计
  选择，与既有 gzip 门一致）。测试：+4 集成（h1 fastcgi 流式形态
  + sub → 缓冲/替换/CL 按最终体长派生/无 chunked TE；代理 200k
  流式形态 + sub → 替换；h2c fastcgi 流式形态 + sub → 替换；红检
  ——禁用门 → h1 测试如预期失败）+ 1 单元（头部清除 + 替换生效）。
  workspace 798 → 803；fmt / clippy / 全量套件清洁。

## 会话 44 记录（2026-12-31：FastCGI h2 客户端支持——FastCGI v1 的最后余留项；h2 流任务携带 fastcgi 后端；分支 `feat/h2-fastcgi`）

FastCGI v1 余留台账的 h2 客户端项——依会话 44 设计记录
（[`h2-fastcgi.zh.md`](h2-fastcgi.zh.md)）实现，编辑前经 vendor 源码
再核验（nginx 无任何协议相关 FastCGI 代码——模块是共享 upstream
机制上的协议无关 CONTENT 处理器；h2 侧完全在 ngx_http_v2 + 其过滤
模块）。单 PR、测试驱动、双环境（开发 VM aarch64 + 演示服务器
x86_64）真实 php-fpm e2e；workspace 786 → 798、clippy/fmt 清洁。

- **流任务上的后端枚举**——更名后的 `H2UpstreamStream` 内
  `H2Up { Proxy(Box<ProxySession>), Fastcgi(Box<FastcgiSession>) }`：
  h2 线级管线（窗口门控、lead/pending 帧、单写者客户端写（含
  TLS）、停泊/唤醒、失败路径、队列续行）后端无关且共享；
  `H2Queued.backend: H2Backend` 逐队列元素判别（代理与 fastcgi
  流经同一优先树调度，如 nginx）；`H2ReqOutcome::Fastcgi` +
  `dispatch_h2` 泛化分派路径；`spawn_h2_fastcgi_stream` 镜像
  `start_fastcgi` 的装配（配置期校验目标——无 DNS/无重试；keep_conn
  池复用含存活探测；参数列表超限 → 500 预设）。
- **中继对齐**——`on_h2_read_fastcgi` 在 h2 线级机制内镜像 HTTP/1
  `on_fastcgi_read`：scanner 喂入 + END_REQUEST 闩锁；流式中继
  （`HeadParser` 驱动转场含 php-fpm `Status:` 形态推断；
  `fastcgi_stream_advance` 原样复用——END_REQUEST 键控终止 + 框架
  完成安全阀）；缓冲累积（整到达 / gzip 合格 / 无体 / 0.9）assemble
  + 过滤链并经同一门控漏斗以合成 Length 态发射。合格性门适配流
  任务上下文（gzip 门经共享索引 + 请求 host/uri 解析 server/loc
  ——`h2_intercept_hit` 同一解析）。
- **h2 线级规则**——HEADERS 携带过滤后响应头部 + 连接相关五件套
  移除、名称小写化；`Content-Length` 仅 Length 框架携带（TE 从不
  ——nginx 的 chunked 过滤器在 h2 下亦从不运行）；DATA 经共享漏斗
  窗口门控（额度耗尽停泊/唤醒；END_STREAM 骑末块）；头部已发的
  过早关闭 → RST_STREAM；HEADERS 前失败 → 错误帧页。
- **回池 + EAGAIN 对齐**——`fastcgi_keep_conn` 回池在 h2 完成处
  生效（干净 END_REQUEST 门；失败流从不回池）；上游请求写 EAGAIN
  现在经 POLLOUT 重试（`H2Op::UpstreamWriteWait`）——修复 h2 代理
  上游写的潜在 502（HTTP/1 路径早已重试；台账行记录顺带修复）。
- **构建期发现**——首版两处缺陷，经临时 trace 定位（合并前移除，
  按 CI-flake 纪律）：缓冲累积期遗漏 scanner 喂入（每请求 EOF
  502——流从未见到 END_REQUEST）；流式转场次序（流态须先于首批
  advance 置好——advance 读取它）。

测试：12 项新集成（基本 + 参数含 SERVER_PROTOCOL=HTTP/2.0、
`Status:` 形态 404 推断、流式大体量精确体、POST STDIN、keep_conn
回池、gzip 缓冲、上游失败 502、过早关闭 RST、窗口边界止于额度、
排队流串行化、混合代理+fastcgi 队列、无体 204）。双环境活体 e2e
对真实 php-fpm（开发 VM aarch64 + 演示服务器 x86_64，独立实例
——运行中的演示部署未动）：h2c 精确流式体、404 推断、gzip 回落
（压缩 + 解压精确）、回池可观测（一个 responder 连接跨两请求
复用）、增量送达（1s 块间隔）、多路复用请求（两 URL 一连接）、
POST/STDIN + SERVER_PROTOCOL=HTTP/2.0。

FastCGI v1 范围余留项至此全部了结。台账开放余留：B/D 热路径余差
（perf 剖析驱动）；外部依赖项（演示服务器以最新 main 重部署、CI
remote 验证、wrk 基准）不变。

## 会话 43 记录（2026-12-31：FastCGI 流式中继（余留 C1）——镜像代理中继的增量响应中继；分支 `feat/fastcgi-streaming`）

FastCGI 余留台账的流式中继项——按会话 42 设计记录
（[`fastcgi-streaming.zh.md`](fastcgi-streaming.zh.md)，§8 为
实现记录）实施，编辑前经 vendor 源码再核实。单 PR、测试驱动 +
双环境（开发 VM aarch64 + 演示服务器 x86_64）真实 php-fpm e2e；
workspace 770 → 786、clippy/fmt 清洁。

- **增量头部解析（`HeadParser`，fastcgi.rs）**——对增长的 STDOUT
  流解析响应头部：首行分类（状态行可选——判别子：5 字节处
  `HTTP/` 前缀或首个 LF）、逐字节状态行校验器（即时 502 特性）、
  空行扫描与一次性严格块解析。针对共享宽容解析器的等价性守卫：
  严格冒号分隔符预校验（镜像 `assemble_response` 的
  MalformedHeader）+ 单调失败闩锁（测试暴露的非幂等：破坏性
  `Status:` 剥离）。状态推断镜像缓冲路径（状态行 → `Status:` →
  Location→302 → 200）；`body_framing` 决定中继框架。
- **流式中继（http_server.rs）**——镜像代理中继：
  `FastcgiSession` 上的 `FastcgiStreamState` +
  `ConnState::FastcgiStreaming`（dispatch / write-wait 恢复接线）；
  合格门（框架携带字节 + 非 0.9 + `fastcgi_gzip_applies`——gzip
  适用响应走缓冲路径，中继绕过压缩过滤链）；流式转换构建客户端
  头部（过滤后头部 + 规范 TE/CL 推送）并中继首批；写/读 ping-pong
  循环；`on_fastcgi_stream_write`（EAGAIN → POLLOUT；部分 →
  重提交；完成 → 再武装或收尾）。
- **终止语义**——END_REQUEST 定界响应（until-close 形态 body 以
  END_REQUEST 结束而非 socket EOF——池化连接永不 EOF；截断的
  Content-Length body 以 END_REQUEST 结束——缓冲路径等价）。框架
  完成安全阀：长度足量 / chunked 终止块的 body 无需等待迟到的
  END_REQUEST 即 finalize（nginx copy loop 等价——避免死响应挂起
  客户端）；END_REQUEST 时 chunked 解码器未完成 → 关闭。流中错误 /
  过早关闭 → 连接关闭（头部已发出）。
- **流收尾时 keep_conn 回池**——fd 于干净 END_REQUEST 回池（门镜像
  缓冲路径的回池）；无 END_REQUEST 的框架完成 finalize 改为关闭 fd。
- **vendor 再核实发现**——nginx 的 `ngx_http_parse_header_line` 对
  上游响应忽略 `HTTP/` 状态行（IIS 特例 → `sw_ignore_line`）；
  nginx 的 FastCGI 状态仅来自 `Status:` 头 / 推断。anginx 缓冲路径
  扩展了 vendor（状态行被采纳）——流式头部解析镜像 anginx 缓冲
  推断，使两路径在任意流上等价。

测试：7 个头部解析单元（两种状态形态 + 推断/框架 + 跨 feed 分块的
assemble 等价语料 + 错误 + 不完整头部 + 断行/幂等）；9 个流式集成
（大体量 until-close / chunked 应用 / Status 头形态、过早关闭、畸形
头部、gzip 门、finalize 回池、部分写会话存活、responder 停顿下
增量送达）。双环境真实 php-fpm 活体 e2e（VM aarch64 + 演示服务器
x86_64）：流式 chunked 重 framed + 体精确、keep_conn 回池/复用
（responder 侧 established 连接数可观测）、gzip 适用缓冲回落
（压缩）、`Status:` 头 404 推断、增量送达（首块在 1s responder
停顿前可读）。服务器侧以独立实例运行（在运行的演示部署未动——
重部署仍为外部依赖项）。

余留开放（ISSUES 台账）：FastCGI v1 范围余留——h2 客户端（h2 +
fastcgi → 501）——与 B/D 热路径余差（perf 剖析驱动）；外部依赖项
（演示服务器以最新 main 重部署、CI remote 验证、wrk 基准）不变。

## 会话 42 记录（2026-12-31：FastCGI keepalive——`fastcgi_keep_conn` + 响应端连接池（单目标复用）；分支 `feat/fastcgi-keepalive`）

FastCGI 余留台账的上游 keepalive 池项——经深入调研（vendor 源码 + FastCGI 规范 rev. 1.4）后处理。单 PR、测试驱动、双环境（开发 VM aarch64 + 演示服务器 x86_64）真实 php-fpm e2e；workspace 765 → 770、clippy/fmt 清洁。

- **`fastcgi_keep_conn` 指令**（server/location 级——location 覆盖 server，对照 vendor keep_conn conf 标志继承）：于 BEGIN_REQUEST 置 FCGI_KEEP_CONN 标志（对照 vendor `flcf->keep_conn` → 标志，ngx_http_fastcgi_module），使响应端响应后保持连接存活。
- **响应端连接池**（`fastcgi_pool`，以目标标识字符串 `tcp:host:port` / `unix:/path` 为键——单目标 pass 无 host/port 对，异于代理的 `(host, port)` 池）：干净 END_REQUEST 时连接回入池（对照 keepalive 模块——仅干净完成的交换被缓存）而非关闭；下一请求弹出它——跳过 connect 阶段——并重发请求开头。固定每目标容量上界（`FASTCGI_POOL_CAP`）；服务器 shutdown 关闭池内 fd。
- **复用前存活探测**：响应端空闲期间关闭的池连接经 `MSG_PEEK` 非阻塞读捕获（EAGAIN → 存活；EOF/error → 陈旧 → 丢弃换全新 socket）。规避陈旧重连重发的歧义——作为 nginx 重试陈旧缓存 peer（ngx_http_upstream_next 的 peer.cached bump）的替代方案；选择探测因单目标重发无幂等守护、且前置探测绝不复用死 socket。
- **相对 nginx 的增强**：nginx 将跨请求连接缓存保留给声明 `keepalive N` 的上游组（ngx_http_upstream_keepalive_module）；单目标 `fastcgi_pass` 在其处置即便置标志也每请求新开连接。anginx 将池化扩展到单目标 pass（镜像其代理池），故 `fastcgi_keep_conn` 实现真实复用——记为刻意偏差（user-guide §8 / 架构 ADR）。

测试：`fastcgi_keep_conn_parse_and_inheritance`（解析+继承+未配置）、`build_request_keep_conn_flag`（标志置位/清零）、`fastcgi_conn_alive_probe`（socketpair：空闲存活/对端关闭陈旧）、`fastcgi_keep_conn_reuses_connection`（keep-alive 感知假响应端计数一连接服务两请求）+ `fastcgi_no_keep_conn_opens_fresh_connection`（负对照：两连接）。双环境真实 php-fpm 活体 e2e：`fastcgi_keep_conn on` → 三顺序请求全 200 + 脚本标记、经一持久响应端连接（临时端口贯穿——经 `ss` 观察复用）；负对照（`fastcgi_keep_conn off`）→ 无残留连接（每请求关闭）。

余留开放（ISSUES 台账）：FastCGI v1 范围余留——流式中继（本会话设计记录于 [`fastcgi-streaming.zh.md`](fastcgi-streaming.zh.md)；实现按用户决定延至全新会话）、h2 客户端——与 B/D 热路径余差（perf 剖析驱动）；外部依赖项（演示服务器以最新 main 重部署、CI remote 验证、wrk 基准）不变。

## 会话 41 记录（2026-12-31：reload 监听集修复 + fork 测试挂起根因 + 虚拟主机监听器作用域 + FastCGI 模块补全——`fastcgi_index` / 分阶段超时 / 变量参数 / unix socket 目标；PR #29–#35）

七个 PR、三条主题线，逐项测试驱动、适用处双环境（开发 VM + 演示
服务器）真实 php-fpm e2e；workspace 746 → 765、全程 clippy/fmt 清洁。
逐项详情见 ISSUES 台账（已修复表）；弧线：

- **进程/reload 卫生（PR #29 `fix/reload-listen-set`、PR #30
  `fix/test-process-hygiene`）**：HUP reload 在监听地址集变化时以
  EADDRINUSE 失败（任何集变化全量重绑，而旧代在排干前仍持有未变
  地址的监听）——以逐 socket 增量 fd 复用修复，对照 ngx_init_cycle
  监听 socket 处理（`Listener::detach` 所有权移交；旧 vec 在新一代
  fork **之前** drop，防 fd 泄漏入新代表）。fork 测试挂起（套件停滞
  36 分钟 + CI flake）根因定位：四个 fork 测试的 `assert!(pid > 0)`
  位于子进程分支之前，每个子进程（pid==0）先 panic 再达不到 `_exit`；
  panic 路径（stdio/malloc 锁）运行于多线程二进制的 fork 子进程中，
  fork 快照他线程持有的锁——子进程在快照锁上阻塞即永不死亡。修复：
  子进程分支先于一切语句执行裸 `libc::_exit`；另 master_e2e 的 `Env`
  增 `Drop`（QUIT 先行清理），panic 测试不再遗留实例。
- **虚拟主机监听器作用域（PR #31 `fix/sni-listener-scope`）**：名称
  匹配原为全局——任一 server 的 `server_name`/SNI 可劫持到达他监听器
  的连接。nginx 将两处查找限定于监听 socket 的
  `addr_conf->virtual_names`；以按监听器 server 分组修复
  （`compute_listener_groups` + `find_server_in_group`）+
  `strip_host_port`（对照 ngx_http_validate_host 的冒号截断，应用于
  匹配与 `$host`）。三个既有测试曾固化劫持行为（每 server 一个 `:0`
  将其拆到独立监听器）——重写为其本意的共享监听器形态 + 负对照。
- **FastCGI 模块补全（PR #32 `feat/fastcgi-index`、PR #33
  `feat/fastcgi-timeouts`、PR #34 `feat/fastcgi-param-variables`、
  PR #35 `feat/fastcgi-unix-target`）**：v1 范围余留逐项了结——
  `fastcgi_index`（脚本尾 '/' 追加——对照 vendor
  `$fastcgi_script_name`）、`fastcgi_connect/send/read_timeout`
  分阶段指令（镜像代理三件套合并语义；60s 缺省）、变量
  `fastcgi_param` 值（请求期经既有 `variables::expand` 展开、配置期
  未知变量拒绝）、unix socket `fastcgi_pass` 目标（`FastcgiTarget`
  枚举 + `to_sockaddr_unix` AF_UNIX 连接经族无关 io_uring 管线）。

跨切面经验记录：fork 锁快照机制（上述）；squash 合并的提交主题由
合并追加 PR 引用——分支提交主题须省略 `(#N)`（PR #33 曾因 amend 含号
致双重引用）；`c_char` 符号性随目标架构而异（x86_64 为 i8、aarch64
为 u8），故跨架构裸指针拷贝须用 `.cast()` 而非 `as` cast（clippy 将
其一架构判为同型 no-op）；后台任务超时纪律（有界等待 / 定时检测——
绝不被动等待）。

余留开放（ISSUES 台账）：FastCGI v1 范围余留——流式中继、上游
keepalive 池、h2 客户端——加 B/D 热路径余差（perf 剖析驱动）；外部
依赖（演示服务器以最新 main 重部署、CI remote 验证、wrk 基准）不变。

## 会话 40 记录（2026-12-30：FastCGI 模块（形态B）——完整协议层 + split_path_info，真实 php-fpm e2e 验证；演示站点部署于开发 VM；分支 `feat/fastcgi-module`）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）

### 调研 → 决策

- anginx 无 FastCGI 客户端；给出两种演示形态——A（代理到外部 PHP HTTP 服务）与 B（原生 FastCGI 模块对接 php-fpm）。用户选择 **B + 完整网站**。

### FastCGI 模块（已落地）

- `crates/ngx-http/src/fastcgi.rs`——协议层（对照 FastCGI spec rev 1.4 + ngx_http_fastcgi_module）：8 字节记录帧（内容上限 65535、NV 长度编码、8 字节对齐 padding）、`build_request`（BEGIN_REQUEST role=RESPONDER + PARAMS + 空 PARAMS 终止 + STDIN 32KiB 分块 + 空 STDIN 终止——对照 ngx_http_fastcgi_send_request）、`RecordScanner`（增量 STDOUT/STDERR/END_REQUEST；END_REQUEST 载荷跨 feed 累积；version≠1 → 协议错误）、`assemble_response`（状态行可选；推断次序：状态行 → `Status:` 头 → Location→302 → 200；`Status` 头对客户端始终隐藏——对照 ngx_http_fastcgi_hide_headers）。
- 指令：`fastcgi_pass`（IP 字面量、无 URI 部分）、`fastcgi_param`（字面量值）、`fastcgi_split_path_info`（regex；对照 ngx_http_fastcgi_split——捕获 1 = 脚本、捕获 2 = path info、不匹配则整体 URI 为脚本）——server + location 两级；`FastcgiConf { pass, params, split }` + `effective_*` 继承（location 覆盖 server；params 为 server++location 拼接）。
- `FastcgiModule` 注册于 proxy 之后、concat 之前；CONTENT handler 产出 `FastcgiPlan`；配置了 pass 时 `accepts_any_method_for` 为真。
- 管线：专用 `FastcgiSession` slab 状态机（Connecting → Sending → Reading）对照 `ProxySession`——独立 `DeadlineKind` 条目（FastcgiConnect/Send/Read）、每阶段固定 60s 超时、≤64KiB 同步写快路径（否则异步回落）、STDERR → 错误日志（"FastCGI sent in stderr"）、完成 → 组装 → 响应过滤链（gzip 适用于缓冲 FastCGI body）→ LOG → apply。h2 + fastcgi → 501（h2 流任务架构自带上游状态机——延后，台账开放条目）。

### e2e 在线发现的线格式缺陷（已修复——台账条目已加）

- php-fpm 8.3 以 `Status:` 头而非状态行发送响应状态；首版组装器推断 200 并把该头泄漏给客户端（缺失脚本返回 200 而非 404）。修复：推断前提取该头、解析（非法 → 502）、始终隐藏。在线验证：missing.php → 404 + "File not found." body 透传。

### split_path_info（演示站点必需）

- 演示站点非 rewrite URL（`/index.php/about`）需要 URI 拆分为脚本 + PATH_INFO。按 vendor 语义实现；集成测试 + 在线 e2e（SCRIPT_NAME/PATH_INFO/PATH_TRANSLATED/DOCUMENT_URI/REQUEST_URI/QUERY_STRING 均经真实 php-fpm 核对）。

### 验证

- workspace **722 → 746**（协议单元测试 13 + 集成测试 7 + 配置解析测试 4）；clippy 零警告；fmt 清洁；注释语言自查 0。
- 开发 VM 真实 php-fpm e2e（php-fpm 8.3.6、TCP 池 127.0.0.1:9000；anginx debug 二进制 :18099）：GET/query/POST 参数集精确（method/script/uri/query/host/gateway=CGI/1.1/software=anginx/0.1.0）、404 透传、split path info、多块响应。

### 演示站点部署（不入库——VM + 服务器）

- 本地副本留存宿主机（仓库外）供快速测试；VM 部署目录（自宿主机副本复制；应用 `usr/` + 根目录归 www-data——配置文件 / SQLite 库 / uploads 需可写）。
- php-fpm 归 systemd 管理（TCP 池 127.0.0.1:9000；php-mbstring + php-sqlite3 已装）；手动实例已停（端口占用冲突）。
- anginx 配置：`listen 18098`；`location = /` 以 SCRIPT_FILENAME/SCRIPT_NAME 参数覆盖（php-fpm 取同名参数**最后**值——实证验证）；`location ~ ^(.+\.php)(/.*)?$` + `fastcgi_split_path_info` + `fastcgi_pass`。
- 安装向导以三次 curl POST 自动化（step=1 环境检查 → step=2 Pdo_SQLite/dbFile → step=3 管理员账号）：应用配置 + SQLite 库写入；创建演示管理员账号（admin / 会话级演示密码——非用户真实凭据）。
- 站点经 anginx 全验证：首页 `/`（200，经 `location = /` 覆盖）、`/index.php`、文章 `/index.php/archives/1/`（正文 ✓）、页面 `/index.php/start-page.html`、分类/作者/月归档 URL、RSS/Atom feed（正确 content-type）、xmlrpc 端点、管理端 `/admin/login.php`（200）、登录流程（3/3 全新会话全复现）、控制台页（write-post/manage-posts/index → 200）、主题 CSS 静态交付、主题化 404。
- **管理端首次登录怪癖（应用层，非 anginx）**：演示应用安装后控制台需登录两次——应用内部的列时序怪癖；机制细节按演示内容纪律不入 git（仅存本地记忆）。两处部署均已套用变通：登录两次。
- 一次性文章页 404（仅服务器）：安装后循环中首次抓取 `/index.php/archives/1/` 返回主题化 404（4103B）；其后每次抓取（5+ 次）均 200 且正文完整——此后再未复现；疑为安装提交后的瞬时读取时序。仅观察。

### 服务器部署（演示服务器）

- **anginx 演示站以合并后 main（PR #25）重部署**：rsync（排除 `target/`、`.git/`、`vendor/nginx-1.27.4/objs/`、`example/bench/run/`、`example/run/` 与本地辅助文件）→ 服务器本机 x86_64 release 构建 → `example/deploy.sh`。套件 **101/101**；QUIT 排干 **PASS**（持留的 2 条空闲 h1 连接 ~1.7s 内以干净 EOF 关闭，错误日志同一秒内 "closed 2 idle connections → worker exiting (drained)"）；存活：h1 18080/18081 + alt-Host 18080 + TLS-h2 18443 + h2c 18080 + API 代理全 200。上一会话遗留的压测进程（bench anginx/nginx/python）已在重部署前停止。
- 部署过程教训：首次尝试死于 "listen error: Address already in use"——rsync `--delete` 把宿主机 `example/run/` 同步覆盖了服务器运行态，`run/nginx.pid` 被删除致 deploy.sh 的停止步骤无对象可停；陈旧 master 占着端口。修复：同步排除 `example/run/` + 手动 QUIT 陈旧 master（随后重部署干净）。
- **演示站点已部署于服务器**（不入库）：部署目录 rsync 自宿主机副本、php-fpm 切至 TCP 池 `127.0.0.1:9000`（原 unix socket）、`usr/` + 根目录归 www-data；anginx 实例 :18098（`location = /` 参数覆盖 + 正则 location + split）。向导自动化（3 次 POST）；经 anginx 全验证：首页、文章页（正文 ✓）、页面、分类/作者/月归档、RSS/Atom、xmlrpc、主题 CSS、主题化 404、管理登录 + 控制台（dashboard/write-post/manage-posts/profile 全 200，经首次登录变通后）。
- 公网可达性：安全组仅放行 18080/18081/18085——18098（与 18443）外部超时；演示站点对外暴露需在云服务商控制台放行 TCP 18098（用户决定——此处无控制台权限）。

### 状态与下一步

- 形态B了结：模块已实现、测试（新增 24 项）并以真实 php-fpm 与完整演示站点 e2e 验证；PR #25 已合并；服务器以新 main 运行，演示套件 + 排干 + 存活已验证，演示站点已部署。余留项见台账开放条目（流式中继、keepalive 池、超时指令、unix socket、fastcgi_index、变量参数、h2）。

## 会话 39 记录（2026-12-30：example 数据量测试扩展——新测试暴露的三个真实缺陷修复（h2 流窗补给 / chunked 限制口径 / gzip 代理响应）；分支 `feat/example-data-volume-tests`）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）

### example 分析

- 套件原为 88 项断言（A–I 九组）；代理数据路径数据量单薄——请求/响应 body 仅数字节加 5×1KiB chunked 演示。数据量维度未测：h2 窗口中继路径（会话 38 刚修复的区域）、大请求体（CL / chunked / h2 DATA）、client_max_body_size 边界、h2 多路复用、并发大文件下载。

### 扩展（已落地）

- **后端**（`example/backend/api.py`）：`/api/data?bytes=N&format=bin|json&chunked=1`——确定性批量载荷端点（bin：0..255 字节循环；json：可打印循环 pad；chunked：64KiB 帧）。测试侧以相同公式复现同一模式做 sha256 比对。
- **test.sh J 组**（新增 13 项断言 → 共 101）：1MiB 代理响应 h1 / h2c / TLS-h2 sha256；256KiB chunked（h2c）；gzip 大 JSON 代理（宣告 + `--compressed` 回环）；1MiB 请求体（h1 CL / h1 chunked / h2c DATA → `body_len` 完整）；client_max_body_size 边界（恰 64k → 200；64k+1 → 413——严格大于语义）；并发 4×1MiB 下载（sendfile/splice 并行）；h2 多路复用（单条 curl 命令 8 个 URL 复用为单连接并发流；每 URL 各带 `-o /dev/null`——全局单个 `-o` 只作用于首个传输）。
- **README（英/中）**：功能地图行 + 断言计数 + A–J 组。

### 新测试暴露的缺陷（全部修复——台账已记行）

1. **h2 流级接收窗口从不补给**——服务端只对连接级消耗回 WINDOW_UPDATE（sid=0）；单流上传超 65535 字节的对端永久停滞（1MiB h2c POST 死锁至超时空响应）。修复：`on_data` 按流累计 `pending_stream_wu` + feed 末尾批量冲刷（批内已关闭的流跳过——RFC §6.9）；本地流窗同步回升（与连接级模式一致）。单元测试 `stream_recv_window_replenish`。
2. **chunked 请求体限制按原始编码缓冲判定**——nginx 按逐 chunk 解码总量判定 client_max_body_size（ngx_http_request_body.c）；chunk 帧开销使恰满限制的 body 被拒 413（1MiB chunked 上传失败）。修复：`chunked::decoded_upto` 替换原始判定；原始缓冲保留安全上限（6×限制 + 64——1 字节 chunk 最坏帧开销）防无界累积。测试：`decoded_upto_counts_complete_chunks_only` + `chunked_request_at_limit_ok`。
3. **gzip 从不作用于代理响应**——缓冲代理完成路径（`finish_proxy`）绕过响应过滤链，流式中继同样绕过。修复：（i）流式资格门跳过 gzip 适用响应（`proxy_gzip_applies`）使其走缓冲路径由过滤器压缩完整 body；（ii）`finish_proxy` 在 LOG 阶段前运行过滤链；（iii）`gzip_filter` 压缩成功后清除 Content-Length / Transfer-Encoding。剩余偏差：h1/h2 流式中继对非 gzip 适用响应仍绕过过滤链（与既述流式/gzip 互斥一致）。

### 验证

- workspace **722/722**（719 → 722）；clippy 零警告；fmt 干净；注释语言自查 0。
- example 套件 colima VM 内 **101/101**（88 → 101）——J 组全部断言绿，含三个缺陷回归的端到端验证。

### 状态与下一步

- example 数据量覆盖了结。B/D 余差仍为唯一开放台账项（perf 剖析驱动，暂缓）；外部依赖项不变（CI remote 化、wrk 基准）。

## 会话 38 记录（2026-12-30：CI h2 窗口测试 flake——根因定位并修复：客户端早期流级 WINDOW_UPDATE 被懒创建的流窗表项丢弃；分支 `fix/h2-window-flake`）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）

### 诊断战役（临时 workflow，合并前移除）

- **负载模式**（CI runner：kernel 7.0 x86_64、curl 8.18/nghttp2 1.68、4 核）：模式 1 单测试无负载——0/15 失败；模式 2 加 3 忙循环——7–9/10 失败、签名一致；模式 3 全量套件 ×2——0/2。开发 VM（kernel 6.8 aarch64、curl 8.5）即使 1 核饿死也从不失败。
- **模式 4——OS 级停滞快照**（ss 队列、逐线程 wchan、curl 子进程状态，每轮两次）：服务端停放**正确**（恰好发满一个窗口；上游套接字滞留 121856 字节未读——停放中继的正确背压；后端已写满并关闭）；curl idle 于 `poll()`；**WINDOW_UPDATE 从未上线**（t=5s 与 t=12s 两侧 h2 套接字队列皆空——永久死锁，非慢相位）。
- **第一次修复尝试（保留，非机制所在）**：四条异步写路径 EAGAIN→POLLOUT 重试对齐（ngx_retry_write 语义——中继写从不因瞬时 EAGAIN 放弃）+ 停放决策 credit 复查（`h2_resume_or_park`）。正确的 nginx 对齐、3 项 socket 压力回归测试，但 CI 失败率不变（7–9/10）——机制在别处。
- **第二次尝试（证伪，已回退）**：测试 curl 输出改经临时文件（`-o`）以排除 stdout 管道背压——模式 2 仍 7/10 失败、签名不变。
- **根因——服务端 env 门控 trace**（临时插桩，合并前移除）：curl ≥ 8.16 在**建流时**即补充流接收窗——两条流级 WINDOW_UPDATE（各 +10420225，补足 10MB 目标窗）与 opening HEADERS 同帧批次到达；而 anginx 的 `send_windows` 表项原在 dispatch 时懒创建（feed 帧处理之后）。两条更新均按未知流路径被**丢弃**（RFC §6.9）。客户端期望窗缓存已达目标 → 永不再发；服务端流窗停在 SETTINGS 宣告的 65536 → 发满恰好一个窗口（65536 字节 = 报告字节数；连接窗已被 curl 的 stream-0 更新补充为巨大值）后中继停放于 truth 0，永等。trace 亦捕获尾景：curl 的 nghttp2 对流失效 RST（其接收窗记账将 65536 字节发射视为超出 65535 默认值）→ 表项消失 → sync 的 `initial_window` 回落触发假唤醒，NOP 被 abort 检查丢弃——无害（恰好回收死停放任务），按现状保留。
- **VM 为何永不复现**：curl 8.5 以 SETTINGS 宣告 10MB 初始窗——整个 200KB 响应单窗容纳；中继永不停放。

### 修复（已落地）

- `on_headers` 于流打开时即创建流窗表项（`or_insert(initial_window)`）——此刻流已已知，更新增量随到随落；真正未知流仍丢弃（RFC §6.9，与 nginx 一致）。dispatch 时的 `ensure_stream_window` 退化为 no-op、保留。
- 验证：CI 负载复现（3 忙循环）由 7–9/10 失败降为 **0/5**，trace 显示两条 WU 落地（`表项存在=true`，流窗 65536 → 10485761 → 20905986——全体响应单窗送达）。

### 验证

- 新回归测试 `early_stream_window_update_lands_at_open`（同批 HEADERS+WU 落地；未知流 WU 仍丢弃）——**负对照已验证**（禁用修复时失败）。
- 第一次尝试的 3 项 socket 压力测试保留（h2 中继 / h1 代理流式 / h1 静态——600KB、客户端持留读侧）。
- workspace **719/719**（715 → 719）；clippy 零；fmt 干净；注释语言自查 0。诊断 workflow 与全部 trace 插桩合并前移除。

### 状态与下一步

- CI flake 了结（台账新增已修复条目）。B/D 余差仍为唯一开放台账项（需 perf 剖析驱动，暂缓）。

## 会话 37 记录（2026-12-30：台账尾部——gzip 偶发观察以不可复现关闭 + 静态文件 open-first 重构（B st −7.1% / total −5.1%）；分支 `perf/bd-open-first-file-path`）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）

### 第 1 项——gzip 偶发观察以不可复现关闭

- 连续 10 轮全量套件并行运行（每轮 713/713——会话 37 测试加入前基线）：`gzip_multi_chunk_and_206_skip` 轮轮全绿。
- 同轮审查测试代码——构造上确定性（`Connection: close`、同步读取、无 sleep/时序假设、独立临时根目录）——无可加固机制。台账行 开放 → 已关闭（会话 32 的一次性观察仍是唯一记录；若再复发先捕获断言细节）。

### 第 2 项——B/D 余差：先行测量

- **参照对比**（新 `bench_ref.sh`——anginx 对同机 vendor nginx，8 交错 server-bound 对、K=4）：anginx 9.262 对 nginx 7.150 µs/req 总量（**+29.5%**；ut +0.94 / st +1.24）——余差拆用户侧 + 内核侧，与台账估计一致。
- **strace 清单**（每侧 4 万请求，`strace -c -f`）：anginx 5.3 系统调用/req（statx + openat + pread64 + close + write + 摊销 io_uring_enter 0.048）对 nginx 6.4（recvfrom + writev + openat + fstat + pread64 + close + 摊销 epoll_pwait 0.047）——anginx 系统调用**更少**却 st 更高；形态差异：statx(path) + openat(path) = **两次完整路径查找** 对 nginx 的 openat + fstat = 一次查找（fstat 无需路径解析）。

### 第 2 项——open-first 重构（已落地）

- `serve_path` 先 open（`O_RDONLY|O_NONBLOCK`——非阻塞标志保持旧 stat 探测对 FIFO 的行为，FIFO 从不阻塞；对常规文件无效）并以 `libc::fstat` 于句柄取得类型/尺寸/mtime（std 的 `File::metadata` 走 statx(AT_EMPTY_PATH)——fstat 为 nginx 形态且更廉价）。新 `FileAttrs` 助手（`fstat_attrs` / `path_attrs`）；open/fstat 失败折入旧路径 stat 探测，可观察分支结构保持（不可读目录仍走目录分支）。
- **句柄随响应携带**：`StreamedFile.fh: Option<File>`（手动 `Clone` 丢弃 fd——消费方回落路径）；全部消费方经其读取——同步快路径（`read_at_all`，共享短读循环）、`start_file_stream`（`mem::forget` 所有权转移；FileSess 保持 libc::close 纪律）、`materialize`（h2——clone 改 take）、sub_filter。净效果：**每请求一次 openat + 一次路径查找**（原 statx + openat = 两次查找）。
- **机制验证**（定向 strace + 新二进制清单）：每请求 = openat(hello.txt, O_NONBLOCK) + fstat + pread64 + close + write；statx 探测消除；单次 openat。
- **计量**（`bench3.sh b 12 400000 4`——12 交错对）：ut 3.300 → 3.300（持平，+0.0%）、st 6.000 → 5.575（**−7.1%**）、total 9.337 → 8.863（**−5.1%**）；**12/12 对一致**（每对新总量均更低）；RPS 259k → 273k。对 nginx 差距收窄：total +29.5% → **+24%**（st +1.24 → +0.74µs；ut +1.03µs）。
- 余差现已刻画：~1.0µs 用户侧常数 + ~0.7µs 环形结构侧——需 perf 剖析驱动，暂缓（台账行保持开放、已更新）。

### 验证

- 2 新单元测试（`serve_path_carries_open_handle`——句柄携带 + 目录释放 + 404；`materialize_uses_carried_handle`）；workspace **715/715**（713 → 715）；clippy 零警告；fmt 干净；注释语言自查 0。
- 行为保持：静态/gzip/Range/sub_filter 全测试面绿（404/403/301/304/412/416/206 分支一致；回落保持 open 失败时的 stat 分支结构）。

### 状态与下一步

- 台账尾部两项均处理：gzip 观察关闭（不可复现）、B/D 条目推进（open-first 落地；余差再刻画）。
- 演示服务器重部署（指示的末步）同会话完成：服务器自 main（55b87d0）同步（运行目录/证书/vendor objs 按 rsync 纪律排除）、服务器本机重建（x86_64 原生 cargo）并启动，功能套件 **88/88 全过**，QUIT 排干验证通过——持有 1 条空闲 h2-over-TLS 连接（曾致排干悬挂的浏览器 keepalive 形态）+ 2 条空闲 h1 keep-alive 连接的情况下，master 于 QUIT 后 0.2s 退出、无残留进程。验证后演示站已重启（http/tls/h2 均 200）。

## 会话 36 记录（2026-12-30：无分配 serialize 重写重试——server-bound 协议下落地；分支 `perf/serialize-rewrite-retry`）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）

### 实现

- `HttpResponse::serialize` 由逐行 `format!`/`to_string` 路径重写为直接字节写入（对照 nginx 将头部写入预分配缓冲——ngx_http_write_filter / ngx_http_header_filter）：编译期 `SERVER_STR` 常量、`push_dec`/`push_dec_padded` 十进制写入器（计数填充——会话 25 OOM 教训）、缓冲写 `write_http_date`（civil-from-days 镜像旧 `"{}, {:02} {} {:04} ..."` 格式）；`format_http_date` 委托同一写入器——单一来源，输出字节一致。
- 从零重新实现（会话 25 分支不可恢复——已删除、工作树被丢弃）；设计依据会话 25/26 台账记录重建。

### 计量（server-bound 协议，B 类）

- 战役：`bench3.sh b 12 400000 4`——12 交错对、K=4 并行 ab 实例（server-bound）、每运行 40 万请求、预热 20000，指标 = 运行窗口内 worker utime+stime 增量 / 完成请求数（µs/req，取自 /proc/pid/stat，master 排除）。
- 结果（中位）：ut 4.387 → 3.275（**−25.4%**）、st 6.188 → 5.975（**−3.4%**——持平，无配给搅动惩罚）、total 10.675 → 9.275（**−13.1%**）；**12/12 对一致**（每对新总量均更低）；RPS 235k → 262k（+11.5%）。
- ut 收益（−1.1µs/req）与台账 serialize 肥算术吻合（逐头 `format!`/`to_string` + 逐行格式化移除；会话 25 微基准独立测量每 op 快 4-9 倍）。
- 证实会话 25 诊断：净回归即配给搅动伪影——K=4 server-bound 负载下更快的用户态阶段贯通至净指标（st 持平而非 +2µs）。

### 验证

- 三个新等价性测试：`serialize_matches_reference_format`（对 format! 组装参照逐字节等价）、`write_http_date_matches_format`（样本含 0 / 99999 / u32::MAX）、`push_dec_padded_edges`。
- workspace **713/713**（710 → 713）；clippy 零警告；fmt 干净；冒烟：战役两侧二进制 `hello.txt` 服务一致。

### 状态与下一步

- serialize 条目已了结（开放 → 已修复）——**ISSUES 批次全部完成**：会话 31-36、PR #14-#18 + 本分支。台账余留开放行：gzip 偶发失败观察（会话 32）与 B/D 条目（除 ~1.3µs 内核侧架构余差外已完成）；外部依赖项（CI remote 验证、wrk 基准）不变。

## 会话 35 记录（2026-12-30：h2 中继窗口门控——credit 限量的 DATA 发射 + WINDOW_UPDATE 停放/唤醒；分支 `fix/h2-relay-window-gating`）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）

### 实现

- **门控发射漏斗**：`h2_append_data_frames` 每次调用读取一次 credit（共享镜像 `min(win_conn, win_stream)`——对照 ngx_http_v2_filter_module 的 limit = min(h2c->send_window, stream->send_window)），≤16384 分块消耗；窗口耗尽时未送达尾部持留于 `relay_hold` 并返回停放标志。END_STREAM 仅骑末尾块（有持留字节时绝不发出）；零长度终止 DATA 不耗 credit。
- **停放/唤醒**：窗口耗尽即停放流任务（`H2Op::WindowWait`，H2Shared 中 `win_blocked` + `wake_cookie`）；窗口重开时 conn task 以 **NOP SQE** 唤醒——feed_h2 的 WINDOW_UPDATE 处理即等待流遍历等价物（即时，不依赖心跳）。唤醒臂重查 credit（陈旧唤醒再停放）并恢复发射；ClientWrite 完成在持留字节未清空时再停放（END_STREAM 未骑前 finish 决策不得触发）。
- **单一来源窗口记账**（设计关键——truth 存于 H2Conn，仅 conn task 可达）：中继流经 dispatch/排队时取得 truth 表项（`ensure_stream_window`——流级 WINDOW_UPDATE 增量得以落地而非被丢弃）；stream task 仅递减共享镜像并累计 `relay_spent_conn/stream/sid`；conn task 于每次 feed_h2 顶部将消耗吸收进 truth，随后在流活跃/停放期间以（吸收后 + WINDOW_UPDATE 更新过的）truth 覆写镜像——单线程 dispatch 使先吸收后覆写无竞态，镜像在 spawn/延续的流任务发射前就绪。
- **清理**：流完成清除 `win_blocked`/`wake_cookie`（消耗计数随下次 feed 吸收）。偏差已记录：HEADERS 帧不做窗口门控（头部尺寸有界）；中继中途的 INITIAL_WINDOW_SIZE 变更落入 truth 并于下次同步到达镜像。

### 验证

- **判别项为原始帧边界测试**（`h2_proxy_window_boundary_holds_at_credit`）：客户端零消费、从不发 WINDOW_UPDATE——门控中继精确停在 65535 个 DATA 字节并静默等待。**负对照已验证**：禁用门控后该测试失败（socket 缓冲中可读出完整 200000）——仅靠 curl 端到端测试无法证明门控（nghttp2 容忍超窗发送）。
- curl 端到端（`h2_proxy_large_response_respects_window`）：h2c 上 200 KB 代理响应在 nghttp2 消费下完整且逐字节一致抵达——门控机械不致正常传输停滞或损坏。
- conn.rs 记账单元测试（访问器、惰性表项、吸收、钳制）。边界测试连续 5 轮全绿；curl 测试 3/3。
- workspace **710/710**（707 → 710）；clippy 零警告；fmt 干净；注释语言自查 0。

### 状态与下一步

- h2 中继门控条目已了结。批次最后一项：serialize 重写重试（perf——server-bound K 并行 ab 协议已可用）。

## 会话 34 记录（2026-12-30：master 无条件重生 worker + 崩溃循环守护；分支 `fix/master-respawn`）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）

### 修复

- `reap_children` 仅重生干净 exit(0) 的 worker——信号致死（SIGSEGV/SIGABRT/core）或 exit(1) 记 "not respawning"，服务停摆直至下次 HUP（nginx 除停机阶段外无论死因均重生）。现在：**无论死因均无条件重生**（对照 NGX_PROCESS_RESPAWN；terminate/quit 停机阶段仍不重生）。
- **崩溃循环守护**（偏差——vendor 无上限；回应当初促成该偏差的顾虑）：`RESPAWN_GUARD_WINDOW` = 1s + `RESPAWN_GUARD_MAX` = 5——与前次死亡间隔在窗口内的连续死亡累计计数（`MasterState.rapid_deaths`/`last_death`；`respawn_allowed` 为纯策略函数），健康间隔后的死亡重置计数，达上限即停止重生并记错误日志（"crash-loop guard: not respawning (HUP/redeploy needed)"）。重生日志现携带原始退出状态（信号致死可诊断）。

### 验证

- 2 项策略单元测试（守护序列/重置 + 停机阶段）+ e2e 重写（`respawn_clean_exit_and_crash`——QUIT 重生、**SIGKILL 重生**且服务持续可用）+ 新 e2e（`crash_loop_guard_stops_respawn`——5 次快速重生、第 6 次死亡触发上限：worker 数 0 + 守护日志；连续 3 轮稳定）。
- workspace **707/707**（704 → 707）；clippy 零警告；fmt 干净；注释语言自查 0。

### 状态与下一步

- master 重生条目已了结。批次继续：h2 中继窗口门控（架构级——剩余最大项）→ serialize 重试。

## 会话 33 记录（2026-12-30：proxy_intercept_errors 指令——三条完整路径的可选上游错误拦截；分支 `feat/proxy-intercept-errors`）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）

### 实现

- **指令**：`proxy_intercept_errors`（对照 ngx_http_proxy_module.c:410-414——http/server/location 上下文；经 `effective_proxy_intercept_errors` 三级合并，默认 **off**——:3943-3944 合并默认；注册于 proxy 模块指令表）。
- **决策**：`proxy_intercept_hit`（对照 ngx_http_upstream_intercept_errors :2710——指令 on + 状态 ≥ 300 + 状态在解析出的 error_page 列表内；列表经 location 继承链解析——会话 29 的 `effective_error_pages`）。偏差已记录：`intercept_404` 子标志仅 memcached 使用（ngx_http_memcached_module.c:628）——proxy 不适用。
- **接入——全部三条上游完整响应路径**，各自对照 vendor 的 ngx_http_upstream_process_header 次序（test_next → intercept_errors → process_headers）：
  - 缓冲 `finish_proxy`：拦截检查先于透传（会话 29 的默认 off 对齐仍为 fall-through）；
  - 流式启动（h1）：状态类重试决策与健康标记之后、body 转发之前——`drop(sess)` + special-response 路径；
  - h2 流任务：单读 `Complete` 臂与 `hdr_done` 流式臂均接入，经新 `h2_fail_wa`（`h2_fail` 的拦截感知孪生——`!hdr_sent` special-response 分支本就解析 error_page 链）。
- **拦截效果**：上游响应被丢弃；请求经 special-response 路径以该上游状态处理（自定义页 / `=code` 覆盖 / 302 / 命名 location——既有 `apply_error_page` 机制）。**401 拦截携带上游 WWW-Authenticate 值**（对照 vendor 将 www_authenticate 拷贝入 r->headers_out）——`proxy_upstream_failed_with` / `h2_fail_wa` 将其追加至内置或自定义页。
- **解析上下文**：h1 路径经 conn 的请求周期解析 (server, loc)（`request_ctx`——与 `proxy_upstream_failed` 同一 host/uri 解析）；h2 路径经流请求 + shared server_idx（与 `h2_fail` 相同）。

### 验证

- 6 项新测试：4 项集成（缓冲 503 拦截 + `=500` 覆盖 + 自定义页；流式 503 拦截——CL > READ_BUF_CAP，后端 body 永不抵达客户端；h2c 503 拦截经 curl 夹具；401 拦截携带 `WWW-Authenticate: Basic realm="demo"`）+ 2 项配置（注册/继承/默认 off；三级合并）。
- workspace **704/704**（698 → 704）；clippy 零警告；fmt 干净；注释语言自查 0。
- 默认 off 透传不变——`proxy_real_upstream_503_passes_through`（会话 29）保持绿色。

### 状态与下一步

- proxy_intercept_errors 条目已了结（open 行 → fixed 行）。批次继续：master 信号致死重生 → h2 中继窗口门控 → serialize 重试。

## 会话 32 记录（2026-12-30：client_header_timeout 指令 + 请求等待 deadline——分阶段 408/GOAWAY/静默关闭；分支 `feat/client-header-timeout`）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）

### 实现

- **指令**：`client_header_timeout`（默认 **60s**——对照 ngx_http_core_module.c:3497 合并默认；http/server/location 上下文，经 `effective_client_header_timeout` 三级合并；注册于 core 模块指令表、与 `keepalive_timeout` 并列）。
- **Deadline**：新增 `DeadlineKind::ClientHeader`——conn 上固定绝对窗口截止（`ch_deadline`）；部分数据不延长窗口（对照 vendor 的 `!rev->timer_set` 再武装守卫）。武装点：accept（首请求/TLS 握手等待——对照 ngx_http_init_connection :355 与 ngx_http_ssl_handshake :709/:786 武装）、握手完成（握手后请求等待——对照 ngx_http_wait_request_handler :430）、后续请求周期首次部分读取（对照 ngx_http_read_request_header :1607）、h2 预首请求等待（finish_response 对此类连接保留窗口而非 KaIdle 搭载）。清除点：请求头完成（对照 ngx_http_process_request 的 ngx_del_timer :2150）与首个 h2 流（对照 ngx_http_v2_create_stream 删除连接读定时器 :3100-3103）。
- **触发行为**（对照 vendor 各阶段 timedout 路径）：h2 连接 → GOAWAY(PROTOCOL_ERROR) 后关闭（ngx_http_v2_read_handler :346 → finalize_connection）；已收到请求字节 → 408 Request Timeout 后关闭（process_request_line :1121 / process_request_header :1410 → close_request(REQUEST_TIME_OUT)；error_page 仅 http 级解析——部分请求的 location 未知）；未收到请求字节 → 静默关闭（wait_request_handler :383）。
- **FIN 纪律**：触发路径先 shutdown 读侧（SHUT_RD）——armed-read 的 io_uring 文件引用否则在裸 close 时吞掉 FIN（on_keepalive_timeout 纪律）；SHUT_RD 唤醒 pending read（陈旧 CQE 被忽略、保留释放）且不触碰发送侧，408/GOAWAY 响应照常发出、随后的 close 完成 FIN。测试期间发现——初版经同步写路径关闭后客户端始终看不到 EOF。
- **接线**：HttpConn 新增 `ch_timeout`/`ch_deadline` 字段（有效值于 accept 时取自默认服务器——与 ka_timeout 同一判据/偏差）；`register_read` 在每个读注册周期以新 cookie 再武装窗口；feed 生命周期清除/再武装（Done/Err → 清除；NeedMore → 无窗口时新建）；`H2Conn::timeout_goaway_frames`（新 pub API + 单元测试）。

### 验证

- 9 项新测试：6 项集成（预首请求静默关闭；部分请求行 → 408 + 关闭；部分头部 → 408；keepalive 后续请求 → 408；h2 preface 停滞 → GOAWAY 码 1 + 关闭；body 阶段不受窗口约束）+ 2 项配置（注册/非法值拒绝；三级继承 + 60s 默认）+ 1 项 GOAWAY 帧单元测试。
- 新测试组在 workspace 全量并行构建下连续 5 轮全绿；workspace **698/698**（689 → 698）；clippy 零警告；fmt 干净。
- 观察：`gzip_multi_chunk_and_206_skip` 在首次全量运行中失败一次（断言详情未捕获）；单跑 ×3 与全量重跑均通过——已记为开放台账条目（仅观察，机制未明）。

### 状态与下一步

- client_header_timeout 条目已了结（open 行 → fixed 行）。偏差已记录于台账：ch_timeout 于 accept 时取自默认服务器（ka_timeout 判据）；TLS 握手停滞无专项测试（TLS 夹具不可参数化——机制与明文窗口共用）。批次继续：proxy_intercept_errors → master 重生 → h2 中继窗口门控 → serialize 重试。

## 会话 31 记录（2026-12-30：fd 关闭验证易感单元测试加固——对端 EOF 探测替代裸编号断言；分支 `fix/flaky-fd-close-tests`）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）
> 剩余 ISSUES 台账条目；每任务推送/PR/合并已授权）。本会话以最小
> 条目开启该批次；其余按序推进（client_header_timeout、
> proxy_intercept_errors、master 重生、h2 中继窗口门控、serialize
> 重试）。

### 修复

- 2026-12-29 两 fd 关闭测试（`proxy_session_close_fd_idempotent_no_double_close` / `proxy_session_drop_closes_fd_once`）在 `close_fd` 后立即断言裸 fd 编号失效（`fcntl` EBADF）——并行套件下其他测试可在检查窗口内重开刚释放的编号（历史易感：main 5 跑 1 失败、2026-12-29 分支 7 跑 2 失败；台账条目因检查窗口极小、除该断言外语义无竞态而暂缓）。
- 两测试以会话 28 无竞态模式重写（首例 `h2_dead_stream_never_pools_upstream_fd`）：会话 fd 改为 socketpair 端，关闭经对端探测——`MSG_DONTWAIT` recv 返回 EOF 观察的是真实对象状态，不受 fd 编号复用影响（回归路径不阻塞：DONTWAIT）。编号复用模拟半段保留（测试自有 `File::open` 取回已释放编号；二次 `close_fd` 不得关闭它）——其断言落在测试自有 fd 上，按所有权无竞态。
- 生产代码不变（不变量始终正确——`close_fd` 关闭一次并复位 -1）。

### 验证

- proxy_session 测试组连续 10 轮在 workspace 全量并行构建下全绿（每轮 3/3）；workspace **689/689**（测试数不变——仅重写）；clippy 零警告；`cargo fmt` 干净。

### 状态与下一步

- 易感测试条目已了结（台账 open 行 → fixed 行）。批次继续：client_header_timeout → proxy_intercept_errors → master 重生 → h2 中继窗口门控 → serialize 重试。

## 会话 30 记录（2026-12-30：空闲 h2 连接的优雅排干 + 心跳空闲回收——延续纪律修复 + conn 读保留加固；分支 `fix/h2-idle-drain`）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）
> 的优雅排干缺口"（运维痛点：每次重部署 QUIT 排干悬挂于浏览器空闲
> h2 keepalive；USR2 升级链的 QUIT 路径同样受益）。

### vendor 语义（对照 ngx_http_v2.c 核实）

- 空闲转换（`ngx_http_v2_handle_connection`，:623-698）：无待发光帧、
  无处理中流 → 已发 GOAWAY？lingering close；否则武装
  **keepalive_timeout** 定时器（`!timer_set` 守护）+ 读 handler 切换
  `ngx_http_v2_idle_handler`（:4582）→ 定时器触发 → finalize（关闭）。
- `ngx_exiting` 期间的初始化（:295-297）：新 h2 连接立即终结。
- 流创建（:3100-3103）：删除读定时器（请求活动期内头部超时不适用）。
- client_header_timeout（:306 初始化、:2622 头部等待；默认 60s——
  ngx_http_core_module.c:3497）——anginx **未实现** → 首请求前停滞
  不在本范围（新开放台账条目）。

### 修复

- `H2Shared.idle_since: Option<Instant>`——末流完成且队列为空时盖章
  （对照 keepalive 武装），每次 dispatch spawn 与延续重申时清除。
- 心跳扫描（`sweep_idle_h2`，每 10 拍 ≈ 1s）：回收空闲超过
  `keepalive_timeout` 的连接——排干期间立即关闭（对照 ngx_exiting）。
  关闭采用 shutdown 优先（唤醒在途读 + 发 FIN，对照
  on_keepalive_timeout）→ remove_task。谓词（`h2_idle_for_close`）：
  h2 连接、Reading 态、无写出缓冲、非 `ka_idle`（静态路径 h2 连接由
  KaIdle deadline 回收——每连接单一回收机制）、共享状态空闲（无
  busy/active/排队/待发光帧）、空闲盖章已超窗（或排干中）。
- `close_idle_connections`（QUIT 一次性批量）扩展同一谓词——QUIT 时
  空闲的 h2 连接立即关闭（此前：排干无限等待浏览器挂断）。
- **延续纪律修复**（设计扫描谓词期间发现的先存缺口）：
  `h2_stream_complete` 的出队从不重申 `busy`/`active`——延续流以
  busy=false 运行 → 后续请求绕过队列门（单连接并行流）、RST 中止
  错过活动流检查、扫描可能把请求进行中的连接误判为空闲。现在出队
  立即重申（spawn 前 `busy=true; active=sid; idle_since=None`）。
- **conn 读保留加固**（会话 28 模式扩展）：`HttpConn.read_buf`
  Box<UnsafeCell> → Arc<[u8]>；`register_read` 在 armed_reads 保留
  克隆；条目在真实 CQE 观察（on_read / on_tls_handshake）或经
  stale-CQE 派发路径释放——拆除竞态类别（SQE 在途期间移除 → 内核写
  已释放缓冲）对 h1 空闲关闭、QUIT 批量关闭与新扫描全部闭合。
  file-read SQE 目标为 FileSess 自有缓冲（无可达的在途移除路径——
  不变）。
- 新 `Slab::scan_cookies_if`（非破坏性 cookie 扫描——`remove_if` 的
  只读姊妹）+ 单元测试。

### 验证

- 新单元测试：`h2_idle_predicate_matrix`（窗口超时/未超时、排干覆盖、
  首请求前、活动流、待发光帧、ka_idle 排除、写出缓冲、非 h2）+
  `scan_cookies_if_collects_live_matches`。
- workspace **689/689** 全过（687 + 2）；clippy 零告警；fmt 干净；
  注释语言自查 0/0。
- 演示服务器 QUIT 排干验证随下次重部署执行（浏览器空闲 h2
  keepalive——原始悬挂场景）；error_page 套件期望（88 检查）同轮验证。

### 状态与下一步

- 台账排干条目已了结；两条新修复行（延续纪律、conn 读保留）；一条
  新开放条目（client_header_timeout 未实现）。
- 余留开放项：h2 中继窗口门控、master 重生、serialize 重试、
  fd-close 易感测试、proxy_intercept_errors 指令、client_header_timeout。

## 会话 29 记录（2026-12-30：error_page 拦截上游产生的 5xx——继承链解析 + intercept-off 透传对齐；分支 `fix/error-page-upstream-5xx`）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）
> 项）；选定 error_page 上游 5xx 条目（nginx 语义缺口，vendor 核实
> 链路；用户从开放项中选定）。

### 诊断

- 演示 /slow/ 裸 504 根因：合成失败路径仅以 http 级列表守护
  （`config.error_pages`）——演示 conf 的
  `error_page 500 502 503 504 =500 /50x.html` 在 **server** 级 →
  列表为空 → 拦截被静默跳过。静态/校验路径用
  `effective_error_pages(server, loc)`（继承链），故 404 正常而 504
  不正常；四个代理路径的 doc 注释声称的继承代码并未实现。
- 修复期间发现第二处矛盾：缓冲代理完整路径（`finish_proxy`）对
  **真实上游响应**应用 error_page（仅全局列表）而流式路径对 ≥300
  原样透传——后端 503 小 body 被拦截、大 body 透传。nginx 默认
  （`proxy_intercept_errors` off——ngx_http_upstream.c:2710-2726）：
  真实上游响应从不拦截。

### 修复

- 全部合成失败路径（`proxy_upstream_failed`、`h2_fail`、
  `chunked_body_error`、h2 请求错误闭包）经
  `effective_error_pages(server, loc)` 解析；location 经 normalize
  重匹配请求 URI；h2 流任务经 `H2Shared.server_idx` 携带
  listener/SNI 默认服务器索引（与 remote_addr 同一携带模式——流
  任务无 conn 访问）。
- `h2_error_frames_resp` 对 error_page 解析后的合成响应成帧；
  `dead_status` 记录覆盖后状态（LOG 阶段与客户端所见一致）。
- `finish_proxy`：真实上游响应不再应用 error_page——原样透传
  （intercept-off 默认；缓冲与流式一致）。
- 400 解析错误/URI 归一化路径保持已记录的 http 级简化（彼处
  location 未知）。

### 验证

- 4 项新单元测试：server 级 `error_page 504 =500 /50x.html` 拦截
  代理读超时（h1 裸客户端 + h2c curl 框架）；全局 error_page 503
  下真实上游 503 透传（钉住移除）；server 级 chunked 400 拦截。
- workspace **687/687** 全过（683 + 4）；clippy 零告警；fmt 干净；
  注释语言自查 0/0。
- 演示套件期望已更新：/slow/ 主站 + TLS → 500 + 自定义页 body
  （检查 86 → 88）；conf 注释/index/sub-demo/README（英中）对齐
  ——**服务器重部署 + 套件运行待执行**（演示站正被用户测试）。

### 状态与下一步

- error_page 语义缺口已了结。新开放台账条目：
  `proxy_intercept_errors` 指令未实现（可选拦截半边；透传默认已
  一致）。
- 余留开放项：h2 中继窗口门控、master 重生、优雅排干空闲 h2、
  serialize 重试、fd-close 易感测试。

## 会话 28 记录（2026-12-30：演示站浏览器级修复——h2 帧层与流控、TLS 截断、armed-read UAF、EINTR、chunked panic、TLS conf 镜像；分支 `fix/h2-gzip-materialize`）

> 触发：用户指令——"https主页内的功能还是有些问题，自己控制浏览器
> 测试修复"（会话 27 HTTPS 工作流续作，同一分支）；按此前指令，
> example/ 全套 HTTPS 测试在演示服务器执行。

### 诊断链（浏览器驱动，五层纵深）

1. **TLS 大 body 截断**——套件 TLS 大文件检查暴露 64 KiB 边界截断。
   根因：bulk `Writer::write_all` 喂入 rustls——64 KiB 发送缓冲限额
   静默截断（`apply_limit`），缓冲满时 `Ok(0)` 表现为 WriteZero，被
   `let _ =` 吞掉。修复：`tls_feed_and_drain`（feed → 缓冲满 →
   `write_tls` 排空 → 重试 → 最终排空），应用于 HTTP/1 TLS 路径与
   h2 帧写出两处。测试客户端 harness（`tls_exchange`）自身存在
   rustls 协议违例（feed 无视 `read_tls` 消耗；整块喂送超 deframer
   限额），掩盖了服务端截断——以交错 feed → process → drain 循环
   修复。验证：12/12 协议×尺寸矩阵 sha256 全精确；TLS 1 MiB 现
   9–15 ms；2 单元测试（307200B，h1/h2）+ 套件 sha256 检查。
2. **Worker SIGSEGV（堆破坏）**——core dump 回溯
   （`_int_malloc ← calloc ← dispatch`）锁定在途上游 Read SQE 比
   buffer 活得久：close 不取消已武装 SQE；后端延迟响应（/slow/
   ~3 秒睡眠，proxy_read_timeout 拆除后）拷贝进已释放堆。修复：
   任务自有 `Arc<[u8]>` 读缓冲 + `armed_reads` registry（cookie →
   Arc clone；真实 CQE 时移除——`res != -ETIME`——或经 dispatch
   stale 路径；slab 代际保证 cookie 唯一）。shutdown-first 保留为
   尽力唤醒。验证：套件连续 3 轮，零段错误。
3. **EINTR 致命事件循环**——信号中断 `io_uring_enter`（strace
   attach）杀死 worker（exit(1) → master 防崩溃循环守护拒绝重生）。
   修复：`run()` 的 poll 对 EINTR 重试。
4. **ka2 静默 502（h2 池污染）**——套件 keepalive 复用测试首请求在
   每轮 TLS /slow/ 一致性测试后 1–2 秒失败。机制：
   `h2_stream_complete` 将失败流的上游 fd 入池（守护条件恒真——
   headers 未收到）；后端延迟的 `{"slept_ms": 3000}` 落入存活的池
   连接；下一复用者解析为损坏响应起始 → invalid-header（不在重试
   类内）→ 静默 502。修复：死流在池块前关闭上游 fd（nginx
   keepalive 语义：仅干净完成的交换被缓存）。验证：86/86 ×3，
   ka2 绿。
5. **浏览器帧层悬挂 + 流控死锁**——Edge 测试（宿主机 headless
   Edge + puppeteer-core/CDP）导航悬挂。CDP net-log 显示 TLS +
   ALPN h2 已协商、请求已发、无响应；服务端记 "hpack decode
   error"。明文 h2c 端口 tcpdump 抓包 + curl wire 矩阵定位两个
   帧层缺陷：(a) Chrome/Edge 在导航 HEADERS 置 P 标志（0x20）——
   5 字节内联流依赖字段以块起始垃圾进入 HPACK；(b) `on_priority`
   要求 8 字节 payload，而 RFC 7540 §5.3 / nginx 定义为 5 字节
   （真实 PRIORITY 帧全会被 GOAWAY——单元测试编码了同样的错误
   长度）。修复：`on_headers` 剥离 + 解析 + 折叠内联优先级（cf.
   ngx_http_v2_state_headers `set_dependency`），长度检查 RFC
   合规，测试以 5 字节 payload 重写。**合并备注**：PR #10
   （`fix/h2-browser-compat`）曾携带同一字段的 frame.rs 剥离变体但
   不折叠——两分支合入时已去重（本分支实现为超集；frame.rs 剥离
   已移除）。
   帧层修复后 Edge 能加载站点，但页内 1 MiB fetch 失败
   （ERR_CONNECTION_CLOSED）；curl 确定复现（复用连接第二个请求
   恰好停滞于 16384 字节，3/3；抓包证实客户端从未发
   WINDOW_UPDATE）。机制：`response_frames` 只发首个 MAX_FRAME
   块、余量挂起——`flush_pending` 仅当客户端字节到达时运行，而
   客户端（在已授权窗口内有权等待，RFC 7540 §6.9）在等数据。
   修复：`response_frames` 立即冲刷 pending 队列——整个窗口余量
   一次推出（cf. ngx_http_v2_send_chain）。

### 演示 conf + 套件

- TLS server 块缺少主站 location（autoindex /files/、SPA /probe/、
  regex /avatar/、error_page 5xx、代理超时、/v1/）→ 主页功能链接
  HTTPS 下全 404；conf 现已镜像。套件新增 TLS 1 MiB sha256 完整性
  检查（h1/h2）与 /slow/ 一致性时序；frameprobe 块移出（PR #10
  范围）。

### 验证

- workspace 672 → **679** 测试全过（新增 7：TLS 大 body h1/h2、
  死流不回池、内联 PRIORITY 剥离+折叠、PRIORITY 长度错误、复用
  连接余量、chunked 饱和）；fmt + clippy 干净。
- 演示套件 **86/86 ×3 轮**（ka2 绿），零段错误，error.log 干净；
  curl wire 矩阵（TLS + h2c × css+large / large+large / large×3 /
  large+css）全部 exit 0 且字节数完整。
- **Edge 浏览器测试全绿**：主页 200、按钮（echo/stats/chunked）
  工作、全部同源链接按设计预期（/slow/ 504、/nope 404）、bench
  仪表盘渲染、页内 1 MiB fetch 完成（200/1048576）；仅剩两条预期
  console error。

### 台账

- 新增 9 条已修复行 + 2 条开放观察（error_page 上游 5xx 透传——
  vendor 核实偏差；master 不重生信号致死 worker——刻意偏差）；
  fd 复用竞态开放行获会话 28 佐证（新池测试在并行负载下命中同一
  竞态，以 socketpair 对端 EOF 探测模式加固）。

## 会话 27 记录（二）（2026-12-30：演示站 HTTPS——h2 + gzip 物化、TLS ALPN 双协议、演示套件扩展；分支 `fix/h2-gzip-materialize`）

> 触发：用户上报——帧层修复（之一，分支 `fix/h2-browser-compat` /
> PR #10）之后浏览器不再转圈，但渲染**空白页**；后续指示：在演示
> 服务器执行 example/ 全部 HTTPS 功能测试、有问题则修复（同分支
> 开发）。分支：`fix/h2-gzip-materialize`（按开发起点纪律从最新
> main 创建）。

### 诊断

- access log 显示浏览器 h2 请求已完成（200、3730 body 字节）——
  文档已送达；渲染在客户端失败。
- 带 `Accept-Encoding: gzip` 的 curl h2 抓取暴露不一致：响应宣告
  `Content-Encoding: gzip` + `Vary: Accept-Encoding`，但 body 是
  **原始** 3730B HTML（`file`：纯文本）。同头部的 HTTP/1.1 路径
  返回真 gzip（1858B、`1f 8b` 魔数）。浏览器总是发送
  Accept-Encoding——裸 curl 与 raw-socket 探针从不发送，故测试
  套件（与之前所有探针）从未捕获。
- 机制：postprocess 的 gzip 分支在流式文件响应上宣告编码
  （chunked + Content-Encoding + Vary）并把压缩推迟给 HTTP/1
  文件读循环编码器（`StreamedFile` 的 `gzip_level`）；h2 路径随后
  将文件物化为完整 body（`static_mod::materialize`）并原样发送——
  gzip 宣告下的原始字节（`response_frames` 剥掉 chunked 框架，
  对 h2 而言正确）。

### 修复（已落地）

- `static_mod::materialize` 在 `gzip_level` 置位时压缩 body
  （`crate::gzip::compress`；实际不可达的压缩错误路径保留原始
  body 并去掉编码宣告以保持响应一致）。无标志响应不受影响
  （同步 `serve()` 兜底与 sub_filter 路径在 gzip 分支之前运行——
  彼处 `gzip_level` 为 None）。

### TLS ALPN 双协议 + 演示套件 HTTPS 扩展（已落地）

- 按后续指示（在演示服务器执行 example/ 全部 HTTPS 功能测试、
  有问题则修复），套件扩展 **70 → 81 项**，并修复一处偏差：
  - F 节新增（浏览器场景回归）：TLS-h2 + `Accept-Encoding: gzip`
    （`--compressed` 解压回环 + 真实压缩魔数 + Content-Encoding/
    Vary 宣告——空白页层）、浏览器风格富请求头、PRIORITY 标志
    HEADERS 与拆帧场景的 raw-socket 探针（转圈层；帧级回归同时
    存在于之一的单元测试）。新增过程中发现并修复两处测试自身
    缺陷：`gethdrs` 缺 `-k`（演示证书不在服务器信任库 → 头部
    dump 为空）与 Vary 断言写了小写值（h2 小写的是字段名而非
    值）。
  - **TLS ALPN 双协议**：服务器 ALPN 列表原为仅 h2——
    http/1.1-only 客户端握手被拒；nginx 以 h2 + http/1.1 服务。
    修复：列表补 http/1.1。TLS→HTTP/1 派发路径（此前从未走通
    ——ALPN 总选 h2）已在服务器在线验证：静态 200、代理回显、
    gzip body（1f8b）、浏览器路径不变（offer h2 仍选 h2）、ALPN
    选择双向确认（openssl 探针）。新单元测试
    `tls_alpn_http11_only_get`；套件新增：TLS http/1.1 静态/
    代理/gzip。了结记于 `fix/h2-browser-compat`（PR #10）的 ALPN
    偏差条目——合并时删除该开放行。

### 验证

- workspace **672/672**（3 项新单元测试：物化 gzip 标志 → 魔数
  + 解压往返与原文一致；无标志 → 原始 body；TLS ALPN
  http/1.1-only 请求）；clippy 零告警；fmt 干净。
- 演示服务器套件：**81/81**——70 项基线 + 11 项新
  HTTPS 测试，全部在已部署二进制上通过。
- 演示服务器重部署（增量构建 + 重启）：h2 + accept-encoding →
  1858B gzip body，gunzip == 原始 3730B 页面；h2 无
  accept-encoding → 原始 3730B；HTTP/1.1 不变；之一的探针矩阵在
  合并二进制上重跑：5/5 全 200、error.log 干净。
- 浏览器复验：待用户侧重试。

### 状态与下一步

- 开放（已落账）：空闲 h2 连接的优雅排干缺口（
  `close_idle_connections` 排除它们；重部署时 QUIT 悬挂于浏览器
  空闲 h2 keepalive——TERM 兜底）；nginx 语义对照已记入条目。
  ALPN 偏差由本分支了结（已修复行——PR #10 的开放行已随合并删除）。
- 合并备注：之一与之二触及相同台账/进度区域——两分支合入时已
  解决（PR #11 先行、PR #10 随后）：frame.rs 剥离去重、以会话 28
  的 conn.rs 折叠为准；两段记录均保留。

## 会话 27 记录（2026-12-30：h2 浏览器兼容——部署演示站转圈根因了结并修复：内联 PRIORITY 字段、跨读边界帧重组、协议错误 GOAWAY）

> 触发：用户上报——部署演示站（TLS 端点 :18443）浏览器
> 一直转圈进不了页面。分支：`fix/h2-browser-compat`（按开发起点
> 纪律从最新 main 创建）。

### 诊断（在线服务器证据）

- error.log 时间关联：六条 "hpack decode error" 告警与用户浏览器
  尝试时刻精确吻合；access log 零条目 → 浏览器请求全部在完成前
  死亡。curl over h2 全程成功（nghttp2 从不置 HEADERS PRIORITY
  标志；Chrome/Blink 置）。
- 对运行中服务器的 raw-socket 探针矩阵（python3、ALPN h2）：正常
  单写 → 200；HEADERS 带 PRIORITY 标志（dep 0 / weight 201 与
  16）→ "hpack decode error"、仅返回 SETTINGS 对、**连接悬挂**
  （转圈）；HEADERS 帧跨两次写从中拆分 → GOAWAY（"frame
  error"）；写在帧边界处拆分 → 200。
- 机制：① `parse_frame` 剥 PADDING 但不剥 PRIORITY 标志的 5 字节
  内联字段 → HPACK 把优先级字节当表示形式解码；② `H2Conn::feed`
  丢弃不完整帧的未消费尾部 → 任何跨读边界的帧使连接失同步；
  ③ hpack / 伪头部 / method / path / DATA 顺序错误路径仅推裸
  `ProtocolError` 事件、无 GOAWAY 不关闭 → 客户端永远等待（转圈
  放大器——重部署时在线证实：用户转圈标签页持有的 ESTAB 连接
  阻塞 worker 优雅排干，QUIT 悬挂直至 TERM）。
- 附带探针：TLS ALPN 仅 offer h2——http/1.1-only 客户端握手被拒
  （nginx offer h2 + http/1.1）。记开放偏差条目（本分支未修——
  范畴：ALPN 列表 + TLS http/1.1 派发验证）。

### 修复（已落地）

- `frame.rs`：`parse_frame` 对 HEADERS 在 padding 剥离后去掉内联
  优先级字段（[pad_len][priority][fragment][padding]；<5 字节 →
  frame error；其他帧类型不动）。
- `conn.rs`：`H2Conn::pending` 残字节缓冲——`feed` 前置上一次
  feed 的未消费尾部并保留新的不完整尾部（受 65535 帧长上限
  约束）；`maybe_complete` 接收帧输出缓冲；所有连接级协议错误
  （hpack 解码、未知伪头部、缺/非法 :method、缺 :path、DATA 先于
  END_HEADERS）现在发 GOAWAY 并关闭（对照 ngx_http_v2_
  connection_error）。

### 验证

- workspace **676/676**（7 项新回归：帧级 4 + 连接级 3；
  DATA-before-END_HEADERS 断言增强）；clippy 零告警；fmt 干净。
- 演示服务器重部署（增量构建 + 重启）：全探针矩阵 **五场景全部
  200**（PRIORITY 标志 ×2、拆分帧、边界拆分、正常），error.log
  **零新增**；curl h2 + HTTP/1.1 健康检查通过。
- 浏览器复验：待用户侧重试（转圈上报来自用户浏览器）。

### 状态与下一步

- 浏览器 h2 路径已在帧层修复；HTTP/1.1 明文端口（18080）全程
  不受影响。
- 开放：serialize 侧重试仍为唯一排队的 perf 项（上文 TLS ALPN
  仅 h2 偏差已随合并由之二 ALPN 修复了结）。

> 合并备注（2026-12-30）：随 `fix/h2-gzip-materialize` 一同落地
> （PR #11 先行合并）——frame.rs 内联字段剥离已移除，以会话 28
> 的 `on_headers` 解析 + 折叠 + 校验（超集，cf.
> ngx_http_v2_state_headers）为准；跨读边界帧重组与协议错误
> GOAWAY 原样落地。

## 会话 26 记录（2026-12-29：B/D 专项——解析/查找常数因子 + 代理每请求机械落地；server-bound 计量协议了结配给搅动问题）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）
> 分支：`perf/bd-hotpath-microopt`（续作）。

### 目标 3+4——零分配热路径改动组（已落地）

先行摸底：每请求分配清单——B 路径 ~19–20 对 malloc/free（keepalive
转换处的解析器重建、每请求头 name/value 克隆、path/host 字符串、两
次 `remote_addr` 格式化、`decide_keep_alive` 小写副本、
`find_server_for` 小写 + refs Vec、effective root/index 克隆）；D
路径 ~30（同前另加 `start_proxy` 整请求克隆）。改动（全部行为保持）：

- **解析器缓冲复用**：`RequestParser::reset()`（含
  `RequestLineParser`/`HeadersParser` 子 reset）——keepalive 转换按
  新解析器语义重建管线状态，但保留内部缓冲容量（每请求免 ~6–7 次
  分配；`ngx_http_set_keepalive` 重建语义不变——`is_idle` 与解析
  状态复位一致；回归测试覆盖部分/完成/带 args 周期）。
- **零拷贝 UTF-8 视图**：`utf8_view` 辅助函数（合法输入直接借用已
  解析字节；非法输入回退 lossy 转换——产物与之前一致）替换请求行
  派生与 `postprocess_response` 中 path/host 字符串的
  `from_utf8_lossy().into_owned()` 拷贝（~4 次分配）。
- **每连接对端地址缓存**：`HttpConn::peer_str`（accept 时一次性
  格式化）供给 `PhaseCtx.remote_addr` 与 LOG 阶段，替代每请求两次
  `to_string()`；h2 共享状态取自缓存。
- **零分配大小写不敏感扫描**：`ci_contains` 替换
  `decide_keep_alive` 与三处 upstream-close 检查的"小写再 contains"
  模式；`find_server_for` / `match_wildcard_names` 重写为单遍 ASCII
  大小写不敏感直比（无 `to_lowercase`、无 `format!`、无 refs Vec——
  对照 ngx_strlow 的 A-Z 范围；regex 分支保留小写副本作为冷路径）。
- **PhaseCtx 配置借用化**：`effective_root` / `effective_index` 返回
  引用（统一生命周期，对照 `effective_proxy_pass`）；
  `PhaseCtx.root/index` 借用（~3 次分配）。
- **代理每请求机械（D）**：`start_proxy` 不再克隆整个
  `ParsedRequest`——method 前置提取、借用限定于 hash-key 与请求
  构建两处（免 ~10 次深度分配）；流式收尾把头列表 move 进合成日志
  响应而非克隆（keep_alive 前置拷贝）；`build_proxy_request` 将
  Host 头直接写入输出缓冲（免 `format!` 临时量）。

### 计量——server-bound 协议了结搅动问题

会话 25 的单实例 ab 台架先显示改动组 **ut −13.8% 但净 +6.6%（st
+24.4%）**——与已回退 serialize 重写完全一致的配给搅动签名（更快的
用户相使 worker 在 ab 配给下更早到达 io_uring 等待 → 更多阻塞/唤醒
周期 → 调度器/唤醒内核时间）。佐证：该轮四个低搅动窗口（第
8/11/12/14 对）new 总量已明显低于 base（9.3–10.5 对 10.5–12µs）。

**server-bound 变体**（K 个并行 ab 实例打满服务器——ISSUES serialize
条目记录的重试条件，在本机以无新工具方式近似）：

- B 类（K=4，12 对，40 万请求）：ut −13.44% / st +0.59% /
  **total −5.81%**（11.400 → 10.738µs/请求；new 总量 12/12 对更低，
  ut 12/12 对更低——零重叠）。
- D 类（K=2——vendor nginx 上游不致成为瓶颈，12 对，40 万请求）：ut
  −13.31% / st +1.24% / **total −2.64%**（32.175 → 31.325µs/请求；
  new 总量 11/12 对更低，ut 12/12 对更低）。
- ut 收益与分配算术吻合（~19–20 次分配 ≈ B 0.66µs；D 另加请求克隆
  移除 ≈ 1.19µs）——机制得到确认，st 惩罚完全由配给伪影解释
  （server-bound 负载下 st 持平）。

### 验证

- workspace **665/665**（新增解析器 reset 测试）；演示站 **70/70**；
  clippy --all-targets 零警告；fmt 干净。
- 计量前冒烟：两二进制 B（200 hello world）与 D（经 ：8081
  vendor-nginx 上游 200）均正常。

### 状态与下一步

- B/D 专项：目标 1（系统调用）、3（构造侧）、4（解析/查找 + 代理
  机械）已落地；serialize 重试为唯一排队项（ISSUES 开放条目——协议
  已可用）。~1.3µs 内核侧余差（io_uring 结构 vs epoll）属架构性——
  非微优化目标。
- 计量注意事项更新：本 VM 上 CPU/req 指标在 **server-bound 负载**
  （并行 ab）下可靠；单实例 ab 配给通过 st 搅动系统性惩罚更快一方
  ——每次结果须记录负载模式。
- 分支卫生：会话 25/26 的四个 commit 按提交卫生规则合并为一个
  `perf:` commit；已推送（用户授权）。

## 会话 25 记录（2026-12-29：B/D 微优化专项——系统调用合并落地；serialize 重写经调查回退）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）
> 开启 B/D 微优化专项。分支：`perf/bd-hotpath-microopt`（自 main
> `7c895a8`）。

### 计量基建（一次性，VM /tmp——不入库）

- **交错 A/B 工具**：逐对交替二进制（顺序对冲），每运行指标 = RPS +
  **CPU/req**（ab 计量窗口内 /proc worker utime+stime 增量 / 完成
  请求数）；B 类负载 `-k -n 400000 -c 50`。会话中途扩展：utime/stime
  拆分、minflt 计数、master 进程排除。
- **噪声底**（自比对 12 对）：中位摆动 ±3.6%，单样本 σ ≈ 1µs。
  **本 VM 上 RPS 不可用**（客户机时钟跳变：离群值高达 1.47M RPS）
  ——CPU/req 为记录指标。
- **同机 nginx 参考**：7.78µs/req（B 类，样本 7.67/9.15/7.78）vs
  anginx main 基线 ~13.8µs（+77%——与会话 22 WSL2 的 12.6 vs 7.5
  一致）。

### 改动 #1——系统调用合并（已落地，commit `23ef381`）

- `serve_path`：三探测（is_dir + is_file + metadata——三次 stat）
  归一为单次 `std::fs::metadata`（type/size/mtime 同源；探测失败归一
  404 臂——与旧三探测语义等价；index 候选冷路径重探测解析后文件）。
- `read_range`：lseek+read → `FileExt::read_at`（pread；短读循环保持
  read_exact 语义含 UnexpectedEof 文案）。
- 每请求文件系统调用：**6 → 3**（stat/open/pread；nginx open+fstat
  为 2）。
- 计量：B 类 CPU/req 中位 **14.1 → 11.78µs（−16.5%，6/6 对）**；
  后续运行复证（10.0–11.8µs）。
- 验证：ngx-http 378/378、workspace **664/664**；clippy
  --all-targets 零警告；fmt 干净。

### 改动 #2 尝试——无分配 serialize（已调查，回退 → ISSUES 开放条目）

- 重写：逐行 `format!` → 直接字节写入 + 缓冲写 `write_http_date` +
  编译期 `SERVER_STR` 常量。
- 微基准（独立程序；含/不含逐次分配 churn 两版）：新 73–160ns vs
  旧 674–688ns/op——**快 4–9 倍**。
- 服务器级：utime/req −1.3µs（收益确认，与微基准一致）**但
  stime/req +1.9–2.3µs → 净 CPU/req 在 6 次独立运行（46 对）中回归
  +5.6–22%，每次均为旧版 serialize 占优**。
- 诊断（全部排除归因）：系统调用清单一致（strace -c -f，20 万请求：
  总量 1,016,472 vs 1,016,461；每请求 write/openat/statx/pread64/close
  相同；io_uring_enter 16090 vs 16075）；双侧缺页为零（minflt/req
  0.000）；master 排除——无变化；strace 汇总巨量 wait4 判定为 tracer
  伪影（定向 trace：真实 14 次）；codegen 干净（无硬件除法——umulh
  magic 乘法；serialize 双侧 ~3KB；二进制大小差 ≤56B）。
- **已回退**（树 = 改动 #1 状态）；设计与全部计量数据记录于 ISSUES
  开放条目，供更好工具（PMU 机器上的 perf/上下文切换计数，或会话 22
  协议所在的 WSL2 x86_64 主机）重试。
- 尝试期间抓到的 bug：首版 `push_dec_padded` 的补零循环无上界
  （`while buf.len() - i < width`——两操作数均不变）→ Vec 无限增长
  → 测试运行 **OOM SIGKILL**（确定性、内存充足——起初误读为瞬态）。
  独立最小复现二分法数分钟定位；计量campaign前已修为计数式
  `for _ in digits..width`（回退的设计携带修复版）。教训：
  “确定性 SIGKILL + 内存充足” = 无界分配。
- **perf 后续（机制候选）**：相同负载下软件事件对照（perf stat 挂
  服务器进程组，每侧 3 样本；apt 装好工具）：**context-switches
  opt2b ≈ opt1 的 2.5–3 倍**（中位 ~28k vs ~10k / 40 万请求运行；
  3/3 方向一致），page-faults 与 cpu-migrations 持平。机制候选：更快
  的用户态阶段使 worker 更早到达 io_uring 等待点——ab 配给负载下
  （单线程 ab 在本 VM 封顶 ~230–260k RPS）下一 CQE 尚未到达，worker
  更多睡眠/唤醒轮次；多出的调度/唤醒开销解释了 stime 上升的一部
  分——非全部（换算 ~+0.1–0.4µs/req vs 实测 +2µs）。含义：**ab 配给
  平台经配给搅动系统性惩罚更快的一侧**——需服务器绑定负载发生器
  才能公允重判该重写；utime 收益独立成立。ISSUES 条目已按此从
  “机制未明”升级。

### 改动 #3——构造侧分配清理（已落地，commit `35ea9e7`）

- 热路径 `StreamedFile.path` 移动代替 clone（`serve_path`）；
  `finalize_response` take 代替 clone（`resp.file`）；
  `HttpResponse::new` headers 预置容量 8（典型静态/代理响应 4–8 个
  头——消除 1→2→4→8 增长 realloc）。
- 计量（交错 A/B，12 对）：cpu/req 中位 10.97 → 10.89µs（−0.2µs
  均值、7/12 对为负）——预期效应（~200ns）**低于工具噪声底**（自
  比对 ±3.6%）；**无回归信号、无 stime 异常再现**。按机械（每文件
  响应严格更少分配）+ 无回归计量保留。验证：ngx-http 378/378（行为
  不变——纯分配路径清理）。

### 状态与下一步

- 分支状态：`23ef381`（改动 #1）+ `9d32687`（文档）+ `35ea9e7`
  （改动 #3）+ 本记录更新。
- **同机 nginx ut/st 拆分**（本会话实测，3 样本）：nginx ut ~2.55 /
  st ~4.83 / 总 7.38µs vs anginx 改动 #1 态 ut ~5.2 / st ~6.2 /
  总 ~11.4µs——余差拆 ~2.6µs 用户侧 + ~1.3µs 内核侧（io_uring 结构
  vs epoll）。
- 余留已识别目标（ISSUES B/D 条目）：解析/查找常数因子（被阻塞的
  serialize 肥 ~500ns 之外最大的可识别用户侧项）；代理每请求机械
  （D 的余差）。构造侧已完成（改动 #3）；serialize 侧受配给搅动
  条目阻塞。
- 本会话习得的计量告诫：本 ab 配给 VM 上 ~5% 以下的 CPU/req 差异
  不可分辨（配给搅动惩罚更快一侧；噪声底 ±3.6%）——噪声底以下条目
  仅按机械 + 无回归守护保留。
- 注：会话 22 基线比值测自另一台机器（WSL2 16 vCPU 钉核）——与本
  VM 不可比；本会话逐项验收 = 交错 A/B CPU/req 协议（本会话工具）。

## 会话 24 记录（2026-12-29：问题台账条目——心跳驱动 deadline 跟踪）

> 触发：用户指示——"搜索PHP的相关网站，可部署anginx用于demo的网站。"随后选定形态B：在新分支开发、验证测试完整后创建 PR 合并；完整网站不入 git——部署运行于服务器、本地留存副本供快速测试。（演示网站身份按演示内容纪律不入仓库。）
> `perf/timeout-sqe-heartbeat`（自 main `7c895a8`）。台账三项开放
> 条目中两项于本会话落地；第三项（B/D 热路径差距）继续排队为专项
> 微优化会话。

### 台账条目——超时 SQE 累积（开放 → 已修复）

- **改动**：每臂 one-shot `Timeout` SQE（keepalive 空闲重挂 + 代理
  connect/send/read 阶段 + h2 流阶段）替换为心跳驱动
  `DeadlineTable`（HashMap cookie → (Instant, kind)）：每次操作注册
  即武装（重武装即替换——对照 ngx_add_timer），任务移除经新
  `remove_task` 包装即清除（覆盖全部 15 处 `slab.remove`——对照
  ngx_del_timer），批量空闲关闭路径（`close_idle_connections`）
  清扫，由既有 100ms 心跳按存活任务 state/kind 校验触发
  （`fire_deadline` 向不变的处理器注入合成 ETIME——504/重试路径
  完全一致）。
- **移除**：`KA_TIMEOUT_BIT` 及其派发分支、`HttpConn::ka_ts`、
  `ProxySession::timeout_ts`（UnsafeCell + 5 处初始化）、
  `push_proxy_timeout` / `push_h2_timeout`（unsafe 裸指针 SQE 臂）
  ——超时机械现以*存活*任务为界，不再随请求速率 × 超时窗口累积
  内核定时器对象。
- **偏差**：派发延迟 ≤ 心跳周期（100ms）——与 DNS 轮询/停止信号
  路径同类；对秒级超时指令无实质影响（代码 + burst-handling.zh.md
  注记）。
- **验证**：`DeadlineTable` 单元测试 ×4 新增（武装/到期、重武装
  替换、清除、清扫）；workspace 664→668 全过；clippy --all-targets
  零警告；fmt 干净；演示套件 70/70（含 `keepalive_timeout 2s` 空闲
  关闭——真实配置超时路径）。
- **基准回归核查**：会话 22 基线比值（A 102.2 / B 89.9 / …）测自
  另一台机器（WSL2、16 vCPU、钉核、ROUNDS=5 中位——见 m9-report
  环境表），与本 4 CPU colima VM（<8 CPU 自动跳过钉核）**不可比**。
  同机 sanity：两次 1 轮 bench-m9（main vs 分支二进制）受噪声主导
  （nginx 侧对照两轮间波动最高 2.3×）；针对 B 场景（受影响最大
  路径——keepalive 臂每请求执行）的交错 A/B：main 中位 230.0k RPS
  vs 分支 270.2k（**117.5%**——无回归；双侧波动 204k–274k，即该
  VM 噪声底）。突发方案 P1 验收项（B 类 70k RPS 长跑 RSS 稳定、
  bench-m9 全套回归）随排队的 B/D 微优化专项 A/B 协议一并执行。

### 台账条目——listener.rs 过期注释（开放 → 已修复）

- 按台账暂缓备注（"并入下次触码 commit"）折入本分支：模块头注释
  改为经 `Listener::bind_reuseport` 记录 `SO_REUSEPORT`（由
  `master::init_listeners` 应用，listener.rs:302 测试覆盖）。无行为
  变化。

### 新台账条目——`close_fd` 单元测试易感（开放）

- `proxy_session_close_fd_idempotent_no_double_close` /
  `proxy_session_drop_closes_fd_once` 在 `close_fd` 后立即断言裸 fd
  编号失效——并行测试线程可在检查窗口内重开刚释放的编号（实测
  `fcntl(fd, F_GETFD)` 返回 1：重开者置 FD_CLOEXEC）。A/B stash
  计量证实先于本改动存在：main 5 跑 1 失败 vs 分支 7 跑 2 失败——
  与本改动无关；生产代码不受影响（`close_fd` 关闭一次并复位 -1；
  不受竞态影响的幂等半段通过）。仅测试加固暂缓（候选修法已记
  ISSUES）。

### 文档

- ISSUES.zh.md / ISSUES.md：两条目移入已修复；易感测试条目立项
  （开放数 3 → 2）。
- burst-handling.zh.md / burst-handling.md：P1 标记已落地（附形态
  注记——表承载而非字段承载，语义一致）；P3 listener 注释项标记
  完成；排队状态更新（按用户"台账优先"指示，P1 先于 P0 落地）。
- PROGRESS.zh.md / PROGRESS.md：本记录 + 下一步 + 测试基线 668。
- CLAUDE.md：速查测试计数刷新（480 → 668）。

## 会话 23 记录（2026-12-29：io_uring 突发语义核验 + 突发流量应对方案起草）

> 触发：用户问题——"io_uring 必须配置 SQ/CQ 深度，突然大量请求怎么办？
> nginx 是如何处理的？有这种问题吗？"——随后对外部参考资料进行事实
> 核查分析。**仅文档会话**（无代码改动；workspace 维持 664 测试）。
> 分支：`perf/bench-repro-static-fastpath`。

### 已核验发现（vendor nginx 1.27.4 + 本地内核 uapi 头文件）

- **nginx 零 io_uring**：`src/` 全树 grep 零命中；事件模块为
  epoll/kqueue/poll/devpoll/eventport/select/iocp/win32。参考资料
  "nginx 1.21+ 实验性支持 io_uring"与整段"nginx SQE 饥饿"叙事系虚构；
  网络搜索无可用返回，结论以 vendor 源码为准。
- nginx 唯一固定深度 I/O 队列 = **libaio** 上下文（`io_setup(worker_aio_requests)`，
  默认 32——`ngx_epoll_module.c:168-172`/`:278`）；队满时该请求降级
  同步读（`ngx_linux_aio_read.c:121-123`：EAGAIN → `ngx_read_file`）。
- io_uring 语义纠正：SQ 槽位释放绑定**提交**而非完成收割（资料"等
  CQE 再提交"会把管线串行化）；CQ 溢出 → 内核溢出链表 +
  `IORING_SQ_CQ_OVERFLOW` 标志（uapi `io_uring.h:460`），无 `-EBUSY`
  路径。
- anginx 环不变量确认：SQ 2048 / CQ 4096（`IoUring::new` 默认 2×）；
  单 pass 提交突发 ≤ 2048 < CQ → CQ 溢出结构性排除；`poll(1)` 每唤醒
  全收割 CQE（`http_server.rs:1797-1808`）。
- reuseport 状态厘清：指令已落地（`Listener::bind_reuseport`，由
  `init_listeners` 应用；测试 `listener.rs:302`），但 worker 共享
  master fd——per-worker 克隆为已记录偏差（user-guide）；
  `listener.rs:6-7` 模块注释过时（"留待 later"）→ 新记 ISSUES 开放
  条目。

### 方案起草——`docs/burst-handling.zh.md`（+ 英文版）

5 条设计原则 + 已核验现状表 + 优先级项：**P0** 统一 push 失败策略
（两处 assert `http_server.rs:1885`/`:3681` + 16 处未检查裸
`ring.push` → 干净退出 + master 重启；panic = 非正常退出 = 不重启 =
永久容量损失）、**P1** 心跳 deadline 消除超时 SQE（= ISSUES 开放条目
#1 暂缓范畴；100ms MULTISHOT 心跳基建已在，`http_server.rs:114`/
`:1891-1897`）、**P2** reuseport 每 worker accept 分发（可选——重评估
已记录共享 fd 偏差；现模型 c=1000 已验证）、**P3** 防御/对齐项。
明确不做（4 条）+ 验证计划（c=1000 复跑、c=2000 突发 vs
worker_connections、故障注入、B 类 RSS 稳定、bench-m9 回归）已写入
文档。

**实施按用户决定延后**（2026-12-29）：方案先存档，确认后在新分支
开始开发。分支按用户要求推送远程（会话 22 commit `40bfe68`/
`ea8da4f`/`0ab9c36` + 本文档 commit）。

## 会话 22 记录（2026-12-29：性能专项——可复现性基建 + handler 上下文 IO 优化）

> 触发：用户-directed 性能专项——对比 nginx 分析性能、benchmark
> 测试、目标最低达 nginx 吞吐 99%（最好超过）、资源限制压测环境
> 跨机器稳定复现。分支：`perf/bench-repro-static-fastpath`。

### 环境与方（bench-m9.sh 重建）

- 宿主：WSL2（Linux 6.18.58.1-microsoft-standard-WSL2）、16 vCPU
  （Ryzen 7 9800X3D）、24 GB。nginx 1.27.4 以
  `--with-http_sub_module --without-http_rewrite_module` 重编（宿主
  无 PCRE 开发文件；压测配置不含 rewrite/regex）。ab：官方
  apache2-utils deb 无 root 解包（`AB=` 覆盖 + `LD_LIBRARY_PATH`；
  wrk/wrk2 仍被策略阻挡）。
- 可复现性基建：CPU 钉核（taskset；server 0-3 / origin 4-7 /
  ab 8-11，按核数自动规划）、双侧固定 worker_processes 4、实测并发
  下足量场景预热、单侧运行 ≥ ~3s（亚秒级运行实测 ±8pp 瞬态摆动）、
  多轮中位数 + 奇偶轮顺序对冲 + 场景间 1s 冷却、CV% 漂移指标、
  合理性过滤（WSL2 时钟回拨负值指标 → 有界重试）、环境快照 →
  `results/env.txt`。
- 遇到的 WSL2 特性：客户机时钟回拨 corrupt ab 轮次（合理性过滤）；
  无 perf/strace（无 sudo）→ 以代码阅读 + 受控实验替代画像分析。

### 波次模型分析与优化

结构性发现：anginx 把多个 io_uring 波次串行化（静态：头写 → 文件
读 → 体写 = 3；代理：客读 → connect → 发送 → 响应读 = 4），而
nginx 在 handler 上下文内完成 IO（一次 epoll 等待 + 同步 IO）。
WSL2 上每波次成本显著。四项优化落地，每项过完整验证电池（workspace
测试、clippy、fmt、注释语言自查）：

1. **同步文件快路径**（`SYNC_FILE_MAX` 64 KiB，`finalize_response`）：
   小流式体内联读取（`read_range`；失败 → 404 + LOG 重跑）→ 单次
   写出。B：3 波 → 1。
2. **同步写快路径**（`SYNC_WRITE_MAX` 64 KiB、非 TLS，
   `commit_write`）：直接非阻塞 `write(2)` 循环；全量接收 → 内联
   `write_complete`（自 `on_write` 提取、与异步 CQE 路径共享）；
   EAGAIN/硬错误/TLS/管道深度>16 → 异步回落（深度界限：管道请求经
   finish_response 同步嵌套重馈）。
3. **流式块增大**（`FILE_READ_CAP` 256 KiB）：FileSess 独占块缓冲
   （客户端头缓冲保持 8192 不动）；1 MiB 体 ~256 → ~8-9 波。
4. **同步上游请求写**（`proxy_send_request`）：小请求缓冲内联写入
   已连接上游套接字；全量接收 → 直接挂响应读；connect 完成与池复用
   两路径均覆盖。D：4 → 3 波。（内联 `connect()` 曾评估并否决：本
   内核环回非阻塞 connect 500/500 均 EINPROGRESS。）

测试：2 个新回归测试（同步路径边界 64KiB/64KiB+1、小文件 Range
偏移）；workspace 661→663。

### 结果（ROUNDS=5 验证运行；明细见基准报告会话 22 节）

| 场景 | 比值 | 会话起始基线 |
|---|---:|---:|
| A 静态小文件无 keep-alive | **102.2%** | 91.1% |
| B 静态小文件 keep-alive | **89.9%** | 65.4% |
| C 静态大文件 1MB | **101.3%** | 88.2% |
| D 代理小文件 keep-alive | **94.0%** | 96.8%（单轮，噪声大） |
| E concat（仅被测侧） | 15.0k RPS | — |
| F sub_filter | **99.1%** | 80.9% |
| G 静态大文件 sendfile | **98.2%** | 97.0% |

补充：B 独立交替 ×5 → 中位 89.6%（真实值，非 bench 伪影）；B 负载
下每请求 CPU：nginx 7.5µs vs 我方 12.6µs（+68%，双侧均未饱和——
突发排队放大）；-c 1 B 时延持平（0.267 vs 0.269ms）；ab 仅占单核
~10%（非限制项）。

### 评估

六场景中四个处于 ≥99% 线或线上（A/C 超出；F/G 噪声带内贴线）。
B（~90%）与 D（~94%）低于线——根因为每请求 CPU 开销，目标已识别
（系统调用合并、头部序列化去分配、解析常数、代理机械）；记入开放
问题（含新发现的超时 SQE 累积——每请求 `Timeout` SQE 从不取消，
挂起内核定时器随速率 × 窗口增长），并排入优先后续会话。

### 可视化压测组件（`example/bench`）

同分支应用户要求追加：自包含压测仪表盘——浏览器内调参（场景 /
`-c` / `-n` / 轮数 / 预热 / 钉核）、实时过程面板、渐进渲染的
canvas 图表（RPS + 时延分组柱状、对照 99% 目标的比值徽章、悬停
tooltip、含逐轮样本的明细表），结果持久化 `run/results.json`。
架构沿用演示后端模式：Python 标准库控制面（`serve.py`，
127.0.0.1:18090）编排 ab 对两个被测服务器施压（nginx-test
:18091 / anginx-test :18092 + 代理场景静态 origin :18093）；方法学
对齐 bench-m9.sh（预热/钉核/合理性重试/冷却/中位数 + CV）。端到端
验证（API 流程、运行完成、被测清理）；双语 README + example/README
指引；`run/` 与 `__pycache__` 已 gitignore。

### 高并发崩溃修复 + 压测可中止（用户报告）

用户报告：并发 1000 的压测无法结束（"一直在跑"）。受控复现（被测
stderr 落盘——引擎此前将其丢弃）：c=1000 的 accept 突发在单个派发
pass 推送 ~1000 个重武装 SQE，256 项 SQ 环溢出 → accept 路径 assert
worker panic → master 对非干净退出不重启（有记录的防崩溃循环偏差，
master.rs:49-50）→ 连接 RST → ab 中止（exit 104）→ 引擎 600s×3 重试
循环使运行看似无法结束。修复：`EventLoop::push` 满队自愈（submit +
retry，任何 push 点不再静默丢弃）、`DEFAULT_ENTRIES` 2048、引擎中止
（`POST /api/abort` + 仪表盘按钮；Popen 等待循环立即杀 ab；部分结果
保留；阶段 `aborted`）、被测 stderr 落盘、畸形轮日志附退出码 +
stderr。验证：崩溃负载 20000/20000 完成 0 失败、worker 全存活零
panic；中止 ~1s 生效；workspace 663 → 664（ring 恢复测试新增）。

演示站集成（同分支，用户要求）：仪表盘资产迁至 `example/www/bench/`
（anginx 静态托管 /bench/）；控制面保留独立模式（:18090/bench/）并
额外接受集成形状（`/bench/api/*` 别名至 `/api/*`）；仪表盘 JS 用
相对 API 路径，同一页面两种挂载通用、零注入。
`example/conf/nginx.conf` 代理 `/bench/api/` → :18090/api/（前缀替换，
对照 /v1/ 演示）；deploy.sh 尽力启动控制面；stop.sh 停止控制面（及
残留被测服务器）；演示主页新增第 6 节（可视化压测）；test.sh I 组
断言静态页 + 代理 API（65 → 70 项）；README 更新（集成节、端口表、
断言数）。

## 会话 21 记录（2026-12-29：http_429 类缺口修复——ISSUES 开放区清空）

分支：`fix/issues-roadmap-followup`（本地，**未推送**）——修复
commit 落在会话 20 commit 之上。

按用户确认（"继续修复开放问题，若有新发现问题可直接修复"），修复
台账最后一条开放问题：

- **http_429 类**：`FT_HTTP_429 = 0x400`（nginx 值——anginx 位空间
  空闲）+ `http_429` 解析 token + `proxy_status_retry_ok` 状态臂；
  会话 20 的按类标记已经非 403/404 失败臂覆盖 429（对照 free 状态
  NGX_PEER_FAILED）
- **token 表对照 vendor**（`ngx_http_proxy_next_upstream_masks`）：
  anginx 现与 nginx 一致，唯独 `updating`——有意不接纳：其服务
  proxy_cache stale 路径（cache_use_stale & FT_UPDATING），无 cache
  模块时为空转（常量处注记）
- 测试：directive-group 测试扩展（http_429 累积）；集成测试
  `proxy_status_retry_429_counts_toward_max_fails`（429 重试 →
  下一请求剔除窗口跳过 A；无状态臂时客户端收到上游 429）

文档同 commit 双语同步：ISSUES.md/.zh（开放→已修复；开放区现
空）、ROADMAP.md/.zh（backlog intro）、本文件（会话 21 记录 +
状态 bullet）。user-guide 无需改动（§8 指令组行仍准确）。

验证：workspace **661 测试**全过（660→661：一项新集成测试），
clippy --all-targets 零警告，cargo fmt 通过，注释语言自查 0/0。

## 会话 20 记录（2026-12-29：上游健康计数——按类状态标记、无条件失败计数、条件化送达复位、Complete 路径死代码修复）

分支：`fix/issues-roadmap-followup`（本地，**未推送**）——修复
commit 落在会话 19 commit 之上。

按用户确认（"继续处理新开放问题"），对 nginx free 状态机做完整
vendor 核对后修复会话 19 入账的开放问题（5xx 健康计数）：

- **vendor 核对**（`ngx_http_upstream.c` +
  `ngx_http_upstream_round_robin.c`）：`peer.free` 恰有两个调用点
  ——`next()`（重试路径：403/404 → NGX_PEER_NEXT → else 分支，其余
  所有类 → NGX_PEER_FAILED → fails++）与 `finalize_request`（送达
  路径：state 0 → else 分支——送达永加计，复位仅当
  `accessed < checked`，即失败窗口过期后再选择）。`next()` 的
  free(FAILED) 先于预算/标志检查执行，且所有连接失败调用点
  **无条件**调用它——连接级失败无重试 follow 时也计数。头完整后
  的体段截断 → copy loop finalize(502) 分支——不重试、不计（anginx
  的 status-is-none 门已挡其重试）；流中失败 → 不计（anginx 未
  标记 ✓）
- **状态码类重试按类标记**（两条重试路径）：5xx →
  `proxy_mark_failure`（fails++），403/404 → `proxy_mark_success`
  （不计——对照 free 状态）
- **连接级失败无条件计数**：七个失败站点（connect 超时/失败、send
  超时/错误、read 超时/错误、premature close、invalid header）现于
  重试门**前**标记（对照 next() 的 free-before-checks 序）；
  premature close 块改自含（finalize 502——eof 不再落穿
  INVALID_HEADER 重试，对照 next(FT_ERROR)）
- **送达复位条件化**（`proxy_mark_success`）：fails 清零仅于窗口
  过期后再选择（重探测）时生效；窗口内成功（因 fails < max_fails
  可选）保持累计 fails——以复位时失败龄近似 nginx 的
  `accessed < checked`（顺序流等价；余留：nginx 于选择时刷新
  `checked`——并发探测排他性）
- **BadGateway 站点**：仅 `!hdr_done`（头解析失败——对照
  next(INVALID_HEADER)）时标记；体段截断保持不计（copy loop
  finalize 语义）
- **Complete 路径死代码发现 + 修复**：缓冲路径的状态重试检查从未
  触发——`proxy_parse` 将状态行 take 进 Complete 产品（match 臂处
  `sess.status` 为 None），状态类重试端到端失效（会话 17/18 分析
  曾以为 Complete 路径检查存活；会话 19 的流式路径修复生效因为
  NeedMore 不 take 状态）。由新测试暴露（客户端收到上游 502/404
  而非重试）；检查改读 `pc.status`
- **新开放问题入账**：`proxy_next_upstream` 缺 http_429 类（nginx
  FT_HTTP_429 = 0x400 + 表条目；anginx 止于 404）——修复量小但扩大
  指令面，待用户决策

回归测试（4）：`proxy_status_retry_5xx_counts_toward_max_fails`
（5xx 重试 → 下一请求剔除窗口跳过 A）、
`proxy_status_retry_403_404_not_counted`（404 重试不剔除 A——轮询
再次到达）、`proxy_mark_success_conditional_reset`（窗口内成功保持
fails；过期后成功清零）、`proxy_connect_failure_counts_with_retry_off`
（`proxy_next_upstream off`——connect 失败仍计数；第三请求跳过死
服务器）。负向已验证：两个集成测试确认修复前失败（死代码直通上游
状态）；reset/off 测试确认对修复前标记行为失败。

文档同 commit 双语同步：ISSUES.md/.zh（健康计数开放→已修复；死
代码修复行；http_429 开放行）、ROADMAP.md/.zh（backlog intro）、
本文件（会话 20 记录 + 状态 bullet）。user-guide §8 无需改动
（健康标记行"对照 nginx"现严格成立）。

验证：workspace **660 测试**全过（656→660：四项新回归测试），
clippy --all-targets 零警告，cargo fmt 通过，注释语言自查 0/0。

## 会话 19 记录（2026-12-29：四项整理问题修复——流式状态重试、bump 门控、args 偏差、user-guide §8）

分支：`fix/issues-roadmap-followup`（本地，**未推送**）——修复
commit 落在会话 18 文档整理 commit 之上（按 commit 卫生纪律，
本改动合为一个 commit）。

按用户确认（"修复所有问题。问题2保留透传记录偏差。"）修复会话
18 整理出的全部四项问题：

- **流式路径状态码类重试**（问题 1）：重试决策现在在响应开始
  流式转发处（`NeedMore`/eligible 分支——体达客户端前）同样
  执行，对照 nginx 头解析完成时的决策
  （`ngx_http_upstream_process_header`：status ≥ 300 →
  `test_next` → `next`，体转发前）。此前仅缓冲 `Complete` 路径
  决策；流式 ≥300 响应（头/体分次到达——常见情形）直接送客户
  端。回归测试 `proxy_streamed_status_retry`：组 [A：16KB 体
  502（> READ_BUF_CAP 8192 → 确定性流式）、B：小 200] +
  `http_502` 类 → 客户端得 B 的 200；已验证禁用修复后该测试
  失败（确走流式路径，非虚过）
- **cached 重试 bump 门控于单服务器组**（问题 3）：vendor 复核
  ——`ngx_http_upstream_next` 仅在 `cached && FT_ERROR` 时
  `u->peer.tries++`；round-robin free 分支对单服务器组清零
  `pc->tries`（bump = 陈旧重连许可），多服务器组靠 tried 掩码
  （每对等每请求至多一次）。bump 现在额外要求 `peer_tries ==
  1`（新增 `proxy_cached_bump` helper——预算检查与重试结转两处
  共用）：多服务器预算保持 N（轮询 ≈ tried 掩码——N 次尝试 N
  个不同服务器），不再 N+1（多出一轮回绕已试对等）。会话 17
  测试断言全部保留；新增回归测试
  `proxy_retry_cached_bump_multi_server_never`
- **proxy_pass 变量 args 透传**（问题 2）：按用户决策保留并记录
  为有意偏差——nginx 变量分支
  （`ngx_http_proxy_create_request`：求值 URI 原样使用、原始
  args 无条件丢弃）vs anginx 透传。成文于 `proxy.rs`
  build_proxy_request 注释 + `proxy_pass_variable_uri_args_passthrough`
  测试注释 + user-guide §8 新行（中英）。无行为变化
- **user-guide §8 priority_limit 行**（问题 4）：删除错误的"无
  priority_limit 限速" / "no priority_limit throttling" 表述
  （中英）——该行改为：priority_limit 已实现（§7）；PRIORITY
  偏差重述为输出帧队列排序余留（nginx 另按 rank/rel_weight
  排序输出帧队列——ngx_http_v2.h queue_frame；anginx 串行 h2
  仅等待队列排序；两侧均无字节级带宽分配）
- **流式部分写会话丢失修复**（套件验证时发现——
  `proxy_streamed_large_response` 在当前宿主机负载下 ~50% 易感；
  带/不带本分支改动各 10 跑 A/B——两边均 ~5/10，先于本分支存在；
  会话 17 注记曾记录单次发生）：流式回传写 CQE 处理器的部分写
  分支重提交剩余字节时**未恢复已 take 的 `ProxySession`**——会话
  被 drop，上游 fd 流中被关，下一次写 CQE 在会话 expect 处 panic
  （worker 线程死亡 → 客户端见 EOF）。一行修复（重提交前恢复
  `conn.proxy`——对照 ngx_writev_chain 拷贝循环跨短写保持上游
  状态）；回归测试 `proxy_stream_write_partial_keeps_session`
  （修复前失败、修复后通过）；易感测试随后 8/8 全绿。
- **新开放问题入账**（问题 1 vendor 核对时发现）：nginx 对除
  403/404 外的所有状态码类以 `NGX_PEER_FAILED` 释放对等（→
  round-robin `fails++`——5xx 计入 `max_fails`），anginx 状态类
  重试路径对所有状态码类均 mark success（fails 清零）。暂缓
  （ISSUES.zh.md 未修复）：完整保真需两条重试路径按类健康标记
  + 审查送达路径计数对照 nginx finalize/keepalive 释放语义；仅
  多服务器 + 状态码标志 + `max_fails` 配置下可观测

文档同 commit 双语同步：ISSUES.md/.zh（四项整理问题已修复 +
部分写修复入账；新增一开放行）、ROADMAP.md/.zh（backlog intro
刷新）、本文件（会话 19 记录 + 状态 bullet）、user-guide.md/.zh
（§8 修正 + 新增 proxy_pass URI 行）。

验证：workspace **656 测试**全过（653→656：三项新回归测试），
clippy --all-targets 零警告，cargo fmt 通过，注释语言自查 0/0。

## 会话 18 记录（2026-12-29：ROADMAP/ISSUES 整理——开放问题与后续任务）

分支状态（本地，**未推送**）：`fix/issues-roadmap-followup`
（基于 main）——文档整理 commit 落于此；**代码修复待用户确认**
（完成后补记）。

按用户要求分析 ROADMAP 与 ISSUES 两份文档，将当前开放问题与后续
任务整理进对应文档（双语）。发现与改动：

- **会话 17 的三项代理保真项仍开放**（流式路径上的状态码类重试；
  proxy_pass 变量 args 透传；多服务器 tried 掩码 N+1）——不变，
  仍属多服务器范畴 / 待语义决策
- **新开放问题（文档准确性）**：user-guide §8 偏差表（中英）称
  "无 priority_limit 限速 / no priority_limit throttling"，但
  priority_limit DoS 限速**已实现**——§7 正文、代码
  （`priority_budget` 初始化/递减/补充对照 ngx_http_v2.c:250/1990/3099）
  与测试 `priority_limit_dos_throttle` 均证实。已记入问题台账
  （开放）；user-guide 不在本次两份指定文档内，修复待确认排队
- **对照 vendor 澄清 ROADMAP h2 PRIORITY 矛盾**：任务池 P2 #15 标
  "bandwidth allocation + priority_limit"已落地，远期 backlog 又称
  "优先级树带宽分配余留"。vendor 核对（ngx_http_v2.h
  `ngx_http_v2_queue_frame` + ngx_http_v2_filter_module.c
  `ngx_http_v2_waiting_queue`）：nginx 对输出帧队列与等待队列均按
  rank/rel_weight 排序（无字节级带宽分配——rel_weight 仅键控队列
  顺序）。anginx 实现 priority_limit + 串行等待队列权重排序；并发
  帧权重调度未复刻（串行 h2 代理，§8 h2×代理偏差）。ROADMAP
  backlog 条目已改写；记入问题台账（已修复）
- **CI remote 解锁**：ROADMAP 外部依赖项更新——git remote 经 SSH
  配置、`.github/workflows/ci.yml` 在位、PR #1–#4 已合并；剩余
  步骤 = 确认 Actions 启用 + ci.yml 在 PR/push 运行（原"待配置
  git remote"）

后续任务已整合进 ROADMAP backlog（开放问题 → 问题台账；`${name}`
字母命名变量余留；CI remote 验证；wrk 受限；HTTP/3 / 动态模块 /
kqueue 延后）。**本会话未改代码**——修复以用户确认为门槛。

## 会话 17 记录（2026-12-29：example demo 检视——部署路径、proxy 变量 URI 尾部、重试 bump 类门控）

分支状态（本地，**未推送**——待用户确认）：
`fix/example-demo-issues`（基于 main）——按新 commit 卫生纪律，
本会话全部工作合为**一个 commit**。

端到端运行 example demo（`deploy.sh` → `test.sh` → `stop.sh`），
并对照 vendor nginx-1.27.4（`scripts/fetch-nginx.sh`）检视运行
日志；发现三处问题，全部修复并带回归覆盖：

1. **deploy.sh 相对路径**——脚本 `cd` 到仓库根目录，但证书生成
   （`openssl req -keyout certs/…`）与演示大文件生成
   （`> www/downloads/large.bin`）使用相对该 CWD 的路径 → 解析
   到 `example/` 之外（该处目录不存在）→ openssl 失败且 `set -e`
   静默中止（stderr 被 `2>/dev/null` 吞掉）。修复：改为 `$HERE`
   基准路径 + 显式失败提示。
2. **proxy_pass 变量 URI 泄漏 location 尾部**——模板
   `…?u=$uri&tag=demo` + location `/var-uri/` 产生 `tag=demox`：
   anginx 在模板含变量时仍把 location 尾部追加到求值后的
   proxy_pass URI 之后。vendor 对照（`ngx_http_proxy_create_request`，
   ngx_http_proxy_module.c）：变量分支（`plcf->proxy_lengths &&
   ctx->vars.uri.len`）**原样**拷贝求值后 URI——无尾部、无原始
   args；仅无变量分支追加尾部 + args。修复：尾部追加按"模板无
   变量"门控；demo 断言收紧为 `tag=demo"`（精确终结）。
3. **upstream 重试 cached bump 类门控**——单服务器组 `/slow/x`
   读超时使后端收到**两次**请求（error.log `upstream retry:
   attempt 2`）：keepalive 池复用 bump（`peer_tries + reused`）
   应用于所有重试类。vendor 对照（`ngx_http_upstream_next`）：
   bump 为 `if (u->peer.cached && ft_type ==
   NGX_HTTP_UPSTREAM_FT_ERROR) u->peer.tries++`——**仅 error 类**
   （stale-keepalive 静默重连）；单服务器 free 分支置零 `tries`
   且 timeout/status 类无 bump → 不重试（一次尝试后 504）。
   修复：失败类别贯穿预算检查 + 重试 carry-over；bump 按
   FT_ERROR 门控。demo 套件 +1 断言（读超时后后端请求数 = 1）。

验证：两处服务端行为修复前均经插桩构建复现并定位根因；workspace
651 → **653 测试全过**（+2 回归：集成
`proxy_pass_variable_uri_location_tail_not_appended`、单元
`proxy_retry_cached_bump_error_class_only`）；demo 套件 64 →
**65 断言全过**；clippy --all-targets 零警告；cargo fmt 通过。

发现但**未修复**的事项（多服务器范畴，单服务器 demo 不可见）：

- 状态码类重试决策仅存在于缓冲 `Complete` 路径——开始流式转发
  的响应（头/体分次到达——常见情形）跳过该决策；nginx 在头解析
  完成时（`process_header` → `test_next`）、体转发前决策
- 变量模板无 `?` 时：anginx 透传原始 args（既有测试
  `proxy_pass_variable_uri_args_passthrough` 编码了该行为）；
  nginx 变量分支无条件丢弃原始 args
- 多服务器 cached-error 情形：anginx 预算允许 N+1 次尝试，nginx
  为 N 次（round-robin tried 掩码使每服务器每请求至多尝试一次；
  anginx 重试选择无 tried 掩码）

以上六项发现（三修复、三未修复）为新问题台账
[`docs/ISSUES.zh.md`](ISSUES.zh.md) 的首批条目。

**开发纪律成文**（用户指示，本会话）：已发现问题（修改与未修改）
必须记录到专门台账 `docs/ISSUES.zh.md`（新建、双语）；commit 卫生
形式化——完成改动后审视 commit 日志、合并/压缩冗余 commit（最好
每个改动集 1 个），提交信息准确精简。载于 CLAUDE.md 规则 1 + 规则
3 及 `docs/development.zh.md`/`.md`；本分支为其首次应用（三个修复
commit + 文档合并为 1 个）。

## 会话 16 记录（2026-12-28：分支纪律、example 初次部署 SIGSEGV 根因与修复）

分支状态（均仅本地，**未推送**——待用户确认）：`docs/branch-discipline`
（9ff7bb6，自 main 开出）承载分支纪律成文；
`fix/example-first-deploy-smoke`（自 main 开出）承载两项 bug 修复 +
本记录。

1. **分支纪律成文**（用户定，`docs/branch-discipline`）：新特性 /
   bug 修复必须新建命名准确的分支（`feat/`、`fix/`、`refactor/`、
   `docs/`、`review/<主题>`）；`main` 受 ruleset 保护——一切改动
   （含文档）经 PR 合入，直推拒绝，管理员/创建者可 bypass 合并。
   CLAUDE.md 第 1 条 + `docs/development.md`/`.zh.md` 同 commit 同步
2. **GitHub 基础设施**（会话工作，无仓库改动）：接入 remote
   `origin`（github.com:huism/anginx）；main 已推送
   （f3f1058..23cd235）且 CI 全绿（此前 ::1 序 502 的 Test 失败已由
   793e479 修复）；PR #1（评审分支，15 commit 合并为 3）创建并
   squash 合入为 6796d6c；ruleset 勘察——平台层面不存在"自批自己的
   PR"开关（官方文档确认），管理员 bypass actor 已覆盖单人工作流；
   必需审批数按用户决定恢复为 1
3. **example 初次部署测试失败——根因定位并修复**（用户报告：并发
   50x/30x → 000、USR1 日志重开失败）：
   - colima VM 内间歇复现（完整套件约 1/5 命中率）；抓到 core dump：
     **worker SIGSEGV（status 0xb）死于 glibc `unlink_chunk`**——堆
     损坏，由后续 `Slab::insert` 的 malloc 触发；master 记录
     "not respawning"（信号死亡不重生），留下活着但 accept 积压
     满的 master → 三个测试失败项同一根因
   - **根因**：`register_proxy_read` 在上游 fd 上武装 Read SQE、目标
     缓冲为客户端 conn 的 `read_buf`；proxy_read_timeout 拆除路径
     （`close_fd` 仅 close）后武装 read 仍存活于内核（io_uring 持有
     socket 文件引用）——slow 后端 ~3s 后响应时，内核把响应数据
     拷贝进**已释放**的 `read_buf` → 堆损坏。既有
     `proxy_read_timeout_504` 单元测试每次运行都在踩此 UAF（静默）
   - **修复**（80b60bf）：`ProxySession::close_fd` close 前先
     `shutdown(SHUT_RDWR)`——武装 read 立即被唤醒（以 EOF 完成，
     无延迟拷贝），与 keepalive-idle 路径既有 shutdown-first 模式
     一致；nginx epoll 模型无对应问题（偏差已在代码注释注明）
   - **回归测试**：`proxy_session_close_fd_wakes_armed_read`
     （socketpair + 真实 io_uring 武装 read + 心跳限时等待；未修复
     RED 3.07s 超时，修复后 GREEN）；修复后 e2e：**10/10 轮
     deploy+test 全 64/64**（修复前命中率 ~1/5 失败）
4. **daemon 模式 bind 失败改为前台可见**（b43ad5e）：listen bind
     原先在 `master::run` 内部（daemonize 双 fork 之后）——端口冲突
     时原始进程按 daemon 语义以 0 退出、daemon 子进程静默死亡
     （error.log 仅一条 starting），deploy.sh 就绪检查还会穿透同
     端口旧实例产生假绿。现 bind（含 USR2 NGINX-env fd 继承）提取
     为 `master::init_listeners`，在 **daemonize 之前**调用——对照
     ngx_init_cycle → ngx_daemon 顺序；失败经 ngx_error 记日志并
     非零退出 + stderr 消息。`MasterParams` 改传预绑定 `listeners`
     （`listen_addrs` 字段移除；MasterState 从 listeners 派生 reload
     重绑地址列表）
   - **回归测试**：`daemon_bind_conflict_is_visible`（e2e；未修复
     RED——原始进程以 0 退出）
5. **验证**：workspace **651/651**（含两项新回归测试）；clippy
   `-D warnings` 零警告；fmt 通过；example 全新部署 + 冒烟 64/64；
   复现过程中完整走过 `cargo clean` + 全量重build 周期
6. **待办 / 下一步**：`docs/branch-discipline` 与
   `fix/example-first-deploy-smoke` 的推送/PR 决策待用户；外部依赖
   项仅剩 wrk 基准（CI remote 化本会话已完成）

## 会话 15 记录（2026-12-28：示例刷新、评审修复、注释全量英文化）

分支状态：`main` 承载示例刷新（a9d8569 词法修复 + 23cd235 示例
更新）；分支 `review/h2-failover-fd-double-close`（自 main 开出）
承载评审修复与注释英文化——由 15 个细粒度 commit 合并为
**3 个 commit**（fix / refactor / docs）并**已推送 origin**；
合并回 `main` 待用户决定。

1. **示例站刷新**（main）：词法引号规则对齐 nginx
   `ngx_conf_read_token`（a9d8569）；随后 `example/` 更新至当前
   功能特性集——upstream 健康标记/调度算法、max_ranges、
   sub_filter、concat、重试策略、keepalive 池统计、TLS-h2 代理
   演示；`example/test.sh` 冒烟套件扩展（23cd235）
2. **h2 失败切换 diff 代码评审**（`/rust-code-review`，合并为
   fix commit 0e61800）：
   - **P2 已修**：h2 DNS 地址级失败切换双重关闭上游
     fd——`ProxySession::close_fd()` 改为 close + 复位 -1（幂等），
     Drop 经其路由；回归测试
     `proxy_session_close_fd_idempotent_no_double_close` /
     `proxy_session_drop_closes_fd_once`
   - **P3 已修**：DNS 失败切换尊重 `proxy_next_upstream` 策略门禁
     （`h2_failover_error_allowed`）；三处上游 socket
     创建统一 `make_upstream_socket`——fcntl 失败不再遗留阻塞
     fd；`ci.sh` fmt 并行失败诊断可达；
     user-guide h2 失败切换策略条款双语同步
3. **注释语言清理**（合并为 refactor commit cd66ade）：仓库内
   全部代码注释译成英文——`crates/`
   （五个 crate）、`scripts/`、`example/`（shell/python/conf）
   共 ~2450 行，逐行核对必要性与准确性；字符串 / 日志文案 /
   断言消息刻意保持中文（范围划分）。每 crate 译后验证
   测试 + clippy + fmt；最终 workspace 测试 649/649、clippy
   `-D warnings` 零警告、fmt 通过、示例部署 + 冒烟 64/64
4. **规则更新**：`CLAUDE.md` 第 6 条示例改英文 `cf.` 形式；第 7
   条由"仅 rustdoc"扩展为**全部代码注释英文**（自查 grep 同步
   放宽）；`docs/development.md` / `.zh.md` 同 commit 双语同步
5. **待办 / 下一步**：评审分支已推送 origin（合并回 `main` 待
   用户决定）；外部依赖项不变（CI remote 化、wrk 基准）

## 会话 14 记录（2026-12-28：候选任务池全部完成）

**指令**：按顺序开发 ROADMAP 候选任务池全部任务。P0/P1/P2/P3
共 18 项，逐项独立 commit：

- **P0 #1–#6**（本会话前段窗口）：getopt 合并短选项、状态行流式
  解析、chunked trailer 对齐、keepalive_timeout 0 强制、autoindex
  格式、目录 301 URI 转义、max_ranges、resolver + UDP DNS 客户端、
  error_log 多路 + default_server、EMFILE accept 退避、基准方法学
  （多轮中位 + 调度对冲）
- **P1 #7–#11**：proxy_next_upstream 组 + upstream 健康标记
  （单服务器组永不计数——vendor 保真）；调度算法组
  least_conn/ip_hash/hash/random；log_format 自定义访问日志
  （escape=json 保真）；TLS 完善（SNI server 偏好、正则
  server_name、最长后缀通配）；listen reuseport（SO_REUSEPORT）；
  附赠：-t 语义校验
- **P2 #12** 变量层：variables 模块（已知变量子集 + ${name}/$$
  形态 + 配置期校验）接入 proxy_pass URI 展开（模板含 ? 丢弃原始查询——文档语义）；sub_filter 保持字面量（vendor 证实无
  变量支持）
- **P2 #13** gzip 完成：流式文件压缩（常量内存增量 deflate 经
  文件读循环；CL 清除 → chunked 框架 + gzip 尾注；206 不压缩——
  vendor 状态集 {200,403,404}）；gzip_types vendor 语义（`*` 哨兵、
  大小写不敏感精确匹配、每级 text/html 重预置、duplicate 跳过）
- **P2 #14** h2 proxy 完成：TLS-h2 代理（Arc<Mutex<
  ServerConnection>> 共享 rustls 会话，单写者纪律下流任务侧加密
  ——取代 501）；上游 keepalive 池复用；异步主机名解析（DnsJob +
  h2_dns_waiters + 缓存）
- **P2 #15** h2 priority_limit DoS 限速（PRIORITY 帧预算 + 流创建
  回补 + 耗尽 GOAWAY ENHANCE_YOUR_CALM——vendor 1.27 无字节级
  带宽分配，排序键即全语义）
- **P2 #16** sendfile/splice 零拷贝：sendfile on|off 指令（nginx
  缺省 off）门禁 io_uring splice 路径（文件 → 管道 → 客户端；
  fd 位置形态——指针 off_in 在 6.8 系内核返回 0，已记录 + 回归
  探针）；实测回环 1.4MB 文件约 4x 吞吐（1200 → 4940 req/s）
- **P3 #17** 安装与打包：install.sh（nginx prefix 布局 + systemd
  单元 + 卸载）、最小 deb（dpkg-deb）/rpm（rpmbuild，缺失跳过）
  脚本——VM 内全部验证
- **P3 #18** master.rs 覆盖率强化：fork/收割故障注入（干净/脏退出、
  USR2 新二进制回滚）、exec_new_binary 失败路径、broadcast 死 pid
  容忍——master.rs 83.61% 区域覆盖；fork 测试互斥锁（waitpid(-1)
  跨测试干扰）

**验证**：scripts/ci.sh 五步全过；639 测试；双语文档随 commit 同步
（user-guide 指令行、偏差表、安装小节；conf/nginx.conf 陈旧注释
修正）。

## 会话 13 记录（2026-12-28：文档中英双版，英文默认）

- **任务**（用户要求）：所有文档准备中英文两版，对应链接正确，
  **默认使用英文文档**；以非多 agent 方式执行
- **结构**：英文占规范路径（README.md、docs/*.md、
  docs/benchmarks/m9-report.md、docs/research/nginx-http-parsing.md、
  example/README.md）；中文更名 `<name>.zh.md` 同级并存（git mv
  保留历史）
- **链接纪律**：文首语言横幅双向互链；英文文档只链英文同级；中文
  文档内部链接改写为 `.zh.md` 目标；脚本核验 **67 条 markdown
  链接全部可解析**
- **覆盖**：README / CLAUDE / ROADMAP / PROGRESS（750 行会话日志
  全量翻译）/ architecture / development / examples / modules /
  user-guide / m9-report / nginx-http-parsing / example README 全部
  双语化
- CLAUDE.local.md 与 docs/development-local.md 维持本地不入库
  （按设计不设双语版）
- 同会话后续（用户指示）：**CLAUDE.md 仅中文版**（英文版删除、
  去横幅）；新增 **CONTRIBUTING.md + CONTRIBUTING.zh.md**（贡献者
  文档）与 **LICENSE**（MIT），双 README 挂链；修复双批改写遗留
  bug（zh 文档内部链接曾静默指向英文目标——29 条链接重写，方向
  审计通过）

## 会话 12 记录（2026-12-28，`docs` 分支：程序统一命名 anginx）

- **改名**（用户要求）：cargo build 编译产物统一命名为 **`anginx`**
  ——沿革 `ioring-nginx` → `iouring-nginx` → `anginx`；仓库目录名
  与内部 crate 名（`ngx-*`）不变
- **同步范围**：
  - `[[bin]] name = "anginx"`（CARGO_BIN_EXE_anginx 同步）；
    各 crate description 前缀
  - 用户可见字符串：版本横幅 `anginx version: anginx/x.y.z`、
    消息前缀 `anginx:`（配置测试/启动 notice）、`-h` usage 行、
    **Server 头 `anginx/x.y.z`**（response.rs + 内置错误页签名 +
    测试断言）
  - 脚本/演示站：deploy/stop/test/bench-m9、example/www 页面
    文案、example/conf 与 conf 注释、backend/api.py 文档串
  - 文档：README/CLAUDE.md/user-guide/examples/m9-report 全量
    更名；PROGRESS 历史记录保留旧名（沿革可考）
- **验证**：ci.sh 五步全过；demo 站文案断言随更名同步
  （test.sh expect 项）

## 会话 11 记录（2026-12-28，`docs` 分支：rustdoc 全量英文化）

- **任务**（用户要求）：分析整理整个项目、优化文档——rustdoc
  文档内容必须**英文**且**包含示例**、必须完整；所有修改在
  **`docs` 分支**进行
- **范围与产出**（每 crate 一批 commit，公共 API 文档英文 +
  可运行 doctest；私有实现注释保留中文；nginx 对照以
  "Mirrors nginx ..." 保留）：
  - ngx-core（9788249）：lib/buf/log/slab，21 doctest
  - ngx-conf（75b4212）：lib/lexer/parser（Token Display 补齐），
    8 doctest
  - ngx-event（416a8cd）：lib/ring/listener/timer/signal/echo，
    15 doctest
  - ngx-http 六批（3eccef5 / 2313921 / 15f4166 / 743750a /
    e8f04a3 / 5615f43 / b371e82）：parse 全家（uri/http_date/
    response/chunked/request_line 等）→ gzip/access_log
    （**修真 bug：$time_local 用 `.` 分隔，nginx 为 `/`——
    `27/Dec/2026`**）→ proxy/static_mod/modules（含
    CompiledRegex::new 公共构造器）→ builtin + h2 层
    （frame/hpack/conn 状态机）→ config.rs 公共面
    （HttpConfig/ServerConfig/LocationConfig/ConfigError/
    parse_http 示例）→ http_server.rs 公共面
    （ServerHandle/HttpServer 构造与 run 等）
  - ngx-main（0343b54）：cli/config/pid/master/main 公共面
    （bin crate 无 lib 目标，示例不适用）
- **doctest 基线**：workspace 41 个可运行 doctest 全过（含
  tokenize→parse→parse_http 全链、HpackDecoder roundtrip、
  H2Conn preface/SETTINGS、CompiledRegex、expand_alias_captures、
  read_range 等）
- **验证**：`scripts/ci.sh` 五步全过（build/test/clippy
  -D warnings/fmt/release）；ngx-http 307 单测 + 41 doctest；
  全 workspace 480 测试基线不变
- **分支状态**：`docs` 分支领先 main 12 commits；待用户确认后
  合回

## 会话 10 记录（2026-12-28，测试补强 + 压测 + 环境解构）

- **覆盖率驱动补测**（8152e47 / 1b838e8 / 5e51791）：以
  `llvm-cov --json` segments 定位未覆盖区域逐项补测——
  - **fix**：`WritableBuf::clear` 仅归零 written 未清 Vec——
    put_slice 追加语义下复用后写入错位（清 Vec 保容量）
  - ngx-core：buf 转换/视图/Chain 迭代/ReadChain 部分提交；
    log level_name 全臂 + reconfigure 边缘（打开失败保留旧
    writer / Some→None / (None,None) 早退）
  - ngx-http：builtin 单元测试模块（gzip_filter 缓冲直路径 +
    Vary、sub_filter 守卫分支组、access_log 0.9 格式）；config
    location 级 root/index/cmb/keepalive 继承；try_files 字面
    路径 stat + 命名缺失 500 e2e；请求行控制字符/版本畸形；
    头部 SpaceBeforeValue NUL/feed_progress done 后语义；
    content_type 全臂
  - 基线 467 → **480**；覆盖率 91.64% → **92.34%**（余留大头为
    master/main 的 fork/kill/signal 不可注入分支）
- **压测复测 + 场景扩展**（eccd28e / 4b8e81f）：bench-m9 增
  E concat（仅被测侧——vendor 快照无 concat 模块源）/ F sub_filter
  （两侧对比——快照默认 HTTP_SUB=NO 需 --with-http_sub_module
  重编）；当日 3 次完整运行 + bisect 核查：
  - **B 场景 86.1%→~53% 排查**：会话 8 起点与 HEAD 双二进制
    对照（old ≈ new，单轮可达 189k）——**无热路径回归**，
    差异为宿主机调度方差（ab 单线程 + 共享 4 vCPU，
    run 间摆动 ±50%）
  - F sub_filter 三次运行稳定 **~97%**；E concat 28.5k RPS
    与静态小文件同档（物化合并开销不显著）
  - 排障记录：共享 CARGO_TARGET_DIR 的 worktree 构建会污染
    主 target 缓存（旧二进制被 cargo 指纹判定 fresh 不重编）
    ——对照构建须独立 target 目录或事后 clean 重建
- **环境解构**（1ab2cb1，用户决策）：项目所有脚本/测试/压测
  改为 **Linux 直接运行**（cargo 原生）；本地宿主机辅助
  （本地包装脚本/详解文档）**不入 git**——脚本 git rm --cached
  + gitignore（本地保留）；ci.sh 去包装直跑 cargo；example
  deploy/stop/test 去本地 ssh 包装层（deploy 修复 stop.sh TERM 异步
  的 bind 竞态：后端就绪等待 + 冒烟重试）；全链文档措辞同步。
  后续追加（用户要求）：CLAUDE.md 增"平台能力判定"节——Linux
  原生一切直跑、无 VM 概念干扰；非 Linux 查 CLAUDE.local.md
  （可能不存在，不臆造）；全库文档 VM 字样中性化（历史记录
  改述为 Linux 环境/验证）。**验证**：Linux 内原生 ci.sh 五步全过 +
  deploy → test 53/53 → stop 全链路

## 会话 9 记录（2026-12-28，长期 backlog 第三批·收官）

- **h2 PRIORITY 优先级树**（a9c7e74）：`StreamPriority` 扩展
  （rank/rel_weight）+ `stream_priority(id)`——依赖链上溯（环保护
  64 层 + 未知 dep → ROOT 兜底，对照 ngx_http_v2 set_dependency
  4799/4806）；rel = 自根向下 `(parent.rel/256)*weight` 逐层折减；
  串行队列排序升级（rank 升序 + 同 rank rel_weight 降序——对照
  waiting_queue 序）；测试 x2（链式 rank/rel、环依赖）
- **alias 多字符/花括号捕获变量**（fb4e03a）：`expand_alias_captures`
  升级——连续数字（`$12` → 变量 12 而非 `$1`+"2"）、`${N}`/`${NN}`
  花括号形式、`${name}` 字母名保留字面（变量解析层未建）、越界/`$0`
  → 空；测试 x1
- **DNS TTL 缓存 + 多地址轮询**（7cd5df4）：`DnsCache`（30s TTL 固
  定——对照 resolver valid= 语义；轮询 rr + 过期逐出 + 空结果忽略）；
  解析器收集全部地址（对照 getaddrinfo 全量）；缓存命中直连 +
  `peer_tries = max(naddrs)`（地址级失败切换预算——对照 round_robin
  naddrs）；drain 入缓存即选；偏差：通知延迟 ≤100ms（心跳轮询）、
  h2 流任务仍同步首地址；测试 x2（轮询+TTL、主机名缓存切换）
- **sub_filter**（e33b2d8 + 3affec3 文档）：指令组
  sub_filter/sub_filter_types/sub_filter_once（三级继承
  SubFilterOverride + effective 合并，缺省 text/html/once on）；
  SubFilterModule 过滤器（注册序先于 gzip）：Content-Type 媒体段
  匹配（`*` 全类型）、声明序逐对替换、流式文件物化 + CL 重算、
  HEAD 不替换（header_only）；测试 x2 + 装配测试更新；偏差：
  物化同步读、无变量替换（user-guide §8）
- **concat**（32b862d + fee95d6 文档）：指令组 concat/concat_files/
  concat_unique/concat_delimiter（仅 location 级——偏差）；
  ConcatModule CONTENT 处理器（注册序 proxy → concat → static）：
  root 相对拼接（前导 `/` 剥离——Path::join 绝对路径坑）、unique
  去重、delimiter 间隔、缺失 404、CT 首文件/LM 最新；测试 x2 +
  装配测试更新；偏差：物化合并、无 ETag（user-guide §8）
- **远期 backlog 评估收官**（20227ee）：结构化模块配置——维持
  "类型化字段 + module_kv" 双层（modules.md §4.1：Any 槽/GAT 方案
  分析）；动态模块加载——不做（Rust 无稳定 ABI；ModuleRegistry
  运行期组装已等价）；kqueue——不做（io_uring 深度耦合，重构级）；
  HTTP/3 quiche——延后（UDP 传输 + QUIC TLS + QPACK/h3 里程碑级，
  ROADMAP 附推进路径）
- **基线**：463 → 467；本地 CI 五步全过（含 release）；排障记录：
  Vec\<u8\> 无 replace_range（String 方法——splice 替代）；
  `static_mod::` 短路径不可解析（modules 子模块需 `crate::` 全路径）

## 会话 8 记录（2026-12-28，长期 backlog 第二批）

- **upstream 死连接重试**（9b133f5）：`PeerMeta`（attempts/
  peer_tries 预算 + cached 递增——对照 ngx_http_upstream_next
  4413 行）；`proxy_can_retry`/`proxy_retry_next`（响应头未达前
  error/timeout → 组内轮询换对等或同主机重连；POST/LOCK/PATCH
  全发后不重试——对照 FT_NON_IDEMPOTENT）；start_proxy 尾部抽取
  `proxy_begin`（首发/重试共用派发）；e2e x2（陈旧 keepalive
  静默重试、组内失败对等切换）。排障记录：failover 测试首版
  挂死——测试自身 backend 线程未发信号（非服务器缺陷）
- **multipart range**（82fd8e8）：多有效区间 → 206
  multipart/byteranges（字节级对照 ngx_http_range_multipart_
  header/body：boundary 十进制序号 + 每段 Content-Type/
  Content-Range + 收尾边界）；偏差：body 物化（同步 seek/read）
  而非 in-file 分段、max_ranges 指令未实现；测试 x2
- **h2 流级窗口**（856c56a）：连接/流双层流控——发送侧 DATA 受
  min(连接窗, 流窗)；接收侧连接超窗 → GOAWAY、流超窗 →
  RST_STREAM(FLOW_CONTROL_ERROR)（连接继续）；INITIAL_WINDOW_SIZE
  设置生效（新流初值 + 开放流增量调整——对照
  update_stream_window_size）；测试 x2 + 既有用例适配双窗回补
- **h2 PRIORITY scoped 调度**（cc392fb）：PRIORITY 帧解析（对照
  ngx_http_v2_state_priority 字节布局：dependency bit31 =
  exclusive、weight = payload[4] + 1；sid 0/自环/长度校验）；
  H2Shared::take_next_queued 串行队列依赖满足 + 权重大优先
  （环依赖 FIFO 兜底）；偏差：无优先级树带宽分配、无
  priority_limit 限速；测试 x2
- **-g 全局指令**（19d5201）：cli 两形（`-g "v"` / `-g"v"`——
  对照 getopt if (*p)）；`load_with_param`（串先行解析——对照
  ngx_conf_param 前置；指令并入文件树之后——首命中查找 → 同名
  标量文件值生效，对照 nginx 文件后解析胜语义一致）；reload
  沿用（MasterParams/MasterState 携带）；测试 x3
- **error_log reload/USR1 重开**（d91e832）：`log::reconfigure`
  （路径切换 / 级别更新；同路径不重开）；error_log 指令解析
  （path + 可选级别）；启动指令优先于 -e；reload 重应用（worker
  fork 继承）；master USR1 自身 error_log 按路径重开（对照
  ngx_reopen_logs）；偏差：多条指令仅首条生效；测试 x2
- **≥300 状态流式回传**（8ba2f7e）：流式 eligibility 去
  status < 300 门槛（对照 copy 循环不看状态码；
  proxy_intercept_errors 缺省 off——上游错误体透传）；缓冲回退
  保留无体状态/0.9；e2e x1
- **terminate escalation**（c4b976f）：MASTER_SIGNALS 增 SIGALRM
  （signalfd 承载 setitimer(ITIMER_REAL) → ngx_sigalrm 机制）；
  TERM 首次激活 50ms 退避 → SIGALRM 拍 delay *= 2 重发 TERM →
  delay > 1000 SIGKILL 一次性兜底；偏差：无 sigio 计数限额；
  测试 x1
- **基线**：444 → 459；本地 CI 五步全过（含 release）；文档同步
  （ROADMAP M4/M5/M7/M8 注记 + 余留清单、user-guide §5/§8、
  modules 无涉）
- **演示站 example/**（会话 8 追加——用户要求"示例网站/API +
  一键部署 + 功能测试"）：
  - example/deploy.sh 一键部署（环境确保 → release 构建 →
    自签证书/1MiB 大文件 → python3 后端 → -t 检查 → -d 启动 →
    就绪自检）；stop.sh 幂等停止；test.sh **53 项断言全过**
    （A-H：静态缓存/Range+multipart 下载/gzip/路由与 location/
    代理与 upstream 池/超时/限制/h2c+TLS/连接与并发/access_log
    + USR1/HUP）；README 功能地图（特性 → 体验方式 → 预期）
  - 演示发现并修复两处真 bug：**HEAD 响应重复 Content-Length**
    （c05e723——静态路径已推 CL，HEAD 分支再推）；**正则 location
    alias 配置期拒绝与已实现的捕获展开矛盾**（47b4ec8——M9 遗留
    校验未随 bc54219 特性更新）
  - 排障记录：ssh 后台进程须全 fd 脱离（`cd && nohup … &`
    复合命令后台化会令子 shell 持有 ssh 管道挂起——nohup 单独
    后台行 + stdin/out/err 全重定向）；`pkill -f` 自匹配本 shell
    命令行（[x] 括号规避）；macOS bash 3.2 变量名后紧跟多字节
    字符须 `${var}` 括起

## 会话 7 记录（2026-12-28）

- **chunked 响应发送**（提交 5867840，流式三件套收尾）：
  - `ChunkDecoder`（chunked.rs）：Size/Data/Crlf/Done 增量状态机 +
    CRLF 跨 feed 尾攒器（≤2 字节截断——两处排障：CRLF 分割卡死 /
    尾攒超限误判 InvalidDelimiter）；`StreamFraming` 枚举
    {Length/Chunked/UntilClose} 统一流式 proxy 定界
  - proxy 流式回传扩展：上游 chunked → 增量解码重编码客户端
    chunked；UntilClose → EOF 定界 + 客户端 chunked 收尾
  - 测试：proxy_streamed_chunked_upstream、
    proxy_streamed_until_close_large + 解码器单元测试（性质对照
    decode_chunked）；基线 429
- **h2c proxy_pass**（M7 501 偏差修复——独立流任务架构）：
  - **架构**：`Task::H2Stream` 专属 slab 任务承载按流组织的上游
    状态机（对照 ngx_http_v2 stream → ngx_http_upstream 绑定）；
    `H2Shared{busy, active, queue, abort}` 单活跃流 + 排队串行；
    单写者纪律——busy 期 conn 任务帧入 pending_frames 由流任务
    代刷；**SETTINGS 先行通道**（lead_frames：首 feed 帧在流任务
    首写前代刷——RFC 7540 §6.5）
  - **状态机**：Connect → UpstreamWrite → UpstreamRead →
    ClientWrite ping-pong；Complete 单读快路径（小响应一次
    HEADERS+DATA——排障记录：proxy_parse Complete 臂 take status，
    须先于 hdr_done 分支处理）；h2_error_frames / RST_STREAM
    中止（H2Event::StreamReset 新增）/ GOAWAY 语义
  - **偏差**（user-guide §8 记录）：仅 h2c（TLS-h2 proxy → 501，
    rustls writer 属 conn 任务）；每流独立上游连接（无池复用）；
    同步 resolve；DATA 无流级窗口强制；单活跃流（并发请求排队）
  - 排障记录：e2e 空响应根因 = SETTINGS 被 busy 分支延迟到流帧
    之后上线（nghttp2 首帧必须 SETTINGS）——lead_frames 通道 +
    dispatch 延迟 spawn 修复；测试断言 `:status: 200` 应为
    `HTTP/2 200`（curl -i 呈现差异）；双流测试后端需多连接
    （spawn_backend_n——每流独立上游连接）
  - 测试：h2c_proxy_pass、h2c_proxy_queued_streams；
    rst_stream_closes_stream 适配 StreamReset 事件；基线 429 →
    **431** 全过；clippy/fmt 零警告
- **USR2 二进制升级**（M8 偏差修复——对照 ngx_exec_new_binary +
  ngx_add_inherited_sockets）：
  - master USR2 → pid 文件改名 `.oldbin` → fork → 子进程置
    `NGINX=<fd>;` 环境 → exec 自身（完整 argv）；新 master 检测
    NGINX 环境 → 继承 listen fd（不重绑，新旧代共享同一 open
    file description——内核分发 accept）→ 自 fork worker + 重写
    pid 文件
  - 收割：新二进制提前退出 → `.oldbin` 改名回滚（对照
    ngx_reap_children 收割分支）；旧代退出 → `.oldbin` 清理
  - 升级链 e2e：USR2 → 新 pid 接管 → 服务持续 → 旧代 WINCH+QUIT
    → `.oldbin` 清理 → 新代继续服务（usr2_binary_upgrade_handoff）
  - 排障记录：execv EFAULT——argv[0] 的 OsStr::as_bytes 无 NUL
    终止符（内核越界读）；改 std Command::exec（argv/env 构造
    由 std 承担）
  - 偏差（user-guide §8）：单 listener；无 upgrade lock；argv[0]
    不解析 PATH
- 余留 backlog：h2 PRIORITY 调度、CI remote 化、wrk 基准
  （安全策略限制维持 ab）

## 会话 6 记录（2026-12-27）

- **模块插件化改造**（nginx 核心竞争力对齐；提交 9910a11 +
  139f678 + 文档提交）：
  - **模块基础设施**（`modules/mod.rs`，对照 ngx_module_t/
    ngx_command_t/ngx_modules[]/phase engine）：`HttpModule` trait
    （指令表 + 阶段处理器 + apply_command + 方法支持声明）、
    `CommandDef{name, contexts}`（Http/Server/Location 三级上下文）、
    `ModuleRegistry`（顺序保留 = 同阶段执行序）、阶段
    `Phase{PreAccess, Access, Content}` + `PhaseOutcome{Next,
    Response, Proxy}` + 过滤器链 `FilterHandler` + LOG 链
    `LogHandler`；`PhaseCtx/FilterCtx/LogCtx` 只读上下文
  - **内置模块拆分**（`modules/builtin.rs`）：7 模块按组装序
    core→ssl→access_log→gzip→try_files→proxy→static；
    `default_modules()`/`default_registry()` 组装入口；proxy
    决策与传输分层——`ProxyPlan`（pass/uri/timeouts）交
    http_server io_uring 状态机执行
  - **配置层注册表分派**（`config.rs`）：未知指令 →
    `ConfigError::UnknownDirective`（对照 nginx EMERG；原"warn 忽略"
    废弃）；`parse_http_with`/`parse_server_with`/
    `parse_location_with` 自定义注册表入口；`HttpConfig.module_kv`
    自定义 conf 扩展槽（void* 槽过渡替代，偏差 D2）
  - **http_server 阶段引擎**：请求头完成期决议
    `run_phases`（PreAccess→Access→Content 推进，首个非 Next
    终止；全 Next → 404）；决议产物存 conn（pending_plan/
    pending_resp），body 读尽 `body_complete` 分派代理/定稿；
    方法校验经 `accepts_any_method_for`（无 proxy → 405）；
    LOG 阶段三路径（定稿/校验失败/上游失败）统一 `run_log_phase`
  - **测试**：模块单元（注册表契约/上下文分派/阶段顺序/移除行为）
    + 组装集成 `tests/modules_assembly.rs` x6（DemoModule 范例：
    指令→module_kv→过滤器头/Access 短路 503/移除 static→404/
    移除模块→unknown directive/未组装指令不可用/顺序语义）；
    基线 Linux 391 → **404** 全过；clippy/fmt 双侧零警告
  - **文档**：`docs/modules.md` 新增（对照映射表 + 编写指南 +
    组装/增删操作 + 偏差记录 D1–D6）；architecture.md 模块系统
    决策落地；user-guide 偏差表补 2 行；README 链接
  - 排障记录：`req.map(|r| run_log_phase(...))` 双重 Option——
    map 闭包返回 Option 时需 flatten/match 直返（E0308 排查绕弯，
    教训：替换内层函数返回类型时检查外层组合子语义）
- **backlog 小项批次**（用户"继续下一步直到全部完成"；提交序列
  7ef2252..709b073）：
  - upstream 加权轮询（rr_pick 忠实移植 ngx_http_upstream_get_
    round_robin_peer；等权 = 原取模行为）
  - chunked 请求终止块后超出字节留存重喂（M9 pipelining 偏差修复；
    decode_chunked 消费位后续接 pipeline_buf）
  - QUIT 在途排空（draining：停止接受 + ngx_close_idle_connections
    对应空闲关闭 + 请求完成不复用 + slab 清空退出；Slab::remove_if）
  - worker_connections 强制（events 块解析；accept 后超限关闭 +
    告警，对照 ngx_get_connection）
  - SNI 多证书（SniResolver：精确/首段通配/default 回退；rcgen
    三证书 DER 断言测试）
  - -d daemon 模式（ngx_daemon 双 fork/setsid/stdio 重定向）
  - WINCH noaccept（worker 停止接受在途照常；master 广播；USR2
    升级让位语义；USR2 本体留偏差）
  - 异步 DNS（dns-resolver 线程 + dns_waiters 挂起队列 + 心跳轮询
    收集——M5.1 阻塞偏差修复；偏差：非事件唤醒 ≤100ms）
  - h2 连接级流控（send_window 切块挂起续发 + recv 守窗强制 +
    MAX_FRAME 16384；PRIORITY 受理不调度偏差）
  - **流式 proxy 回传**（CL framing 范围，对照 ngx_http_upstream
    copy：分块直送客户端 ping-pong；chunked/UntilClose/≥300/0.9
    缓冲回退；上游 fd 入池条件保持；r->sent 经 sent_bytes 提示）
  - **流式静态文件**（io_uring 异步读分块发送——M4 同步读偏差
    修复：StreamedFile + FileReading 状态机 ping-pong + Range SQE
    尾界 + gzip 互斥回退 + h2 物化 + HEAD 仅头 + log r->sent 语义）
  - 测试基线 404 → **421**（新增 e2e/集成/单元若干）
- **产品更名**（用户要求）：`ioring-nginx` → **`iouring-nginx`**
  全局替换——产物二进制名（`[[bin]] name`）、版本横幅、Server 响应头、
  README/CLAUDE.md/docs/scripts/conf 全部同步；历史记录中旧 crate 名
  一并替换；更名记录追加宿主机 ~/Desktop/README.md（只追加约束）

## 会话 5 记录（2026-12-27）

- **crate 更名与警告清零**：`crates/iouring-nginx` → `crates/ngx-main`
  （4974bf5，产品二进制名 iouring-nginx 保留）；宿主机 dead_code 按
  平台静默（c98961c）；后台 code review（三提交正确性核验：location
  对照 ngx_http_core_location 忠实、更名引用一致、cfg_attr 不影响
  Linux 基线）+ 尾行换行 nit（2e45757）
- **测试体系完备化**（本会话主体）：
  - **模糊测试**（stable PRNG，无 nightly 依赖）：ngx-conf
    `tests/fuzz.rs`（5 测试 × 6 种子 × 4 生成器：随机文本/半结构化/
    对抗性/任意字节 lossy-UTF8；4ad1842）；ngx-http
    `tests/fuzz_parsers.rs`（16）+ `tests/fuzz_protocol.rs`（16）：
    解析器随机喂入/属性回归/往返一致/决策矩阵（7281f19）
  - **fuzz 发现并修复真实 bug x2**：
    ① ngx-conf 递归下降深嵌套栈溢出 → `MAX_NESTING_DEPTH=512` +
    `ParseError::NestingTooDeep`（680d330；偏差记录：nginx 迭代
    状态机无此限制）
    ② ngx-http h2 帧 R 位检查字节位错误（误检 buf[8] 顶位，应为
    Stream Identifier 首字节 MSB）→ 合法 stream_id ≥ 0x80 被误拒；
    对照 vendor `ngx_http_v2.h:333 parse_sid` 改为屏蔽语义（ffdccfc）
  - **覆盖率补强**：signal x3（mask_only/信号名全臂/空掩码
    signalfd，6906f08）；status_line 边界形态 x1（major>99/码间
    空格/无文本 LF/EOF，0733520）；master 单元 x5 + e2e x5
    （prefix 校正/防御路径/reload 早退与三失败路径/respawn 与崩溃
    不重生/USR2-WINCH deferred/reload 端口重绑与失败保留旧代/pid
    创新删旧，cde39a8）
  - **覆盖率工具链与基线**：llvm-tools-preview + cargo-llvm-cov
    （Linux 内安装，记录追加宿主机 ~/Desktop/README.md）；
    **TOTAL 93.28% 行 / 92.66% 区域 / 95.27% 函数；全部文件
    ≥85%**（最低 buf.rs 86.77%；残余为不可注入 OS 错误分支与
    防御性死代码）。测试基线 Linux 337 → **391**
  - 语义核对产出：HTTP/0.9 三形态（无版本串合法/非 GET 拒绝/显式
    HTTP/0.9 拒绝——vendor sw_first_major_digit 仅 '1'-'9'）；
    header 值 trim 仅空格（vendor sw_space_after_value）；行首空格
    → INVALID_HEADER（vendor sw_start ch<=0x20）
- **文档**：`docs/examples.md` 新增（14 组功能特性示例：配置 +
  验证命令 + 对照 nginx 源文件；§3 location 优先级经真实服务器
  冒烟验证——五级匹配全部命中预期）；development.md 测试体系
  章节 + 平台限制修正（宿主机可测 4 crate）；README 目录树/文档
  链接补全；user-guide §9 基线更新
- 示例文档自纠：h2c 为 preface 自动检测（无 listen http2 标志）；
  `~*` 只影响 location 匹配、文件查找仍大小写敏感（对照 nginx，
  冒烟首跑 404 为示例文件名小写所致——非实现 bug）

## 会话 4 日志（2026-12-27）

- M5.1–M5.5 五个 commit（见上）；每步 Linux 全量测试 + clippy -D warnings
- 语义核对：vendor ngx_http_proxy_module.c（create_request/set_vars/
  eval 1141 行）、ngx_http_upstream.c（connect/keepalive 模块）
- 修复：keepalive 请求周期残留（pending_request 未清 → 第二请求误入
  body 阶段）；validate 方法 405 与 proxy 放行顺序

参考调研文档：**docs/research/nginx-http-parsing.md**（解析语义已验证完毕）

## M4 完成记录（2026-12-27）

- **请求体**：CL body 阶段（consume 偏移区分 header/body；discard
  语义计数不存储）+ client_max_body_size（三级继承、k/m 后缀、413）
- **access log**：combined 格式（ngx_http_log_request 对照）、4k 缓冲、
  心跳兜底 flush、响应写出后记录
- **静态增强**：条件请求全组（IMS exact/INM/IM/IUS → 304/412）、
  Last-Modified 恒发、ETag（"%xT-%xO" 格式）、Range 单区间
  （206/416，ngx_http_range_parse 规则逐条对照）、目录无尾斜杠 301、
  autoindex、alias（前缀替换）、try_files（$uri/$uri/ =CODE /uri）
- **error_page**：内部页（err_status 恒覆盖语义）/状态覆盖/外部重定向、
  三级继承、递归防护（recursive_error_pages off 对照）
- **gzip**：决策链（AE q 值/类型/长度）+ flate2 执行 + 指令组三级合并
- **http_date.rs**：IMF-fixdate 解析（与 ngx-core civil_from_days 互逆）
- **解析管线扩展**：HeadersParser/RequestParser feed_progress（消费
  进度——body 阶段依赖）；build_response 拆分 validate_request/
  serve_response/finish_request（对照 nginx header 期/handler 期时序）
- **CI**：.github/workflows/ci.yml（ubuntu-latest x86_64 与开发环境
  aarch64 双架构；build/test/clippy -D warnings/fmt）；待 remote 配置
- **移入 M5**：chunked 收发、io_uring 异步文件读、pipelining、
  location 完整匹配

## M3 完成记录（2026-12-27）

- **解析层**（纯逻辑，宿主机可测）：请求行状态机（26 测试）、header 行
  状态机（14）、复合管线（8）、URI 归一化（15）、响应构造（8）、
  HTTP 配置（8）、静态模块（5）——语义全部对照 vendor/nginx-1.27.4 源码
- **http_server**（仅 Linux，Linux 验证 15 集成测试）：accept/read/parse/
  校验/respond/keepalive 全管线 + signalfd 停止信号；bin Run 模式集成
  （http 块解析 → HttpServer → 事件循环）
- **会话内修复的语义 bug**：
  1. HTTP/0.9 请求行完成即请求完成（无 header 阶段）——复合解析器
     曾对 0.9 永等 header 空行（commit `04620da`）
  2. 校验顺序：nginx 中 Host/TE/CL 在 header 处理期判定，先于
     handler 期的方法 405（POST+CL:5 → 400 而非 405）
- **M3 简化决策**（移入 M4/M5）：chunked 收发、请求体读取、pipelining、
  异步文件读、location 完整匹配、多 listener
- 端到端冒烟（Linux 内 bash /dev/tcp）：GET/HEAD/404/0.9/SIGTERM 优雅停止

## M2 完成记录（2026-12-27）

- echo server 框架：single-shot 链式 accept + getpeername + Connection
  状态机（Reading/Writing）+ take-out-modify-reinsert + 心跳停止机制
- **重大坑发现与修复**（详见 architecture.md 决策记录）：
  1. kernel 6.8 accept ABI 变更（multishot 标志移至 ioprio）→
     crate/liburing 旧布局 EINVAL → 改 single-shot 链式
  2. timer API 悬垂指针（局部 Timespec）→ 显式 &Timespec + 堆对象纪律
  3. UnsafeCell no-alias 纪律 + thread confinement Send/Sync
- 5 个集成测试：单客户端/同连接多轮/50 并发/256KB/槽位复用

## 已完成（会话 1）

- [x] M0：git 仓库、文档体系、脚本（fetch-nginx/vm-setup/dev）
- [x] M0：cargo workspace 骨架（5 crate）
- [x] M0：Linux 环境搭建成功（aarch64 Ubuntu 24.04、内核 6.8.0）
      ——环境配置要点记录于本地文档（不入库）与宿主机 Desktop/README.md
- [x] M1：ngx-core buffer/chain（Buf/WritableBuf/Chain/ReadChain，11 测试）
- [x] M1：ngx-core 日志系统（级别对照 ngx_log.h、时间戳/行格式、宏）
- [x] M1：ngx-conf 词法 + 指令树解析（21 测试）
- [x] M1：bin 命令行（-c/-p/-e/-t/-q/-v/-V/-h）+ 配置加载（20 测试）
- [x] M1：ngx-event ring/timer/signal 代码（io-uring crate API 经源码调研）
- [x] 决策记录：io-uring crate（tokio-rs 0.7.x）、Bytes+Vec 链设计、
      per-task Timeout、signalfd 方案（architecture.md）
- [x] M1：ngx-core slab（cookie 对象表：索引+世代号，6 测试）
- [x] M2 预备：listener.rs（bind/accept/非阻塞/回显，5 测试）+ 设计文档
- [x] M0：Linux 工具链初始化完成（build-essential + rustup 1.101.0 + io_uring 探测通过）
- [x] **M1 验证：Linux 内全量 cargo test 通过（74 测试）**，修复见
      commit `fix: ngx-event Linux 验证修复`（push unsafe 契约、
      Timeout 到期 res=-ETIME 语义、AsRawFd、listener 语法）
- [x] M3 调研：docs/research/nginx-http-parsing.md（nginx HTTP 层设计要点）

## 会话日志

### 2026-12-27 会话 1（初始化）

- 环境调研：macOS 26.7 arm64，无 Docker 工具；确认 io_uring 为 Linux 专属
- 用户决策：语言选 **Rust + io-uring crate**；开发环境选 **本地 Linux 环境**
- 下载 nginx 1.27.4 参考源码至 `vendor/nginx-1.27.4/`（gitignored）
- git 仓库初始化（main 分支）
- 建立文档体系：README、CLAUDE.md、docs/{ROADMAP,PROGRESS,architecture,development}.md
- 提交：`docs: 项目初始化...`、`build: workspace 骨架...`（见 git log）
- Linux 工具安装中，初始化待下个会话完成

### 2026-12-27 会话 1（续：Linux 环境搭建与 M1 验证）

- Linux 环境搭建成功；配置要点记录于本地文档（不入库）与
  宿主机 Desktop/README.md
- Linux 内工具链：内核 6.8.0-117、rustup stable 1.101.0、io_uring 探测通过
- dev.sh 修复：cargo 包装器（`dev.sh test` 曾命中 bash 内建 test 命令）
- **M1 全量验证通过：Linux 内 74 测试全过**。修复：
  - `EventLoop::push` → unsafe fn（io_uring 安全契约文档化）
  - Timeout 到期 CQE res = -ETIME（非 0）；取消 = -ECANCELED
  - ring_fd 用 IoUring AsRawFd；listener 语法/cast 修正
- M2 预备完成：slab（cookie 表）、listener（bind/accept 验证通过）、
  M2 设计文档、M3 调研报告（docs/research/nginx-http-parsing.md）

### 2026-12-27 会话 1（续二：M2 echo server 与 ABI 坑攻坚）

- echo server 框架完成并 Linux 验证（79 测试全过）：
  single-shot 链式 accept、Connection 状态机、keepalive 回显、
  50 并发、256KB 大数据、优雅停止
- **kernel 6.8 accept ABI 坑**：诊断路径 = echo 挂起 → 线程 wchan
  （io_cqring_wait）→ liburing C 对照实验（排除 crate）→ 下载 mainline
  v6.8 io_uring/net.c 找到 io_accept_prep 验证逻辑 → 确认 multishot
  标志移至 ioprio 而 crate/liburing 2.5 仍旧布局 → 改 single-shot 链式
- **timer 悬垂指针坑**：局部 Timespec 在提交前析构 → API 改显式
  &Timespec + 心跳 timespec 改 Box 堆对象
- 架构文档更新：决策记录表新增 4 条（single-shot、take-out-modify-
  reinsert、UnsafeCell 纪律、thread confinement）

### 2026-12-27 会话 2（M3 完成：HTTP/1.1 静态服务可运行）

- ngx-http 解析层完成（纯逻辑 86 测试）：请求行/header/复合管线/
  URI 归一化/响应/配置/静态模块；语义逐条对照 vendor/nginx-1.27.4
- http_server 完成（仅 Linux）：HTTP 连接全管线 + signalfd 停止信号；
  bin Run 模式集成（http 块 → HttpServer → run；-p prefix root 解析）
- Linux 验证 180 测试全过 + clippy 零警告 + bash /dev/tcp 端到端冒烟
  （GET/HEAD/404/0.9/SIGTERM）
- 会话内修复：0.9 无 header 阶段（复合解析器永等 bug）、校验顺序
  （header 期语义错误先于 handler 期 405）、read_buf Box 化、
  request_line ASCII 检查惯用法、ngx-conf 未用依赖移除
- 提交：`04620da`（0.9 fix）、`21e42ef`（http_server feat）、
  `fb47a93`（chore 清理）+ 本 docs 提交
### 2026-12-27 会话 3（M4 完成：HTTP 进阶功能全齐）

- 按特性逐个提交（每个对照 vendor/nginx-1.27.4 源码核语义）：
  - `ef4cdc8` access log（combined + 4k 缓冲写）
  - `6b2eb0e` 静态增强（条件请求全组/Range/目录 301/autoindex/etag）
  - `bbd6464` error_page（内部页/覆盖/外部重定向 + 三级继承）
  - `e865cfa` 请求体 discard（body 阶段 + client_max_body_size）
  - `1e61fba` alias（前缀替换映射）
  - `c617742` try_files（$uri/$uri/ =CODE /uri fallback）
  - `200b917` gzip（决策链 + flate2 + 指令组三级合并）
  - `2ebcc49`/`890d14c` fmt 清理 + CI workflow
- 会话内语义修复：etag 格式含引号（对照 "%xT-%xO"）、AE q=0 解析、
  $uri/ 双斜杠逃逸、try_files 末位参数不 stat（vendor handler 循环
  逐行核对）、HEAD 统一处理推广（304 例外）
- 测试增长：Linux 180 → 235（http 101 → 156）；clippy --all-targets
  零警告基线确立
- M4 收尾：剩余项（chunked 收发/异步文件读/pipelining/radix tree）
  移入 M5 与流式架构一并设计

### 2026-12-27 会话 4（续：M6 TLS、M7 HTTP/2 与 M8 进程模型）

- M6 TLS（`29baef3`）：rustls + io_uring 握手状态机；调试固化三语义
  （pump 空 in_buf 退出 / Finished 同包明文立即排空 / writer() 先入
  队再 write_tls）；TLS e2e x2
- M7.1（`230edaf`）：h2 帧层 + H2Conn 纯逻辑 x18（宿主机可测）
- M7.2（`ad883ee`）：http_server h2 集成——h2c 检测 + TLS ALPN h2 +
  自研 HPACK；e2e x4（curl 驱动）
- **HPACK 攻坚记录**：hpack 0.3 crate 编码器不可互通（表 15 错误 +
  索引碰撞）→ 自研；curl POST 超时根因 = 整数逃逸续字节权重误自
  2^7 起（对照 vendor ngx_http_v2_parse_int 确认 shift=0）；静态表
  逐项对照 ngx_http_v2_table.c 核对（61 条目，无 :status 503、含
  accept-ranges/content-location——与常见 RFC 记忆差异已核实）；
  TLS ALPN 失败根因 = preface 未剥离直接喂 feed → GOAWAY（新增
  feed_h2_tls 累积剥离路径）
- 测试增长：Linux 282 → 309（http 200 → 230）；clippy/fmt 干净；
  scripts/ci.sh 本地 CI 全过
- M8（`ef00128`）：master/worker fork 模型 + 信号控制（QUIT/TERM/
  HUP reload/USR1 reopen）+ pid 文件 + `-s` 选项；worker 信号语义
  分流；e2e x5（pgrep 计数/reload 生效/日志轮转）
- 测试增长：Linux 309 → 326
- M9（`a3fbea6`/`5cae1bf`/`77054d2`/`5318676`/`39467bd`/`8044c36`）：
  基准测试（ab vs nginx 1.27.4：84%–98%）、用户手册、CI 完善
  （release 产物步骤）、close_notify、location =/~/~*/^~ 匹配、
  pipelining——**里程碑 M0–M9 全部完成**；架构性遗留移长期 backlog
- 测试增长：Linux 326 → 336（http 240）；宿主机纯逻辑 179

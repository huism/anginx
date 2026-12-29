# 问题台账

> 🌐 **English** (default): [ISSUES](ISSUES.md) | 中文

> **纪律（用户定，2026-12-29）**：开发中发现的问题——**无论已
> 修复还是未修复**——都记录于此。本文件为权威跟踪台账，叙述性
> 内容见 [`PROGRESS.zh.md`](PROGRESS.zh.md) 会话记录。新条目在前。
> 状态：**已修复**（落地于某分支/会话）或**未修复**（暂缓——注明
> 原因/范畴）。
>
> **格式（用户定，2026-12-29）**：所有问题——开放**与**已修复——
> 一律以表格呈现，共用列结构 `| 日期 | 问题 | 落地 | 详情 |`；
> 开放行在落地/详情列注明暂缓状态与范畴。不得使用列表条目。

## 未修复

| 日期 | 问题 | 落地 | 详情 |
|------|------|------|------|
| 2026-12-29 | fd 关闭验证单元测试易感（flaky）：`proxy_session_close_fd_idempotent_no_double_close` 与 `proxy_session_drop_closes_fd_once` 在 `close_fd` 后立即断言裸 fd 编号失效（`fcntl` EBADF），但测试套件以并行线程运行——其他测试可在检查窗口内重新打开刚释放的编号，断言观察到的是存活 fd | —（暂缓——仅测试加固；候选修法：将 fd 存活检查隔离到单线程子进程，或去掉裸编号断言、保留不受竞态影响的语义化"不得二次关闭"检查） | 会话 24 验证期间发现（心跳 deadline 改动后的 workspace 运行）：连续两次全量运行分别失败于该对测试的*不同*成员（`..._idempotent...` 失败于 `fcntl(fd, F_GETFD) == -1` 断言——实测 `left: 1`，即编号已被并发测试重开且置 FD_CLOEXEC；`..._drop_closes_fd_once` 失败于 drop 后的 fd 检查）。A/B stash 计量证实先于本改动存在：main 5 跑 1 失败、本分支 7 跑 2 失败——同一现象，与 deadline 改动无关。生产代码不受影响（`close_fd` 关闭一次并复位 -1；测试中幂等半段——二次 `close_fd` 不得关闭被复用编号——不受竞态影响且通过）。 |
| 2026-12-29 | B/D 热路径吞吐低于 99% 目标 | —（暂缓——专项微优化会话已排队） | 会话 22 性能工作中发现：B 类负载下实测每请求 CPU（`-k -n 400000 -c 50`，worker utime+stime）：nginx 7.5µs vs anginx 12.6µs（+68%）；双侧均非 CPU 饱和（worker 利用率 ~22-25%），故 RPS 比值（B ~90%、D ~94% of nginx；-c 1 下 B 持平）由每请求周期结构决定——CPU 差经串行突发派发（每 worker ~12.5 连接）放大。已识别目标：同步文件路径系统调用合并（stat+open 合并；`lseek`+`read` → `pread`）、头部序列化去每头 `format!`/`to_string` 分配（nginx 写入预分配缓冲）、解析/查找常数因子、代理每请求机械（请求 clone、头部重建、会话构造——D 的余差）。会话 22 已落地结构性波次优化（每场景 +9-25pp；见基准报告会话 22 节）；此处范畴：专项微优化会话、逐项 A/B 计量。 |

## 已修复

| 日期 | 问题 | 落地 | 详情 |
|------|------|------|------|
| 2026-12-29 | keepalive 空闲与代理阶段超时 SQE 每请求挂载、从不取消（会话 22 发现：每次 keep-alive 重武装推送一个 one-shot `Timeout` SQE（`KA_TIMEOUT_BIT`），代理每阶段注册再各推一个；旧 SQE 在内核中挂起直至窗口到期——持续负载下挂起的内核定时器对象随请求速率 × 超时窗口增长，~70k RPS 的 B 类场景单次运行即累积数十万；nginx 以 O(1) 时间轮在重武装时删除/替换，无此累积） | 分支 `perf/timeout-sqe-heartbeat`（会话 24）——每臂 one-shot `Timeout` SQE 替换为心跳驱动的 `DeadlineTable`：每 cookie 至多一条目（重武装即替换——对照 ngx_add_timer），任务移除经新 `remove_task` 包装即清除（对照 ngx_del_timer），批量空闲关闭路径（`close_idle_connections`）清扫，由既有 100ms 心跳触发 firing、按存活任务的 state/kind 校验——派发延迟 ≤ 心跳周期（有记录偏差，与 DNS 轮询路径同类）；`KA_TIMEOUT_BIT` 派发标记、`ka_ts` / `ProxySession::timeout_ts` timespec 字段与 `push_proxy_timeout` / `push_h2_timeout`（unsafe 裸指针 SQE 臂）移除；h2 流阶段同机械迁移；超时处理器与 504/重试路径不变（合成 ETIME）。验证：`DeadlineTable` 单元测试 ×4 新增；workspace 664 → 668 全过；clippy/fmt 干净；演示套件 70/70（含 `keepalive_timeout 2s` 空闲关闭）。burst-handling P1 的验收项（B 类 RSS 稳定、基准无回归）随排队的 B/D 微优化专项 A/B 协议一并执行。过期的 `listener.rs` 注释同步按台账备注并入同分支。 | [会话 24](PROGRESS.zh.md) |
| 2026-12-29 | `listener.rs` 模块注释称 reuseport 指令"留待 later"——过时（指令会话 14 已落地） | 分支 `perf/timeout-sqe-heartbeat`（会话 24）——按暂缓备注并入触码 commit；模块头注释改为经 `Listener::bind_reuseport` 记录 `SO_REUSEPORT`（`master::init_listeners` 应用，listener.rs:302 测试覆盖）；无行为变化 | [会话 24](PROGRESS.zh.md) |
| 2026-12-29 | 高并发压测崩溃 + 压测无法中止（用户报告：并发 1000 一直跑不结束）：c=1000 的 accept 突发在单个派发 pass 推送 ~1000 个重武装 SQE——256 项 SQ 环溢出，accept 路径 assert 致 worker panic，而 master 对非干净退出不重启（有记录的防崩溃循环偏差），服务器永久劣化：连接 RST、ab 中止（exit 104）、压测引擎 600s×3 重试循环使运行看似无法结束 | 分支 `perf/bench-repro-static-fastpath`（会话 22）——受控 stderr 捕获下复现（引擎此前丢弃被测 stderr，掩盖了 panic：`accept SQE push 失败`）；修复：`EventLoop::push` 满队自愈（submit + retry——任何 push 点不再静默丢弃）、`DEFAULT_ENTRIES` 256 → 2048（覆盖 accept 突发，免派发中途恢复提交）；压测引擎新增中止（`POST /api/abort` + 仪表盘**中止压测**按钮——Popen 等待循环立即杀 ab 子进程，部分结果保留，阶段 `aborted`）；被测 stderr 捕获至 `run/logs/<role>-stderr.log`；畸形轮日志附 ab 退出码 + stderr。验证：崩溃负载（`-k -n 20000 -c 1000`）20000/20000 完成、0 失败、worker 4/4 存活、零 panic；中止 ~1s 生效；ring 恢复单元测试新增（workspace 663 → 664） | [会话 22](PROGRESS.zh.md) |
| 2026-12-29 | `proxy_next_upstream` 缺 http_429 类：nginx FT 表含 429（`NGX_HTTP_UPSTREAM_FT_HTTP_429` = 0x400；`ngx_http_upstream_next_errors` 有 `{429}` 条目），anginx 常量/解析/状态映射止于 404——配置 `proxy_next_upstream http_429` 被判未知值拒绝 | 分支 `fix/issues-roadmap-followup`（会话 21）——FT_HTTP_429 = 0x400（nginx 值；位空间空闲）+ 解析 token + 状态臂（会话 20 的按类标记已经非 403/404 失败臂覆盖 429，对照 free 状态 NGX_PEER_FAILED）；`updating` token 有意不接纳——服务 proxy_cache stale 路径，无 cache 模块时为空转（常量处注记）；directive-group 测试扩展 + 集成测试 `proxy_status_retry_429_counts_toward_max_fails` | [会话 21](PROGRESS.zh.md) |
| 2026-12-29 | 状态码类重试的上游健康计数：nginx 对除 403/404 外的所有类以 `NGX_PEER_FAILED` 释放对等（→ round-robin `fails++`——5xx 计入 `max_fails`），anginx 状态类重试路径对所有状态码类均 mark success（fails 清零） | 分支 `fix/issues-roadmap-followup`（会话 20）——两条重试路径按类标记（5xx → fails++；403/404 → 不计）；连接级失败现于无重试 follow 时也计数（对照 next()：free(FAILED) 先于预算/标志检查）；送达复位改条件化（仅重探测——对照 `accessed < checked` 机制；余留：nginx 于选择时刷新 `checked`，anginx 以复位时失败龄近似）；回归测试 ×4 | [会话 20](PROGRESS.zh.md) |
| 2026-12-29 | Complete 路径状态重试检查为死代码：`proxy_parse` 将状态行 take 进 Complete 产品（match 臂处 `sess.status` 为 None），缓冲路径重试决策从未触发——状态类重试端到端失效（会话 17/18 分析曾以为 Complete 路径检查存活） | 分支 `fix/issues-roadmap-followup`（会话 20）——检查改读 `pc.status`；由新健康计数测试暴露（客户端收到上游 502/404 而非重试）；`proxy_status_retry_5xx_counts_toward_max_fails` / `proxy_status_retry_403_404_not_counted` 锁定 | [会话 20](PROGRESS.zh.md) |
| 2026-12-29 | 流式回传部分写分支重提交时丢失已 take 的 `ProxySession`——上游 fd 流中被关，下一次写 CQE 在会话 expect 处 panic（worker 死亡；`proxy_streamed_large_response` 负载易感的根因——当前宿主机负载下 ~50%，A/B 证实先于本分支存在） | 分支 `fix/issues-roadmap-followup`（会话 19）——一行修复：重提交前恢复 `conn.proxy`（对照 ngx_writev_chain 拷贝循环跨短写保持上游状态）；回归测试 `proxy_stream_write_partial_keeps_session`（修复前失败） | [会话 19](PROGRESS.zh.md) |
| 2026-12-29 | 状态码类代理重试决策仅存在于缓冲 `Complete` 路径——开始流式转发的响应（头/体分次到达，常见情形）跳过该决策；nginx 在头解析完成时（`process_header` → `test_next`）、体转发前决策 | 分支 `fix/issues-roadmap-followup`（会话 19）——流式启动处（体达客户端前）同样执行该决策；回归测试 `proxy_streamed_status_retry` | [会话 19](PROGRESS.zh.md) |
| 2026-12-29 | proxy_pass 变量模板无 `?` 时：原始请求 args 被透传；nginx 变量分支无条件丢弃原始 args | 分支 `fix/issues-roadmap-followup`（会话 19）——按用户决策作为**有意偏差**了结：保留透传；记录于 `proxy.rs` build_proxy_request 注释 + 测试注释 + user-guide §8（新增行） | [会话 19](PROGRESS.zh.md) |
| 2026-12-29 | 多服务器 cached-error 重试：anginx 预算允许 N+1 次尝试，nginx 为 N 次（round-robin tried 掩码使每服务器每请求至多尝试一次；anginx 重试选择无 tried 掩码） | 分支 `fix/issues-roadmap-followup`（会话 19）——cached bump 门控于单服务器组（`proxy_cached_bump`：`peer_tries == 1`，预算检查与重试结转两处）；多服务器预算保持 N（轮询 ≈ tried 掩码）；回归测试 `proxy_retry_cached_bump_multi_server_never` | [会话 19](PROGRESS.zh.md) |
| 2026-12-29 | user-guide §8 偏差表（中英）称"无 priority_limit 限速" / "no priority_limit throttling"，但 priority_limit DoS 限速**已实现**——§7 正文、代码（`priority_budget` 初始化/递减/补充对照 ngx_http_v2.c:250/1990/3099）与测试 `priority_limit_dos_throttle` 均证实 | 分支 `fix/issues-roadmap-followup`（会话 19）——§8 行修正（中英）：priority_limit 已实现；PRIORITY 偏差重述为输出帧队列排序余留（nginx 另按 rank/rel_weight 排序输出帧队列——ngx_http_v2.h queue_frame；anginx 串行 h2 仅对等待队列排序） | [会话 19](PROGRESS.zh.md) |
| 2026-12-29 | `example/deploy.sh` 相对路径——证书/演示大文件写出 `example/` 外（相对仓库根 CWD 解析）；`set -e` 静默中止（stderr 被 `2>/dev/null` 吞掉） | 分支 `fix/example-demo-issues`（会话 17） | [会话 17](PROGRESS.zh.md) |
| 2026-12-29 | proxy_pass 变量 URI 模板把 location 尾部追加到求值后 URI 之后（`/var-uri/x` → `tag=demox`）；nginx 原样使用求值后 URI（`ngx_http_proxy_create_request` 变量分支） | 分支 `fix/example-demo-issues`（会话 17） | [会话 17](PROGRESS.zh.md) |
| 2026-12-29 | upstream 重试 cached 连接 bump 应用于所有重试类——单服务器组读超时被重试（一次客户端请求后端收到 2 次）；nginx 的 bump 门控于 `FT_ERROR` | 分支 `fix/example-demo-issues`（会话 17） | [会话 17](PROGRESS.zh.md) |
| 2026-12-29 | ROADMAP 内部对 h2 PRIORITY 表述矛盾：任务池 P2 #15 标"bandwidth allocation + priority_limit"已落地，远期 backlog 又称"优先级树带宽分配余留"——对照 vendor 澄清：priority_limit + 等待队列权重排序已落地；nginx 按 rank/rel_weight 对输出帧队列与等待队列排序，完整并发帧权重调度在串行 h2 代理架构下未复刻 | 分支 `fix/issues-roadmap-followup`（会话 18） | [会话 18](PROGRESS.zh.md) |
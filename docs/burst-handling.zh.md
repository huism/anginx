# 突发流量应对方案

> 🌐 **English** (default)：[burst-handling](burst-handling.md) | 中文

> **状态**：2026-12-29 起草（会话 23）；按用户决定实施排队——确认后
> 在专门分支上开始开发。全部论断对照 `vendor/nginx-1.27.4`（与官方
> tarball 逐字节一致）与本地内核 uapi 头文件核验；取代同日分析的外部
> 参考资料的错误前提（§1）。

## 1. 背景与已核验依据

触发问题：io_uring 环的 SQ/CQ 深度固定——突发大量请求时会发生什么？
nginx 如何应对？nginx 有这种问题吗？

已核验事实（源码引用见括号）：

- **nginx 1.27.4 完全不支持 io_uring**：`src/` 全树 grep `io_uring` /
  `ioring` 零命中；事件模块为 epoll / kqueue / poll / devpoll /
  eventport / select / iocp / win32。（参考资料"nginx 1.21+ 实验性
  支持 io_uring"系虚构。）
- nginx 唯一的固定深度 I/O 队列是 **libaio** 上下文：
  `io_setup(worker_aio_requests, ...)`，默认 32
  （`ngx_epoll_module.c:168-172`、`:278`）。队满时该请求降级为同步
  读——`ngx_linux_aio_read.c:121-123`（`EAGAIN` → `ngx_read_file`）。
- io_uring 语义：SQ 槽位释放绑定于**提交**（`io_uring_enter` 把 SQE
  拷入内核内部提交队列），与完成收割无关。CQ 溢出时 CQE 暂存内核侧
  溢出链表并置位 `IORING_SQ_CQ_OVERFLOW`（uapi `io_uring.h:460`）；
  队列耗尽不存在 `-EBUSY` 错误路径。
- nginx 的突发分层：epoll 就绪列表为内核维护的无界状态（`epoll_events`
  默认 **512** 只限制单次 wait 返回批量——`ngx_epoll_module.c:1047`，
  其余留在就绪列表）；连接以 EPOLLET + `NGX_USE_GREEDY_EVENT` 注册
  （短读保持 `rev->ready` 置位直至真 EAGAIN——`ngx_recv.c:174`）；
  posted-events 队列无界；`NGX_LISTEN_BACKLOG` **511**
  （`ngx_linux_config.h:111`）溢出 → 丢 SYN → 客户端重传；
  `worker_connections` 上限 → accept 后关闭；EPOLLEXCLUSIVE /
  reuseport 分摊 accept 负载。

已纠正的误区（勿再引入）：

1. "等 CQE 再提交"——错误：提交本身即释放 SQ 槽位；等完成会把
   提交/派发串行化、毁掉吞吐。
2. "队列耗尽返回 `-EBUSY`"——无据；真实失败模式为分配失败 `-ENOMEM`
   与 CQ 的溢出链表 + 标志处理。
3. "nginx 在 SQ 压力下暂停提交 / 收割 CQ"——虚构；nginx 根本没有
   SQ/CQ。
4. "nginx 在队列压力下停止调用 `accept()`"——错误；nginx accept 到
   EAGAIN，降级交给连接池上限与 TCP backlog。

## 2. 设计原则

1. **SQ 腾位靠 submit，不靠等完成**——push 自恢复已实现此点
   （`crates/ngx-event/src/ring.rs:76-85`）。
2. **ring 压力下永不 panic**——master 只重启 clean exit 的 worker
   （`crates/ngx-main/src/master.rs:49-55`）；panic = 非正常退出 =
   不重启 = 永久容量损失。正确行为：nginx 式优雅降级或干净退出。
3. **不变量 SQ ≤ CQ**——单 pass 提交突发以 SQ 深度（2048）为界 < CQ
   （4096，crate 默认 2×），且每次唤醒收割全部 CQE
   （`http_server.rs:1797-1808`，`poll(1)`）→ 当前深度下 CQ 溢出被
   结构性排除。
4. **分层兜底，与 nginx 同构**——ring（应用层背压）→ TCP backlog
   511（内核层，溢出 → SYN 重传自愈）→ worker_connections（应用层，
   超限 accept → close + 告警）。
5. **压低每请求 ring 抖动**——突发期环内流量 = 网络 I/O + accept
   重挂 + 每请求 `Timeout` SQE（当前最大杂源；见 P1）。

## 3. 已核验现状

| 机制 | anginx 现状 | nginx 对应 |
|---|---|---|
| SQ 深度 + 满队自恢复 | 2048 + submit-重试（`ring.rs:39`、`:76-85`）；c=1000 实测 20000/20000（commit `0ab9c36`） | epoll 就绪列表无界（无此问题类） |
| 收割纪律 | `poll(1)` 全收割、两阶段 poll→dispatch（`http_server.rs:1797-1808`） | `epoll_events` 512/批（`ngx_epoll_module.c:1047`） |
| 连接池上限 | 1024 enforced：超限 accept→close + stderr 告警（`master_e2e.rs:907-940`） | `worker_connections` → ngx_get_connection 上限 |
| 监听 backlog | 511 镜像（`listener.rs:29` `NGX_LISTEN_BACKLOG`） | `NGX_LISTEN_BACKLOG` 511 → 重传自愈 |
| accept 模型 | 单发链式 + 多 worker 共享一个监听 fd，内核 io_uring 唤醒自然分发（`master.rs:44-45`）；`reuseport` 指令已落地（`Listener::bind_reuseport` 对共享 socket 置位 SO_REUSEPORT） | EPOLLEXCLUSIVE / per-worker reuseport |
| 心跳基础设施 | 100ms MULTISHOT 单 SQE 内核自动重挂（`http_server.rs:114`、`:1891-1897`）；DNS 结果心跳轮询先例（`:1412-1413`） | O(1) 时间轮 |
| 优雅停机 | WINCH noaccept | 同 |

## 4. 方案项

### P0 — 统一 push 失败策略（≈半天；消除仅存崩溃/停摆路径）

`push` 返回 false 当且仅当 `submit` 失败——即 ring 全局不可用（瞬时
满队已被自恢复消化）。当前策略不一致：

- 两处 assert panic：`register_accept`（`http_server.rs:1885-1888`）、
  文件读（`:3681`）→ panic = 非正常退出 = master **不**重启；
- 其余约 16 处静默丢弃返回值（`:1896` 等）→ SQE 丢失 = 该连接永久
  停摆（正是 `push` 文档注释警告的最坏结果）。

**改法**：server 级 `push_sqe()` 包装——false → CRIT 日志 + fatal
标志 → dispatch 循环在下一事件边界返回 `Err` → `run()` 干净退出 →
**master 按 clean-exit 路径重启 worker**（`master.rs:49-55`）。在飞
请求随 worker 死亡；客户端见 RST、重试落到新 worker——等价于 nginx
worker 崩溃重启，且无永久损失。替换全部约 18 处调用点，删除两处
assert。

**验收**：故障注入测试（不可用 ring → `push_sqe` 返回 `Err` → worker
干净退出 → master 重启 → 服务恢复）；c=1000 复跑不回归。

### P1 — timeout SQE 消除：迁用心跳 deadline 扫描（≈1–2 天；突发期最大 ring 杂源）——**已落地（会话 24，分支 `perf/timeout-sqe-heartbeat`）**

> **落地形态（与下文草案略异，语义一致）**：未在连接/请求结构上放
> deadline *字段*，而是服务器级 `DeadlineTable`（HashMap
> cookie → (Instant, kind)）承载至多一条目/存活任务——每次操作注册
> 即武装（对照 ngx_add_timer 替换语义），任务移除经新 `remove_task`
> 包装即清除（对照 ngx_del_timer），批量空闲关闭路径清扫，由既有
> 100ms 心跳触发、按存活任务 state/kind 校验。表规模以*存活*任务为
> 界（而非请求速率）——字段式草案自身不保证这一点（过期字段同样需要
> 移除钩子）。keep-alive 重挂、代理阶段注册与 h2 流阶段全部迁移；
> `KA_TIMEOUT_BIT`、`ka_ts` / `timeout_ts` timespec 字段与两个
> `push_*_timeout` unsafe SQE 臂均已移除。验收状态：超时行为测试全过
> （workspace 664 → 668）；B 类 RSS / 基准回归项随排队的 B/D
> 微优化专项 A/B 协议一并执行。

ISSUES 开放条目 #1（其暂缓范畴即本项）：每 keep-alive 重挂 + 每代理
阶段各 push 一个**永不取消**的 `Timeout` SQE → 持续突发下 ① SQ 环
突发缓冲被挤占 ② 内核 timer 对象随请求速率 × 超时窗口累积（ISSUES
记录：B 类 70k RPS 单轮累积数十万挂起）③ 到期引发延迟 CQE 突发、
派发抖动。

**改法**（即 ISSUES 既定暂缓范畴）：keepalive 空闲 / 代理各阶段超时
改为连接/请求结构上的 **deadline 字段**，由既有 100ms 心跳扫描比对
触发（`http_server.rs:1412-1413` 已为 DNS 结果采用同款"heartbeat
polling，延迟 ≤100ms"模式并有偏差注记）；扫描 O(n) 但 n 本就被扫描。
±100ms 精度对秒级超时指令（keepalive_timeout / prox*_timeout）无实质
回归。删除全部每请求 `one_shot` Timeout push（keep-alive 重挂
`:2098` / `:4778` 等 + 代理阶段注册点）。nginx 对应：时间轮
`ngx_add_timer` / `ngx_del_timer` 替换语义。

**收益**：每请求 ring 抖动大降 → 同等深度下有效突发缓冲翻倍；内核
内存停止增长；延迟 CQE 突发消失。

**验收**：既有超时行为测试全过；B 类长跑 worker RSS 平稳；基准无
回归。

### P2 — reuseport 每 worker accept 分发（可选增强，面向 c≥2000 目标）

现状：`listen ... reuseport` 已在指令层落地——旗标解析
（`builtin.rs:163-165`）、`Listener::bind_reuseport` 对 master 共享
监听 socket 置位 SO_REUSEPORT（`master.rs` `init_listeners`；测试
`listener.rs:302`）。但 worker 仍共享单 fd，分发依赖内核 io_uring
唤醒（`master.rs:44-45`；c=1000 实测可用）。每 worker 独立监听
socket（nginx 式：各 worker 自绑 SO_REUSEPORT socket → 独立 accept
队列、内核四元组 hash 分流）为**已记录偏差**（user-guide `listen`
行："无需 per-worker socket 克隆"）——当前规模下该偏差成立。

**改法**（重评估偏差，而非补缺口）：若突发目标达 c≥2000 或实测分布
失衡，worker fork 后自绑 socket（`socket` + `SO_REUSEPORT` + `bind` +
`listen`，替换共享 fd）；master 保留原 socket 供 reload 比较
（`listen_reuseport` 字段已为此预留）。

**验收**：c=2000 突发（4 worker × 1024 = 4096 容量）：各 worker 连接
分布均匀、超限连接优雅拒绝（EOF/RST）、ab 失败数 = 拒绝数、无挂起
无 panic。

### P3 — 防御与对齐项（低优先，顺手）

- **CQ 溢出旗标检查**：当前深度下结构性不可能；在 `ring.rs` 注释写明
  不变量（SQ ≤ CQ）。若未来深度可配置：`submit_and_wait` 后检查
  `IORING_SQ_CQ_OVERFLOW`、先收割再提交；保持 CQ ≥ 2×SQ。
- ~~**`listener.rs:6-7` 过时注释同步**~~ **已完成（会话 24，按 ISSUES
  备注并入 `perf/timeout-sqe-heartbeat`）**：模块头注释已改为经
  `Listener::bind_reuseport` 记录 `SO_REUSEPORT`。
- **limit_req / limit_conn 缺失**：功能对齐缺口（nginx 的 503 整形），
  **非突发正确性项**——backlog 重传 + 池拒绝已覆盖极限降级；如需
  对齐另立里程碑。
- **深度可配置化**：不做。2048 经实测覆盖最坏突发（`ring.rs:33-38`
  注释已记录依据）。

## 5. 明确不做（纠正参考资料误导）

1. ✗ **等 CQE 再提交**——机制错误：submit 即腾位；等完成 = 提交/派发
   串行化 = 毁吞吐。
2. ✗ **盲目加大深度**——2048 实测已够；过大只增 mmap 内存与缓存压力，
   吞吐不升（排队论：过饱和点后延迟升、吞吐平）。
3. ✗ **按队列压力"暂停 accept"**——nginx 也不这样做；accept 到
   EAGAIN，让池上限拒绝、让 backlog 降级。
4. ✗ **push 失败 panic**——master 不重启非正常退出 → 永久容量损失；
   正确 = 干净退出 + master 重启（P0）。

## 6. 验证计划

1. c=1000 bench 复跑（基线 20000/20000，commit `0ab9c36`）；
2. 新增 c=2000 突发场景：优雅拒绝（EOF/RST）+ worker 存活 + 失败数
   = 拒绝数（无挂起）；
3. 故障注入：ring 损坏 → 干净退出 → master 重启 → 服务恢复；
4. B 类 70k RPS 长跑：P1 前后 worker RSS 对比、延迟 CQE 突发尖峰
   消失；
5. `bench-m9.sh` 全套回归：A 102 / B 90 / C 101 / F 99 / G 98 /
   D 94 % 不得下降。

## 7. 实施顺序与排队状态

**P0（≈半天）→ P1（≈1–2 天）→ P2（≈1 天，仅当 c≥2000 为目标）→
P3（顺手）**。按用户决定（2026-12-29）：方案先存档，**开发延后**——
确认后按分支纪律在新分支开始。P1 对应 ISSUES 开放条目 #1
（超时 SQE 累积）；P2 对应重评估 user-guide 已记录的 reuseport 偏差。

**状态更新（会话 24）**：用户指示先处理 ISSUES 台账条目——**P1 已
落地**于 `perf/timeout-sqe-heartbeat`（先于草案顺序中的 P0；其为台账
中自包含的修复项）。P3 的 listener 注释项亦并入同分支落地。P0 /
P2 / 其余 P3 按原暂缓决定继续排队。
# 问题台账

> 🌐 **English** (default): [ISSUES](ISSUES.md) | 中文

> **纪律（用户定，2026-12-29）**：开发中发现的问题——**无论已
> 修复还是未修复**——都记录于此。本文件为权威跟踪台账，叙述性
> 内容见 [`PROGRESS.zh.md`](PROGRESS.zh.md) 会话记录。新条目在前。
> 状态：**已修复**（落地于某分支/会话）或**未修复**（暂缓——注明
> 原因/范畴）。

## 未修复

| 日期 | 问题 | 暂缓原因 | 详情 |
|------|------|----------|------|
| 2026-12-29 | 状态码类重试的上游健康计数：nginx 对除 403/404 外的所有类以 `NGX_PEER_FAILED` 释放对等（`ngx_http_upstream_next` → round-robin `fails++`——5xx 计入 `max_fails`），anginx 状态类重试路径对所有状态码类均 mark success（fails 清零） | 会话 19 vendor 核对时发现；完整保真需在两条重试路径做按类健康标记 + 审查送达路径计数对照 nginx finalize/keepalive 释放语义；仅多服务器 + 状态码标志 + `max_fails` 配置下可观测 | [会话 19](PROGRESS.zh.md) |

## 已修复

| 日期 | 问题 | 落地 | 详情 |
|------|------|------|------|
| 2026-12-29 | 流式回传部分写分支重提交时丢失已 take 的 `ProxySession`——上游 fd 流中被关，下一次写 CQE 在会话 expect 处 panic（worker 死亡；`proxy_streamed_large_response` 负载易感的根因——当前宿主机负载下 ~50%，A/B 证实先于本分支存在） | 分支 `fix/issues-roadmap-followup`（会话 19）——一行修复：重提交前恢复 `conn.proxy`（对照 ngx_writev_chain 拷贝循环跨短写保持上游状态）；回归测试 `proxy_stream_write_partial_keeps_session`（修复前失败） | [会话 19](PROGRESS.zh.md) |
| 2026-12-29 | 状态码类代理重试决策仅存在于缓冲 `Complete` 路径——开始流式转发的响应（头/体分次到达，常见情形）跳过该决策；nginx 在头解析完成时（`process_header` → `test_next`）、体转发前决策 | 分支 `fix/issues-roadmap-followup`（会话 19）——流式启动处（体达客户端前）同样执行该决策；回归测试 `proxy_streamed_status_retry` | [会话 19](PROGRESS.zh.md) |
| 2026-12-29 | proxy_pass 变量模板无 `?` 时：原始请求 args 被透传；nginx 变量分支无条件丢弃原始 args | 分支 `fix/issues-roadmap-followup`（会话 19）——按用户决策作为**有意偏差**了结：保留透传；记录于 `proxy.rs` build_proxy_request 注释 + 测试注释 + user-guide §8（新增行） | [会话 19](PROGRESS.zh.md) |
| 2026-12-29 | 多服务器 cached-error 重试：anginx 预算允许 N+1 次尝试，nginx 为 N 次（round-robin tried 掩码使每服务器每请求至多尝试一次；anginx 重试选择无 tried 掩码） | 分支 `fix/issues-roadmap-followup`（会话 19）——cached bump 门控于单服务器组（`proxy_cached_bump`：`peer_tries == 1`，预算检查与重试结转两处）；多服务器预算保持 N（轮询 ≈ tried 掩码）；回归测试 `proxy_retry_cached_bump_multi_server_never` | [会话 19](PROGRESS.zh.md) |
| 2026-12-29 | user-guide §8 偏差表（中英）称"无 priority_limit 限速" / "no priority_limit throttling"，但 priority_limit DoS 限速**已实现**——§7 正文、代码（`priority_budget` 初始化/递减/补充对照 ngx_http_v2.c:250/1990/3099）与测试 `priority_limit_dos_throttle` 均证实 | 分支 `fix/issues-roadmap-followup`（会话 19）——§8 行修正（中英）：priority_limit 已实现；PRIORITY 偏差重述为输出帧队列排序余留（nginx 另按 rank/rel_weight 排序输出帧队列——ngx_http_v2.h queue_frame；anginx 串行 h2 仅对等待队列排序） | [会话 19](PROGRESS.zh.md) |
| 2026-12-29 | `example/deploy.sh` 相对路径——证书/演示大文件写出 `example/` 外（相对仓库根 CWD 解析）；`set -e` 静默中止（stderr 被 `2>/dev/null` 吞掉） | 分支 `fix/example-demo-issues`（会话 17） | [会话 17](PROGRESS.zh.md) |
| 2026-12-29 | proxy_pass 变量 URI 模板把 location 尾部追加到求值后 URI 之后（`/var-uri/x` → `tag=demox`）；nginx 原样使用求值后 URI（`ngx_http_proxy_create_request` 变量分支） | 分支 `fix/example-demo-issues`（会话 17） | [会话 17](PROGRESS.zh.md) |
| 2026-12-29 | upstream 重试 cached 连接 bump 应用于所有重试类——单服务器组读超时被重试（一次客户端请求后端收到 2 次）；nginx 的 bump 门控于 `FT_ERROR` | 分支 `fix/example-demo-issues`（会话 17） | [会话 17](PROGRESS.zh.md) |
| 2026-12-29 | ROADMAP 内部对 h2 PRIORITY 表述矛盾：任务池 P2 #15 标"bandwidth allocation + priority_limit"已落地，远期 backlog 又称"优先级树带宽分配余留"——对照 vendor 澄清：priority_limit + 等待队列权重排序已落地；nginx 按 rank/rel_weight 对输出帧队列与等待队列排序，完整并发帧权重调度在串行 h2 代理架构下未复刻 | 分支 `fix/issues-roadmap-followup`（会话 18） | [会话 18](PROGRESS.zh.md) |
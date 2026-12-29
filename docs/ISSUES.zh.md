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
| 2026-12-29 | 状态码类代理重试决策仅存在于缓冲 `Complete` 路径——开始流式转发的响应（头/体分次到达，常见情形）跳过该决策；nginx 在头解析完成时（`process_header` → `test_next`）、体转发前决策 | 多服务器范畴；单服务器 demo 不可见 | [会话 17](PROGRESS.zh.md) |
| 2026-12-29 | proxy_pass 变量模板无 `?` 时：原始请求 args 被透传；nginx 变量分支无条件丢弃原始 args | 既有测试 `proxy_pass_variable_uri_args_passthrough` 编码了当前行为——需先做语义决策 | [会话 17](PROGRESS.zh.md) |
| 2026-12-29 | 多服务器 cached-error 重试：anginx 预算允许 N+1 次尝试，nginx 为 N 次（round-robin tried 掩码使每服务器每请求至多尝试一次；anginx 重试选择无 tried 掩码） | 多服务器范畴；单服务器 demo 不可见 | [会话 17](PROGRESS.zh.md) |

## 已修复

| 日期 | 问题 | 落地 | 详情 |
|------|------|------|------|
| 2026-12-29 | `example/deploy.sh` 相对路径——证书/演示大文件写出 `example/` 外（相对仓库根 CWD 解析）；`set -e` 静默中止（stderr 被 `2>/dev/null` 吞掉） | 分支 `fix/example-demo-issues`（会话 17） | [会话 17](PROGRESS.zh.md) |
| 2026-12-29 | proxy_pass 变量 URI 模板把 location 尾部追加到求值后 URI 之后（`/var-uri/x` → `tag=demox`）；nginx 原样使用求值后 URI（`ngx_http_proxy_create_request` 变量分支） | 分支 `fix/example-demo-issues`（会话 17） | [会话 17](PROGRESS.zh.md) |
| 2026-12-29 | upstream 重试 cached 连接 bump 应用于所有重试类——单服务器组读超时被重试（一次客户端请求后端收到 2 次）；nginx 的 bump 门控于 `FT_ERROR` | 分支 `fix/example-demo-issues`（会话 17） | [会话 17](PROGRESS.zh.md) |
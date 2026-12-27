//! ngx-core：基础设施层。
//!
//! 对照 nginx `src/core/`：
//! - buffer/chain（`ngx_buf_t` / `ngx_chain_t`）→ M1 实现 `buf` 模块
//! - 日志（`ngx_log.c`）→ M1 实现 `log` 模块
//! - 其他工具（对照 `src/core/` 杂项）
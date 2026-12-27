//! ngx-event：事件层。
//!
//! 对照 nginx `src/event/` 与 `src/os/unix/`：
//! - 事件循环：epoll → io_uring（M1 实现 `loop` 模块）
//! - 定时器（对照 `ngx_timer` 语义）→ M1
//! - 信号处理（对照 `ngx_signal.c`）→ M1
//! - 连接抽象（对照 `ngx_connection_t`）→ M2
//!
//! 仅支持 Linux（io_uring）。macOS 上编译本 crate 会失败，属预期行为。

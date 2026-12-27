//! ngx-event：事件层。
//!
//! 对照 nginx `src/event/` 与 `src/os/unix/`：
//! - [`ring`]：io_uring 事件循环（替代 nginx 的 epoll 循环，
//!   对照 `ngx_epoll`/`ngx_process_events` 的"收割-分发"模型）
//! - [`timer`]：定时器（对照 `ngx_add_timer`/`ngx_event_timer` 语义）
//! - [`signal`]：信号处理（对照 `src/os/unix/ngx_signal.c`）
//! - 连接抽象（对照 `ngx_connection_t`）→ M2
//!
//! **仅支持 Linux**（io_uring 为 Linux 专属内核特性）。

#[cfg(not(target_os = "linux"))]
compile_error!(
    "ngx-event 依赖 io_uring，仅支持 Linux。请在 colima VM 内构建/测试（见 docs/development.md）"
);

pub mod echo;
pub mod listener;
pub mod ring;
pub mod signal;
pub mod timer;

pub use echo::EchoServer;
pub use listener::Listener;
pub use ring::EventLoop;

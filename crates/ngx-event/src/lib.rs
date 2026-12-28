//! # ngx-event — the event layer
//!
//! Mirrors nginx `src/event/` and `src/os/unix/`:
//!
//! - [`ring`] — the io_uring event loop (replaces nginx's epoll loop;
//!   mirrors the harvest-and-dispatch model of `ngx_epoll` /
//!   `ngx_process_events`)
//! - [`listener`] — listening sockets (`ngx_create_listen` /
//!   `ngx_open_listen`)
//! - [`timer`] — timers (`ngx_add_timer` / `ngx_event_timer`
//!   semantics, implemented as per-task cancellable timeout SQEs)
//! - [`signal`] — signal handling via signalfd (`ngx_signal.c`)
//! - [`echo`] — a TCP echo server validating the whole framework
//!   (the connection abstraction counterpart of `ngx_connection_t`)
//!
//! **Linux only** (io_uring is a Linux-specific kernel feature).
//!
//! ## Minimal server skeleton
//!
//! ```no_run
//! use std::net::SocketAddr;
//! use ngx_event::EchoServer;
//!
//! let mut server = EchoServer::bind("0.0.0.0:8080".parse::<SocketAddr>().unwrap()).unwrap();
//! server.run().unwrap();
//! ```

#[cfg(not(target_os = "linux"))]
compile_error!(
    "ngx-event depends on io_uring and supports Linux only. Build/test on Linux (see docs/development.md)"
);

pub mod echo;
pub mod listener;
pub mod ring;
pub mod signal;
pub mod timer;

pub use echo::EchoServer;
pub use listener::Listener;
pub use ring::EventLoop;

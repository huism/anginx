//! # ngx-core — foundational utilities
//!
//! Base layer of the server, mirroring nginx `src/core/`:
//!
//! - [`buf`] — buffers and buffer chains (`ngx_buf_t` / `ngx_chain_t`)
//! - [`log`] — logging system (`ngx_log.c` / `ngx_log.h`)
//! - [`slab`] — cookie-based object slab (`ngx_slab` simplified)
//!
//! All modules here are pure logic and fully portable (no I/O, no
//! kernel interaction except through the [`log`] writer).
//!
//! ## Logging macros
//!
//! The crate re-exports nginx-style logging macros
//! ([`ngx_error!`], [`ngx_warn!`], [`ngx_notice!`], [`ngx_info!`],
//! [`ngx_debug!`]) that funnel into [`log::log`]. Each macro carries a
//! runnable example.

pub mod buf;
pub mod log;
pub mod slab;

/// Log one message at the given level.
///
/// Mirrors nginx's `ngx_log_error(level, log, ...)` macro. The level is
/// a [`log`] constant (`ERROR`, `WARN`, ...); messages below the
/// configured threshold are dropped.
///
/// See [`log::log`] for the underlying function and threshold rules.
#[macro_export]
macro_rules! ngx_log {
    ($level:expr, $($arg:tt)+) => {
        $crate::log::log($level, format_args!($($arg)+))
    };
}

/// Log at [`log::ERROR`] level.
///
/// ```
/// ngx_core::ngx_error!("disk usage at {}%", 90);
/// ```
#[macro_export]
macro_rules! ngx_error {
    ($($arg:tt)+) => { $crate::ngx_log!($crate::log::ERROR, $($arg)+) };
}

/// Log at [`log::WARN`] level.
///
/// ```
/// ngx_core::ngx_warn!("upstream {} is slow", "backend-1");
/// ```
#[macro_export]
macro_rules! ngx_warn {
    ($($arg:tt)+) => { $crate::ngx_log!($crate::log::WARN, $($arg)+) };
}

/// Log at [`log::NOTICE`] level.
///
/// ```
/// ngx_core::ngx_notice!("config reloaded");
/// ```
#[macro_export]
macro_rules! ngx_notice {
    ($($arg:tt)+) => { $crate::ngx_log!($crate::log::NOTICE, $($arg)+) };
}

/// Log at [`log::INFO`] level.
///
/// ```
/// ngx_core::ngx_info!("worker {} started", 3);
/// ```
#[macro_export]
macro_rules! ngx_info {
    ($($arg:tt)+) => { $crate::ngx_log!($crate::log::INFO, $($arg)+) };
}

/// Log at [`log::DEBUG`] level.
///
/// ```
/// ngx_core::ngx_debug!("parsed {} headers", 7);
/// ```
#[macro_export]
macro_rules! ngx_debug {
    ($($arg:tt)+) => { $crate::ngx_log!($crate::log::DEBUG, $($arg)+) };
}

#[cfg(test)]
mod tests {
    #[test]
    fn log_macros_compile_and_run() {
        // default logger (stderr, ERROR threshold): error is emitted, debug is filtered.
        // verifies only that nothing panics and macros expand correctly; output content is covered by the log-module pure-function tests.
        ngx_error!("test error {}", 42);
        ngx_debug!("filtered debug message");
    }
}

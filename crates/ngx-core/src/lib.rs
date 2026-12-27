//! ngx-core：基础设施层。
//!
//! 对照 nginx `src/core/`：
//! - [`buf`]：缓冲区与缓冲链（`ngx_buf_t` / `ngx_chain_t`）
//! - [`log`]：日志系统（`ngx_log.c` / `ngx_log.h`）
//! - 其他工具（对照 `src/core/` 杂项）按需添加

pub mod buf;
pub mod log;
pub mod slab;

/// 按级别输出一条日志，对照 `ngx_log_error(level, log, ...)` 宏。
#[macro_export]
macro_rules! ngx_log {
    ($level:expr, $($arg:tt)+) => {
        $crate::log::log($level, format_args!($($arg)+))
    };
}

/// 对照 nginx `ngx_log_error(NGX_LOG_ERR, ...)` 快捷宏。
#[macro_export]
macro_rules! ngx_error {
    ($($arg:tt)+) => { $crate::ngx_log!($crate::log::ERROR, $($arg)+) };
}

#[macro_export]
macro_rules! ngx_warn {
    ($($arg:tt)+) => { $crate::ngx_log!($crate::log::WARN, $($arg)+) };
}

#[macro_export]
macro_rules! ngx_notice {
    ($($arg:tt)+) => { $crate::ngx_log!($crate::log::NOTICE, $($arg)+) };
}

#[macro_export]
macro_rules! ngx_info {
    ($($arg:tt)+) => { $crate::ngx_log!($crate::log::INFO, $($arg)+) };
}

#[macro_export]
macro_rules! ngx_debug {
    ($($arg:tt)+) => { $crate::ngx_log!($crate::log::DEBUG, $($arg)+) };
}

#[cfg(test)]
mod tests {
    #[test]
    fn log_macros_compile_and_run() {
        // 默认 logger（stderr, ERROR 阈值）：error 会输出，debug 被过滤。
        // 仅验证不 panic 与宏展开正确；输出内容测试在 log 模块纯函数中覆盖。
        ngx_error!("test error {}", 42);
        ngx_debug!("filtered debug message");
    }
}

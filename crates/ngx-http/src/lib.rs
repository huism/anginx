//! ngx-http：HTTP 协议与模块层。
//!
//! 对照 nginx `src/http/`：
//! - [`parse`]：请求解析状态机（`ngx_http_parse.c`：请求行/头部，增量跨边界）
//! - [`uri`]：URI 归一化（`ngx_http_parse_complex_uri`：解码/折叠/合并斜杠）
//! - [`response`]：响应构造（状态行/头部/body）
//! - [`access_log`]：access log 行格式（`ngx_http_log_module`）
//! - [`chunked`]：chunked 传输编码解码（RFC 7230；上游响应解码）
//! - [`gzip`]：gzip 压缩决策与执行（`ngx_http_gzip_module`）
//! - [`http_date`]：HTTP 日期解析（`ngx_parse_time.c`）
//! - [`http_server`]：HTTP 连接处理（基于 ngx-event 框架，仅 Linux）
//! - 功能模块（static/proxy/...）→ M3-M5
//!
//! 调研参考：docs/research/nginx-http-parsing.md

pub mod access_log;
pub mod chunked;
pub mod config;
pub mod gzip;
pub mod h2;
pub mod http_date;
pub mod modules;
pub mod parse;
pub mod proxy;
pub mod response;
pub mod static_mod;
pub mod uri;

#[cfg(target_os = "linux")]
pub mod http_server;

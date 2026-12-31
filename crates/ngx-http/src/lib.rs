//! # ngx-http — the HTTP protocol and module layer
//!
//! Mirrors nginx `src/http/`:
//!
//! - [`parse`] — request parsing state machines (`ngx_http_parse.c`:
//!   request line / headers, incremental across buffer boundaries)
//! - [`uri`] — URI normalization (`ngx_http_parse_complex_uri`:
//!   decoding, dot-segment folding, slash merging)
//! - [`response`] — response construction (status line / headers / body)
//! - [`access_log`] — access log line formatting (`ngx_http_log_module`)
//! - [`chunked`] — chunked transfer coding (RFC 7230; upstream response
//!   decoding)
//! - [`gzip`] — gzip compression decisions and execution
//!   (`ngx_http_gzip_module`)
//! - [`http_date`] — HTTP date parsing/formatting (`ngx_parse_time.c`)
//! - [`config`] — configuration parsing (http/server/location scopes)
//! - [`modules`] — module registry and phase engine (the pluggable
//!   assembly counterpart of nginx's `ngx_modules[]`)
//! - [`static_mod`], [`proxy`] — static file serving and reverse
//!   proxying
//! - [`h2`] — HTTP/2 framing, HPACK, and connection logic
//! - [`http_server`] — the HTTP connection handler (built on ngx-event;
//!   Linux only)
//!
//! Research reference: docs/research/nginx-http-parsing.md
//!
//! ## Quick start (parsing)
//!
//! ```
//! use ngx_http::parse::{RequestLineParser, FeedResult};
//!
//! let mut p = RequestLineParser::new();
//! match p.feed(b"GET /index.html HTTP/1.1\r\n") {
//!     FeedResult::Complete(line) => assert_eq!(line.uri, b"/index.html"),
//!     _ => panic!("expected a complete request line"),
//! }
//! ```

pub mod access_log;
pub mod chunked;
pub mod config;
pub mod dns;
pub mod fastcgi;
pub mod gzip;
pub mod h2;
pub mod http_date;
pub mod modules;
pub mod parse;
pub mod proxy;
pub mod response;
pub mod static_mod;
pub mod uri;
pub mod variables;

#[cfg(target_os = "linux")]
pub mod http_server;

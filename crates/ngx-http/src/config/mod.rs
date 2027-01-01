//! HTTP configuration parsing: `Directive` tree → semantic config.
//!
//! Mirrors the http/server/location/listen/root/index directive
//! handling in nginx `src/http/ngx_http_core_module.c`.
//!
//! # Simplification decisions
//!
//! - `listen`: supports `port` and `host:port` (full ngx_listen
//!   semantics — unix sockets, default-port inheritance — not
//!   implemented)
//! - `server_name`: full match semantics implemented (exact > leading
//!   wildcard > trailing wildcard > regex > default); the
//!   `default_server` flag is honored (flagged server wins the
//!   per-address default; duplicates → EMERG, mirroring
//!   ngx_http.c:1305-1317)
//! - Unknown directives: **error at parse time** (mirrors nginx EMERG
//!   "unknown directive"; directives are dispatched through the
//!   module registry — removing a module makes its directives
//!   unknown, see modules/)
//!
//! # Module registry dispatch (mirrors ngx_conf_file + the
//! ngx_command_t registry)
//!
//! The directive loops at the http/server/location levels all dispatch
//! through [`ModuleRegistry::find_command`] to the owning module's
//! `apply_command`; structural blocks (server/location) are parsed
//! recursively by the core module. Custom-registry entry point:
//! [`parse_http_with`].

use std::time::Duration;

mod error;
mod http;
mod parse;
mod server;
mod types;

pub use error::ConfigError;
pub use http::HttpConfig;
pub(crate) use parse::{
    apply_concat_directive, apply_fastcgi_timeout, apply_gzip_directive, apply_proxy_timeout,
    apply_sub_filter_directive, first_arg, parse_access_log, parse_bool_flag, parse_error_page,
    parse_fastcgi_index, parse_fastcgi_param, parse_fastcgi_pass, parse_fastcgi_split_path_info,
    parse_listen, parse_location_with, parse_proxy_pass, parse_server_with, parse_size,
    parse_time_value, parse_try_files, parse_upstream,
};
pub use parse::{parse_http, parse_http_with};
pub use server::{
    match_wildcard_names, strip_host_port, CompiledRegex, LocationConfig, LocationKind,
    ServerConfig,
};
// Test-only consumer of the crate::config:: path; lib code reaches
// compile_regex within its own modules.
#[allow(unused_imports)]
pub(crate) use server::compile_regex;
pub(crate) use server::{server_name_regex, validate_server_names};
pub(crate) use types::{parse_ims_mode, parse_next_upstream_flag, parse_resolver_args};
pub use types::{
    AccessLogConfig, ConcatEffective, ConcatOverride, ErrorPageConfig, FastcgiConf, FastcgiTarget,
    FastcgiTimeoutOverride, GzipOverride, ImsMode, NextUpstreamPolicy, ProxyPassConfig,
    ProxyTimeoutOverride, ProxyTimeouts, ResolverConfig, ResolverServer, SubFilterEffective,
    SubFilterOverride, UpstreamAlgorithm, UpstreamConfig, UpstreamServer, DEFAULT_NEXT_UPSTREAM,
    DEFAULT_PROXY_TIMEOUT, FT_ERROR, FT_HTTP_403, FT_HTTP_404, FT_HTTP_429, FT_HTTP_500,
    FT_HTTP_502, FT_HTTP_503, FT_HTTP_504, FT_INVALID_HEADER, FT_NON_IDEMPOTENT, FT_TIMEOUT,
};
// No in-crate consumer of the crate::config:: path (parse_resolver_address
// is used within types only); kept for surface stability.
#[allow(unused_imports)]
pub(crate) use types::parse_resolver_address;

/// Mirrors nginx's compile-time defaults (prefix/html, index.html,
/// default_type).
pub const DEFAULT_ROOT: &str = "html";
pub const DEFAULT_INDEX: &str = "index.html";
/// Mirrors nginx's `client_max_body_size` default of 1m.
pub const DEFAULT_CLIENT_MAX_BODY_SIZE: u64 = 1024 * 1024;

/// `keepalive_timeout` default (mirrors nginx
/// NGX_HTTP_KEEPALIVE_TIMEOUT = 75s; idle keepalive connections are
/// closed on timeout)
pub const DEFAULT_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(75);

/// `client_header_timeout` default (mirrors the merge default
/// 60000ms — ngx_http_core_module.c:3496-3497; the request-line /
/// header wait window before the connection is closed)
pub const DEFAULT_CLIENT_HEADER_TIMEOUT: Duration = Duration::from_secs(60);

/// `max_ranges` default (mirrors the merge default
/// NGX_MAX_INT32_VALUE — effectively unlimited;
/// ngx_http_core_module.c:3811-3812)
pub const DEFAULT_MAX_RANGES: u64 = i32::MAX as u64;

#[cfg(test)]
mod tests;

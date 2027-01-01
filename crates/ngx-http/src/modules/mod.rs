//! Module facility: module registry + directive registry + phase engine.
//!
//! nginx's core strength is **module plug-in architecture** — features
//! are organized as modules that can be freely assembled and added or
//! removed. This facility replicates that system (correspondence):
//!
//! | nginx | this project |
//! |---|---|
//! | `ngx_module_t` (src/core/ngx_module.h) | [`HttpModule`] trait |
//! | `ngx_http_module_t` (src/http/ngx_http_module.h, create/merge conf callbacks) | [`HttpModule`] (conf merge semantics carried by module free functions, see the deviation notes in docs/modules.md) |
//! | `ngx_command_t` registry (name + conf context + set function) | [`CommandDef`] (name + contexts) + [`HttpModule::apply_command`] |
//! | phase engine `NGX_HTTP_*_PHASE` (src/http/ngx_http_request.c) | [`Phase`] + [`PhaseHandlers`] (Request/Filter/Log categories) |
//! | `ngx_modules[]` (generated at build time by auto/modules) | [`ModuleRegistry`] + [`default_modules`] (explicit assembly) |
//! | `void*` conf slot + conf_offset | typed conf fields (Rust type-system equivalent; [`HttpConfig::module_kv`] provides an extension slot for custom modules — deviation recorded in docs/modules.md) |
//!
//! **Assembly and add/remove semantics**: the registry composition
//! determines the available directives and phase behavior —
//! - removing a module → its directives become unknown directives
//!   (config-time error, cf. nginx EMERG "unknown directive") + its
//!   phase handlers disappear (cf. the build-time
//!   `--without-http_proxy_module`)
//! - adding a module → implement [`HttpModule`] and add it to the
//!   registry (see the writing guide in docs/modules.md)
//! - CONTENT-phase handlers run in registry order (cf. ngx_modules[]
//!   order deciding same-phase handler order): proxy before static —
//!   when proxy is unconfigured it declines, static is the fallback

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ngx_conf::Directive;

use crate::config::{
    AccessLogConfig, CompiledRegex, ConcatOverride, ConfigError, ErrorPageConfig, GzipOverride,
    HttpConfig, LocationConfig, LocationKind, ProxyPassConfig, ProxyTimeoutOverride, ProxyTimeouts,
    ServerConfig, SubFilterOverride, UpstreamConfig,
};
use crate::parse::ParsedRequest;
use crate::response::HttpResponse;

// ---------------------------------------------------------------------------
// directive registry entry (cf. the ngx_command_t subset: name + context)
// ---------------------------------------------------------------------------

/// Directive application context (mirrors NGX_HTTP_MAIN_CONF /
/// NGX_HTTP_SRV_CONF / NGX_HTTP_LOC_CONF).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmdContext {
    /// http block (NGX_HTTP_MAIN_CONF)
    Http,
    /// server block (NGX_HTTP_SRV_CONF)
    Server,
    /// location block (NGX_HTTP_LOC_CONF)
    Location,
}

/// Directive definition (the name + type-context subset of
/// `ngx_command_t`; the set function lives in
/// [`HttpModule::apply_command`]).
#[derive(Debug, Clone, Copy)]
pub struct CommandDef {
    /// Directive name.
    pub name: &'static str,
    /// Application contexts (may be several).
    pub contexts: &'static [CmdContext],
}

// ---------------------------------------------------------------------------
// phase engine (cf. the phase subset of ngx_http_core_phase_engine)
// ---------------------------------------------------------------------------

/// Request processing phases (the meaningful subset of
/// `NGX_HTTP_*_PHASE`; POST_READ/SERVER_REWRITE/FIND_CONFIG/REWRITE/
/// PRECONTENT/POST_ACCESS are not implemented — deviation recorded
/// in docs/modules.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// NGX_HTTP_PREACCESS_PHASE (try_files per ngx_http_try_files_module)
    PreAccess,
    /// NGX_HTTP_ACCESS_PHASE (access control — no built-in module
    /// currently; an extension point for custom modules)
    Access,
    /// NGX_HTTP_CONTENT_PHASE (proxy/static per ngx_http_proxy_module /
    /// ngx_http_static_module; registry order decides same-phase
    /// priority)
    Content,
}

/// Proxy plan (the data-plane handoff from the proxy module to
/// http_server: the module decides "proxy where", the transport
/// layer (io_uring state machine) executes — mirroring the
/// decision/execution split between ngx_http_proxy_module and
/// ngx_http_upstream).
#[derive(Debug, Clone)]
pub struct ProxyPlan {
    /// Parsed proxy_pass result.
    pub pass: ProxyPassConfig,
    /// Upstream URI (after location prefix replacement).
    pub upstream_uri: Vec<u8>,
    /// Merged timeout triple.
    pub timeouts: ProxyTimeouts,
    /// Resolved retry policy (mirrors the
    /// ngx_http_upstream_next_upstream decision inputs —
    /// proxy_next_upstream/_tries/_timeout merged).
    pub retry: crate::config::NextUpstreamPolicy,
}

/// Async FastCGI relay plan (produced by the fastcgi module; executed
/// by the http_server pipeline — cf. the proxy module's
/// decision/execution separation).
#[derive(Debug, Clone)]
pub struct FastcgiPlan {
    /// Responder target ("host:port" — config-time validated IP
    /// literal).
    pub target: String,
    /// Parameter list (standard CGI set + user `fastcgi_param`
    /// entries, in order).
    pub params: Vec<(String, String)>,
    /// Resolved phase timeouts (the `fastcgi_*_timeout` directives —
    /// unset phases keep the 60s default; cf. the proxy plan).
    pub timeouts: ProxyTimeouts,
    /// Keep the responder connection alive after the response (the
    /// `fastcgi_keep_conn` directive — cf. the vendor's keep_conn
    /// conf flag); together with the connection pool this enables
    /// reuse across requests.
    pub keep_conn: bool,
}

/// Phase handler output (the NGX_DECLINED/NGX_OK/NGX_ERROR/NGX_DONE
/// subset of `ngx_http_phase_handler_t` return values).
#[derive(Debug)]
pub enum PhaseOutcome {
    /// NGX_DECLINED: pass to the following handler/phase.
    Next,
    /// NGX_OK: terminating response (try_files hit/fallback etc.).
    Response(HttpResponse),
    /// Async upstream relay (produced by the proxy module; executed
    /// by the http_server pipeline).
    Proxy(ProxyPlan),
    /// Async FastCGI relay (produced by the fastcgi module; executed
    /// by the http_server pipeline).
    Fastcgi(FastcgiPlan),
}

/// Request phase handler context (an immutable view within one
/// request cycle).
pub struct PhaseCtx<'a> {
    /// Parsed request.
    pub req: &'a ParsedRequest,
    /// Normalized URI path.
    pub normalized: &'a [u8],
    /// http-level configuration.
    pub http: &'a crate::config::HttpConfig,
    /// Matched server.
    pub server: &'a ServerConfig,
    /// Matched location (`None` when absent — main-location
    /// semantics).
    pub loc: Option<&'a LocationConfig>,
    /// Keepalive intent.
    pub keep_alive: bool,
    /// Client address string (variable layer `$remote_addr` — cf.
    /// r->connection->addr_text of ngx_http_variable_remote_addr).
    pub remote_addr: &'a str,
    /// Effective root (after core inheritance resolution — borrowed
    /// zero-copy; the config outlives the request cycle, cf. the
    /// nginx loc_conf pointer semantics).
    pub root: &'a Path,
    /// Effective index (borrowed zero-copy).
    pub index: &'a [String],
    /// Effective etag.
    pub etag: bool,
    /// Effective autoindex.
    pub autoindex: bool,
}

/// Request phase handler (PreAccess/Access/Content).
pub type RequestHandler = fn(&PhaseCtx<'_>) -> PhaseOutcome;

/// Response filter context (request-level information visible to the
/// ngx_http_output_filter chain: transforms like gzip need
/// method/accept-encoding/tiered conf).
pub struct FilterCtx<'a> {
    /// Parsed request.
    pub req: &'a ParsedRequest,
    /// http-level configuration.
    pub http: &'a HttpConfig,
    /// Matched server.
    pub server: &'a ServerConfig,
    /// Matched location.
    pub loc: Option<&'a LocationConfig>,
}

/// Response filter (the ngx_http_output_filter chain — response
/// transforms like gzip; executed in registry order, modifying the
/// response in place).
pub type FilterHandler = fn(&FilterCtx<'_>, &mut HttpResponse);

/// LOG-phase handler context (per NGX_HTTP_LOG_PHASE: recorded after
/// the response is finalized).
pub struct LogCtx<'a> {
    /// Parsed request.
    pub req: &'a ParsedRequest,
    /// Finalized response.
    pub resp: &'a HttpResponse,
    /// Client address.
    pub remote_addr: &'a str,
    /// Current Unix seconds.
    pub now_secs: u64,
    /// http-level configuration (modules pull their own conf).
    pub http: &'a crate::config::HttpConfig,
}

/// LOG-phase handler: Some(line) / None (not recorded — module
/// unconfigured).
pub type LogHandler = fn(&LogCtx<'_>) -> Option<String>;

/// Per-module phase handler table (mirrors nginx `ngx_phase_t phases[]`
/// plus the output-filter and log chains).
pub struct PhaseHandlers {
    /// Request-phase handlers (within a phase, registry order applies)
    pub request: &'static [(Phase, RequestHandler)],
    /// Response output-filter chain
    pub filter: &'static [FilterHandler],
    /// LOG-phase handlers (the first `Some` wins)
    pub log: &'static [LogHandler],
}

/// Empty handler table (const).
pub const NO_HANDLERS: PhaseHandlers = PhaseHandlers {
    request: &[],
    filter: &[],
    log: &[],
};

// ---------------------------------------------------------------------------
// config scope (the write target of apply_command)
// ---------------------------------------------------------------------------

/// `http`-level config scope: a mutable view over the `parse_http`
/// accumulator.
pub struct HttpScope<'a> {
    pub servers: &'a mut Vec<ServerConfig>,
    pub access_log: &'a mut Option<AccessLogConfig>,
    /// `log_format` definitions (accumulated at http level —
    /// mirrors ngx_http_log_module's format hash)
    pub log_formats: &'a mut Vec<(String, crate::access_log::LogFormat)>,
    pub error_pages: &'a mut Vec<ErrorPageConfig>,
    pub client_max_body_size: &'a mut u64,
    pub gzip_over: &'a mut GzipOverride,
    pub upstreams: &'a mut Vec<UpstreamConfig>,
    /// Extension slot for custom modules (key/value pairs; a
    /// stand-in for nginx's `void *` conf pointer — see the
    /// deviation note in docs/modules.md)
    pub module_kv: &'a mut Vec<(String, String)>,
    /// `keepalive_timeout` (accumulated at http level)
    pub keepalive_timeout: &'a mut Option<std::time::Duration>,
    /// `client_header_timeout` (accumulated at http level)
    pub client_header_timeout: &'a mut Option<std::time::Duration>,
    /// `sendfile` three-level accumulation (cf. ngx_http_core_module;
    /// splice zero-copy gate)
    pub sendfile: &'a mut Option<bool>,
    /// `proxy_intercept_errors` three-level accumulation (cf.
    /// ngx_http_proxy_module; default off)
    pub proxy_intercept_errors: &'a mut Option<bool>,
    /// `sub_filter` override (accumulated at http level — mirrors
    /// `ngx_http_sub_filter_module`)
    pub sub_filter_over: &'a mut SubFilterOverride,
    /// `if_modified_since` (accumulated at http/main level)
    pub if_modified_since: &'a mut crate::config::ImsMode,
    /// `resolver` (accumulated at http/main level; duplicate
    /// directive → error, mirroring ngx_http_core_resolver)
    pub resolver: &'a mut Option<crate::config::ResolverConfig>,
    /// `resolver_timeout` (accumulated at http level)
    pub resolver_timeout: &'a mut Option<std::time::Duration>,
    /// `max_ranges` (accumulated at http level; default
    /// DEFAULT_MAX_RANGES)
    pub max_ranges: &'a mut u64,
    /// `proxy_next_upstream` FT bitmask (accumulated at http level;
    /// default error|timeout)
    pub next_upstream: &'a mut u32,
    /// `proxy_next_upstream_tries` (accumulated at http level)
    pub next_upstream_tries: &'a mut u32,
    /// `proxy_next_upstream_timeout` (accumulated at http level)
    pub next_upstream_timeout: &'a mut std::time::Duration,
}

/// `server`-level config scope: a mutable view over the
/// `parse_server` accumulator.
pub struct ServerScope<'a> {
    pub listen: &'a mut Option<(std::net::SocketAddr, bool)>,
    /// `listen ... reuseport` flag (server level)
    pub reuseport: &'a mut bool,
    pub ssl_certificate: &'a mut Option<PathBuf>,
    pub ssl_certificate_key: &'a mut Option<PathBuf>,
    pub server_name: &'a mut Vec<String>,
    pub root: &'a mut Option<PathBuf>,
    pub index: &'a mut Option<Vec<String>>,
    pub etag: &'a mut bool,
    pub autoindex: &'a mut bool,
    pub error_pages: &'a mut Option<Vec<ErrorPageConfig>>,
    pub client_max_body_size: &'a mut Option<u64>,
    pub gzip_over: &'a mut GzipOverride,
    pub proxy_pass: &'a mut Option<ProxyPassConfig>,
    /// FastCGI accumulation (`fastcgi_pass` / `fastcgi_param`, server
    /// level — cf. ngx_http_fastcgi_module NGX_HTTP_SRV_CONF)
    pub fastcgi: &'a mut crate::config::FastcgiConf,
    pub proxy_timeout: &'a mut ProxyTimeoutOverride,
    pub locations: &'a mut Vec<LocationConfig>,
    /// `keepalive_timeout` (server-level override)
    pub keepalive_timeout: &'a mut Option<std::time::Duration>,
    /// `client_header_timeout` (server-level override)
    pub client_header_timeout: &'a mut Option<std::time::Duration>,
    /// `sendfile` three-level accumulation (cf. ngx_http_core_module;
    /// splice zero-copy gate)
    pub sendfile: &'a mut Option<bool>,
    /// `proxy_intercept_errors` three-level accumulation (cf.
    /// ngx_http_proxy_module; default off)
    pub proxy_intercept_errors: &'a mut Option<bool>,
    /// `sub_filter` override (server level)
    pub sub_filter_over: &'a mut SubFilterOverride,
    /// `if_modified_since` override (server level)
    pub if_modified_since: &'a mut Option<crate::config::ImsMode>,
    /// `resolver` override (server level)
    pub resolver: &'a mut Option<crate::config::ResolverConfig>,
    /// `resolver_timeout` override (server level)
    pub resolver_timeout: &'a mut Option<std::time::Duration>,
    /// `max_ranges` override (server level)
    pub max_ranges: &'a mut Option<u64>,
    /// `default_server` flag of server_name (server level)
    pub default_server: &'a mut bool,
    /// `proxy_next_upstream` override (server level)
    pub next_upstream: &'a mut Option<u32>,
    /// `proxy_next_upstream_tries` override (server level)
    pub next_upstream_tries: &'a mut Option<u32>,
    /// `proxy_next_upstream_timeout` override (server level)
    pub next_upstream_timeout: &'a mut Option<std::time::Duration>,
}

/// `location`-level config scope (structural fields are pre-filled by
/// the location parser; directives write into the in-block
/// accumulator).
pub struct LocationScope<'a> {
    /// Match kind (pre-filled)
    pub kind: LocationKind,
    /// Pattern text (pre-filled)
    pub prefix: String,
    /// Compiled regex (pre-filled)
    pub regex: Option<CompiledRegex>,
    pub root: &'a mut Option<PathBuf>,
    pub index: &'a mut Option<Vec<String>>,
    pub etag: &'a mut Option<bool>,
    pub autoindex: &'a mut Option<bool>,
    pub error_pages: &'a mut Option<Vec<ErrorPageConfig>>,
    pub client_max_body_size: &'a mut Option<u64>,
    pub alias: &'a mut Option<PathBuf>,
    pub try_files: &'a mut Option<Vec<String>>,
    pub gzip_over: &'a mut GzipOverride,
    pub proxy_pass: &'a mut Option<ProxyPassConfig>,
    /// FastCGI accumulation (`fastcgi_pass` / `fastcgi_param`, location
    /// level — cf. ngx_http_fastcgi_module NGX_HTTP_LOC_CONF)
    pub fastcgi: &'a mut crate::config::FastcgiConf,
    pub proxy_timeout: &'a mut ProxyTimeoutOverride,
    /// `keepalive_timeout` (location-level override)
    pub keepalive_timeout: &'a mut Option<std::time::Duration>,
    /// `client_header_timeout` (location-level override)
    pub client_header_timeout: &'a mut Option<std::time::Duration>,
    /// `sendfile` three-level accumulation (cf. ngx_http_core_module;
    /// splice zero-copy gate)
    pub sendfile: &'a mut Option<bool>,
    /// `proxy_intercept_errors` three-level accumulation (cf.
    /// ngx_http_proxy_module; default off)
    pub proxy_intercept_errors: &'a mut Option<bool>,
    /// `sub_filter` override (location level)
    pub sub_filter_over: &'a mut SubFilterOverride,
    /// `concat` directive group (location level — mirrors
    /// `ngx_http_concat_module`)
    pub concat_over: &'a mut ConcatOverride,
    /// `if_modified_since` override (location level)
    pub if_modified_since: &'a mut Option<crate::config::ImsMode>,
    /// `resolver` override (location level)
    pub resolver: &'a mut Option<crate::config::ResolverConfig>,
    /// `resolver_timeout` override (location level)
    pub resolver_timeout: &'a mut Option<std::time::Duration>,
    /// `max_ranges` override (location level)
    pub max_ranges: &'a mut Option<u64>,
    /// `proxy_next_upstream` override (location level)
    pub next_upstream: &'a mut Option<u32>,
    /// `proxy_next_upstream_tries` override (location level)
    pub next_upstream_tries: &'a mut Option<u32>,
    /// `proxy_next_upstream_timeout` override (location level)
    pub next_upstream_timeout: &'a mut Option<std::time::Duration>,
}

/// Directive scope handle (an `apply_command` argument: exactly one
/// level is `Some`, matching the directive's context).
pub struct ScopeMut<'a> {
    /// http-level handle (`CmdContext::Http`)
    pub http: Option<HttpScope<'a>>,
    /// server-level handle (`CmdContext::Server`)
    pub server: Option<ServerScope<'a>>,
    /// location-level handle (`CmdContext::Location`)
    pub location: Option<LocationScope<'a>>,
}

impl<'a> ScopeMut<'a> {
    /// Build a handle carrying only the http-level scope.
    pub fn http(s: HttpScope<'a>) -> Self {
        ScopeMut {
            http: Some(s),
            server: None,
            location: None,
        }
    }
    /// Build a handle carrying only the server-level scope.
    pub fn server(s: ServerScope<'a>) -> Self {
        ScopeMut {
            http: None,
            server: Some(s),
            location: None,
        }
    }
    /// Build a handle carrying only the location-level scope.
    pub fn location(s: LocationScope<'a>) -> Self {
        ScopeMut {
            http: None,
            server: None,
            location: Some(s),
        }
    }
}

// ---------------------------------------------------------------------------
// module trait (cf. ngx_module_t + ngx_http_module_t)
// ---------------------------------------------------------------------------

/// An HTTP module. Merges nginx's `ngx_module_t` (type
/// `NGX_HTTP_MODULE`) and `ngx_http_module_t`: nginx spreads the
/// command table, phase handlers and conf callbacks across two
/// structs, while this project collapses them into a single trait —
/// see the deviation note in docs/modules.md.
pub trait HttpModule: Send + Sync {
    /// Module name (mirrors `ngx_module_t.name`, e.g.
    /// `"http_proxy_module"`).
    fn name(&self) -> &'static str;

    /// Owned directive table (mirrors `ngx_command_t commands[]`;
    /// empty = the module defines no directives).
    fn commands(&self) -> &'static [CommandDef] {
        &[]
    }

    /// Phase handler table (mirrors `ngx_phase_t phases[]` plus the
    /// filter/log chains).
    fn phase_handlers(&self) -> &'static PhaseHandlers {
        &NO_HANDLERS
    }

    /// Apply one directive (mirrors the `set` function of
    /// `ngx_command_t`). A module should only receive directives it
    /// declared via `commands()`; the scope level is determined by
    /// the directive context; `reg` lets block directives
    /// (server/location) parse recursively.
    fn apply_command(
        &self,
        d: &Directive,
        scope: &mut ScopeMut<'_>,
        reg: &ModuleRegistry,
    ) -> Result<(), ConfigError>;

    /// Whether this module accepts any HTTP method for the given
    /// location (mirrors the method check during handler dispatch:
    /// proxy accepts any method; static only GET/HEAD — otherwise
    /// the core layer answers 405). See the aggregate query
    /// [`ModuleRegistry::accepts_any_method_for`].
    fn accepts_any_method_for(
        &self,
        _server: &ServerConfig,
        _loc: Option<&LocationConfig>,
    ) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// module registry (cf. ngx_modules[])
// ---------------------------------------------------------------------------

/// Module registry: assembly order defines handler execution order
/// within each phase (mirrors `ngx_modules[]`, whose order — generated
/// by `auto/modules` — determines phase handler sequencing). It is
/// `Clone` because the h2 proxy stream task's LOG phase holds a
/// reference (modules are shared via `Arc`).
#[derive(Default, Clone)]
pub struct ModuleRegistry {
    modules: Vec<Arc<dyn HttpModule>>,
}

impl ModuleRegistry {
    /// Build a registry from the given module list (order preserved).
    pub fn new(modules: Vec<Arc<dyn HttpModule>>) -> Self {
        ModuleRegistry { modules }
    }

    /// The module list (read-only).
    pub fn modules(&self) -> &[Arc<dyn HttpModule>] {
        &self.modules
    }

    /// Directive lookup (mirrors `ngx_conf_file` dispatching against
    /// the `ngx_command_t` registry): returns the owning module whose
    /// declared command matches the name and context.
    pub fn find_command(&self, name: &str, ctx: CmdContext) -> Option<&dyn HttpModule> {
        self.modules.iter().find_map(|m| {
            m.commands()
                .iter()
                .any(|c| c.name == name && c.contexts.contains(&ctx))
                .then_some(m.as_ref())
        })
    }

    /// Handlers for a request phase, in registry order.
    pub fn request_handlers(&self, phase: Phase) -> Vec<&dyn HttpModule> {
        self.modules
            .iter()
            .filter(|m| m.phase_handlers().request.iter().any(|(p, _)| *p == phase))
            .map(|m| m.as_ref())
            .collect()
    }

    /// The response output-filter chain, in registry order.
    pub fn filter_chain(&self) -> Vec<FilterHandler> {
        self.modules
            .iter()
            .flat_map(|m| m.phase_handlers().filter.iter().copied())
            .collect()
    }

    /// LOG-phase handlers, in registry order (the first `Some` wins).
    pub fn log_handlers(&self) -> Vec<LogHandler> {
        self.modules
            .iter()
            .flat_map(|m| m.phase_handlers().log.iter().copied())
            .collect()
    }

    /// Whether any module accepts arbitrary methods for this
    /// location (aggregate of the handler-dispatch method check —
    /// true when a proxy module is registered and the location has
    /// `proxy_pass` configured).
    pub fn accepts_any_method_for(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> bool {
        self.modules
            .iter()
            .any(|m| m.accepts_any_method_for(server, loc))
    }

    /// Look up a module by name (for tests and custom assembly).
    pub fn get(&self, name: &str) -> Option<&dyn HttpModule> {
        self.modules
            .iter()
            .find(|m| m.name() == name)
            .map(|m| m.as_ref())
    }

    /// Run a request phase (registry order; the first non-`Next`
    /// outcome wins — mirrors the phase engine's handler chain where
    /// `NGX_DECLINED` means "next handler").
    pub fn run_phase(&self, phase: Phase, ctx: &PhaseCtx<'_>) -> PhaseOutcome {
        for m in &self.modules {
            for (p, h) in m.phase_handlers().request {
                if *p == phase {
                    let out = h(ctx);
                    if !matches!(out, PhaseOutcome::Next) {
                        return out;
                    }
                }
            }
        }
        PhaseOutcome::Next
    }

    /// Run the response output-filter chain (registry order,
    /// in-place mutation — mirrors the `ngx_http_output_filter`
    /// chain).
    pub fn run_filters(&self, ctx: &FilterCtx<'_>, resp: &mut HttpResponse) {
        for m in &self.modules {
            for f in m.phase_handlers().filter {
                f(ctx, resp);
            }
        }
    }

    /// Run the LOG phase (registry order; the first `Some` wins —
    /// mirrors the `NGX_HTTP_LOG_PHASE` handler chain).
    pub fn run_log(&self, ctx: &LogCtx<'_>) -> Option<String> {
        for m in &self.modules {
            for h in m.phase_handlers().log {
                if let Some(line) = h(ctx) {
                    return Some(line);
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// request-parsing helpers (reused by module handlers; semantics migrated from http_server)
// ---------------------------------------------------------------------------

/// Collect the fields needed to build a `StaticRequest` from an
/// already-parsed request (shared by the static/try_files modules —
/// mirrors the `r->...` field gathering in `ngx_http_static_module`).
pub fn static_request_of<'a>(
    ctx: &PhaseCtx<'a>,
    version: crate::parse::HttpVersion,
) -> crate::static_mod::StaticRequest<'a> {
    crate::static_mod::StaticRequest {
        method: ctx.req.line.method,
        version,
        keep_alive: ctx.keep_alive,
        etag_enabled: ctx.etag,
        autoindex: ctx.autoindex,
        ims_mode: ctx.http.effective_ims(ctx.server, ctx.loc),
        max_ranges: ctx.http.effective_max_ranges(ctx.server, ctx.loc),
        args: ctx.req.line.args.as_deref(),
        range: ctx.req.header("range"),
        if_modified_since: ctx.req.header("if-modified-since"),
        if_none_match: ctx.req.header("if-none-match"),
        if_match: ctx.req.header("if-match"),
        if_unmodified_since: ctx.req.header("if-unmodified-since"),
    }
}

/// Map a URI to a filesystem path (root/alias dual paths — mirrors
/// `ngx_http_map_uri_to_path`).
pub fn map_uri_path(loc: Option<&LocationConfig>, root: &Path, uri: &[u8]) -> Option<PathBuf> {
    if let Some(l) = loc {
        if let Some(alias) = &l.alias {
            // regex location: $1..$9 capture expansion (cf. the static handler, same source)
            return Some(
                if matches!(
                    l.kind,
                    LocationKind::Regex | LocationKind::RegexCaseInsensitive
                ) {
                    crate::static_mod::expand_alias_captures(alias, l.regex.as_ref(), uri)
                } else {
                    crate::static_mod::map_alias_path(alias, uri, l.prefix.len())
                },
            );
        }
    }
    crate::static_mod::map_uri_to_path(root, uri)
}

mod access_log;
mod concat;
mod core;
mod fastcgi;
mod gzip;
mod proxy;
mod ssl;
mod r#static;
mod sub_filter;
mod try_files;

#[cfg(test)]
mod testkit;

pub use access_log::AccessLogModule;
pub use concat::ConcatModule;
pub use core::CoreModule;
pub use fastcgi::FastcgiModule;
pub use gzip::GzipModule;
pub use proxy::ProxyModule;
pub use r#static::StaticModule;
pub use ssl::SslModule;
pub use sub_filter::SubFilterModule;
pub use try_files::TryFilesModule;

// ---------------------------------------------------------------------------
// assembly (cf. auto/modules generating ngx_modules[])
// ---------------------------------------------------------------------------

/// The default module assembly, following the order nginx's build
/// system generates for `ngx_modules[]` (`auto/modules`). For custom
/// assembly, build a `Vec<Arc<dyn HttpModule>>` and pass it to
/// [`ModuleRegistry::new`] — adding or removing modules changes the
/// available directives and phase behavior.
///
/// ```
/// use ngx_http::modules::default_modules;
///
/// let mods = default_modules();
/// let names: Vec<&str> = mods.iter().map(|m| m.name()).collect();
/// assert!(names.contains(&"proxy"));
/// assert!(names.contains(&"static"));
/// ```
pub fn default_modules() -> Vec<Arc<dyn HttpModule>> {
    vec![
        Arc::new(CoreModule),
        Arc::new(SslModule),
        Arc::new(AccessLogModule),
        Arc::new(SubFilterModule), // filter order before gzip (replacement acts on the uncompressed body)
        Arc::new(GzipModule),
        Arc::new(TryFilesModule),
        Arc::new(ProxyModule), // CONTENT before static (fallback-order contract)
        Arc::new(FastcgiModule), // CONTENT before static (fastcgi locations claim)
        Arc::new(ConcatModule), // CONTENT before static (concat hit delivers merged)
        Arc::new(StaticModule),
    ]
}

/// The default registry instance (the assembly `HttpServer` uses by
/// default; mirrors nginx's global `ngx_modules[]` array).
pub fn default_registry() -> ModuleRegistry {
    ModuleRegistry::new(default_modules())
}

// ---------------------------------------------------------------------------
// unit tests (direct tests of the filter/LOG handlers — constructing FilterCtx/LogCtx, no network)
// ---------------------------------------------------------------------------

#[cfg(test)]
// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    /// Default registry: modules complete, order contract (proxy
    /// before static — CONTENT-phase fallback semantics), directive
    /// ownership correct.
    #[test]
    fn default_registry_contract() {
        let reg = ModuleRegistry::new(default_modules());
        let names: Vec<&str> = reg.modules().iter().map(|m| m.name()).collect();
        // cf. the nginx module set (this project embeds seven modules)
        assert!(names.contains(&"core"), "{:?}", names);
        assert!(names.contains(&"static"), "{:?}", names);
        assert!(names.contains(&"proxy"), "{:?}", names);
        assert!(names.contains(&"gzip"), "{:?}", names);
        assert!(names.contains(&"try_files"), "{:?}", names);
        assert!(names.contains(&"access_log"), "{:?}", names);
        assert!(names.contains(&"ssl"), "{:?}", names);
        // CONTENT order: proxy before static (static as fallback)
        let pi = names.iter().position(|n| *n == "proxy").unwrap();
        let si = names.iter().position(|n| *n == "static").unwrap();
        assert!(
            pi < si,
            "proxy 须先于 static（对照 ngx_modules[] 顺序契约）"
        );
    }

    #[test]
    fn command_lookup_by_context() {
        let reg = ModuleRegistry::new(default_modules());
        // proxy_pass: server + location level
        assert!(reg.find_command("proxy_pass", CmdContext::Server).is_some());
        assert!(reg
            .find_command("proxy_pass", CmdContext::Location)
            .is_some());
        assert!(reg.find_command("proxy_pass", CmdContext::Http).is_none());
        // try_files: location only
        assert!(reg
            .find_command("try_files", CmdContext::Location)
            .is_some());
        assert!(reg.find_command("try_files", CmdContext::Server).is_none());
        // access_log: http only
        assert!(reg.find_command("access_log", CmdContext::Http).is_some());
        assert!(reg.find_command("access_log", CmdContext::Server).is_none());
        // gzip directive group: three levels
        for ctx in [CmdContext::Http, CmdContext::Server, CmdContext::Location] {
            assert!(reg.find_command("gzip_types", ctx).is_some(), "{:?}", ctx);
        }
        // sub_filter directive group: three levels
        for cmd in ["sub_filter", "sub_filter_types", "sub_filter_once"] {
            for ctx in [CmdContext::Http, CmdContext::Server, CmdContext::Location] {
                assert!(reg.find_command(cmd, ctx).is_some(), "{:?} {:?}", cmd, ctx);
            }
        }
        // unknown directive
        assert!(reg
            .find_command("no_such_directive", CmdContext::Http)
            .is_none());
    }

    #[test]
    fn phase_handler_ordering() {
        let reg = ModuleRegistry::new(default_modules());
        // PREACCESS: try_files
        let pre = reg.request_handlers(Phase::PreAccess);
        assert_eq!(pre.len(), 1);
        assert_eq!(pre[0].name(), "try_files");
        // CONTENT: proxy + fastcgi + concat + static (registry order —
        // concat hits deliver merged; static as fallback)
        let content = reg.request_handlers(Phase::Content);
        let cnames: Vec<&str> = content.iter().map(|m| m.name()).collect();
        assert_eq!(cnames, vec!["proxy", "fastcgi", "concat", "static"]);
        // concat directive group: location only
        for cmd in [
            "concat",
            "concat_files",
            "concat_unique",
            "concat_delimiter",
        ] {
            assert!(
                reg.find_command(cmd, CmdContext::Location).is_some(),
                "{cmd}"
            );
            assert!(reg.find_command(cmd, CmdContext::Http).is_none(), "{cmd}");
            assert!(reg.find_command(cmd, CmdContext::Server).is_none(), "{cmd}");
        }
        // filters: sub_filter → gzip (registration order: replacement acts on the uncompressed body)
        assert_eq!(reg.filter_chain().len(), 2);
        assert_eq!(
            reg.modules
                .iter()
                .filter(|m| !m.phase_handlers().filter.is_empty())
                .map(|m| m.name())
                .collect::<Vec<_>>(),
            vec!["sub_filter", "gzip"]
        );
        // LOG: access_log
        assert_eq!(reg.log_handlers().len(), 1);
    }

    /// Add/remove semantics: a registry without the proxy module →
    /// proxy_pass becomes an unknown directive + the CONTENT phase is
    /// left with fastcgi + concat + static + the method-acceptance
    /// aggregate changes.
    #[test]
    fn registry_without_proxy_module() {
        let modules: Vec<Arc<dyn HttpModule>> = default_modules()
            .into_iter()
            .filter(|m| m.name() != "proxy")
            .collect();
        let reg = ModuleRegistry::new(modules);
        assert!(reg
            .find_command("proxy_pass", CmdContext::Location)
            .is_none());
        assert!(reg.find_command("upstream", CmdContext::Http).is_none());
        let content = reg.request_handlers(Phase::Content);
        let cnames: Vec<&str> = content.iter().map(|m| m.name()).collect();
        assert_eq!(
            cnames,
            vec!["fastcgi", "concat", "static"],
            "proxy 移除后 CONTENT 剩 fastcgi + concat + static"
        );
        // method acceptance aggregation: no proxy → false (405 verdict back to GET/HEAD only)
        assert!(!reg.accepts_any_method_for(&test_server(None), None));
    }

    fn test_server(proxy_pass: Option<ProxyPassConfig>) -> ServerConfig {
        ServerConfig {
            sub_filter: Default::default(),
            if_modified_since: None,
            listen: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            fastcgi: Default::default(),
            server_name: Vec::new(),
            default_server: false,
            root: PathBuf::from("html"),
            index: vec!["index.html".to_string()],
            locations: Vec::new(),
            etag: false,
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: GzipOverride::default(),
            proxy_pass,
            proxy_timeout: ProxyTimeoutOverride::default(),
            ssl: false,
            reuseport: false,
            ssl_certificate: None,
            ssl_certificate_key: None,
            keepalive_timeout: None,
            client_header_timeout: None,
            sendfile: None,
            proxy_intercept_errors: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        }
    }

    #[test]
    fn accepts_any_method_tracks_proxy_conf() {
        let reg = ModuleRegistry::new(default_modules());
        // no proxy_pass → false (static is GET/HEAD only → 405 path)
        assert!(!reg.accepts_any_method_for(&test_server(None), None));
        // server-level proxy_pass → true
        let srv = test_server(Some(ProxyPassConfig {
            host: "127.0.0.1".into(),
            port: 8080,
            uri: None,
        }));
        assert!(reg.accepts_any_method_for(&srv, None));
    }
}

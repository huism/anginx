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

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use ngx_conf::Directive;

use crate::modules::{
    default_registry, CmdContext, HttpScope, LocationScope, ModuleRegistry, ScopeMut, ServerScope,
};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpConfig {
    pub servers: Vec<ServerConfig>,
    /// Access log (mirrors ngx_http_log_module; http-level directive
    /// only, `None` = disabled). nginx enables it by default
    /// (logs/access.log, combined) — this project is opt-in;
    /// aligning the default behavior is deferred.
    pub access_log: Option<AccessLogConfig>,
    /// `log_format` definitions (mirrors ngx_http_log_module's
    /// format hash — declaration order; duplicate names rejected;
    /// "combined" is the built-in fallback when a name is unknown)
    pub log_formats: Vec<(String, crate::access_log::LogFormat)>,
    /// http-level `error_page` (mirrors ngx_http_core_module's
    /// error_page; server/location inherit this level when unset)
    pub error_pages: Vec<ErrorPageConfig>,
    /// http-level `client_max_body_size` (mirrors
    /// ngx_http_core_module, default 1m; server/location inherit
    /// this value when unset)
    pub client_max_body_size: u64,
    /// http-level gzip config (mirrors ngx_http_gzip_module defaults;
    /// server/location levels partially override via
    /// `GzipOverride`)
    pub gzip: crate::gzip::GzipConfig,
    /// Upstream group list (mirrors ngx_http_upstream_module; when a
    /// `proxy_pass` host matches a group name, targets are picked
    /// round-robin)
    pub upstreams: Vec<UpstreamConfig>,
    /// Extension slot for custom modules (key/value pairs; http
    /// level). A stand-in for nginx's `void *` conf slot — built-in
    /// modules use typed fields, custom modules pass config through
    /// here; deviation recorded in docs/modules.md
    pub module_kv: Vec<(String, String)>,
    /// http-level `keepalive_timeout` (mirrors
    /// ngx_http_core_module; `None` = unset → default 75s idle
    /// enforcement — nginx's default)
    pub keepalive_timeout: Option<Duration>,
    /// http-level `client_header_timeout` (mirrors
    /// ngx_http_core_module; `None` = unset → default 60s request
    /// wait enforcement — ngx_http_core_module.c:3497)
    pub client_header_timeout: Option<Duration>,
    /// `sendfile on|off` (mirrors ngx_http_core_module's sendfile;
    /// default off — nginx's default semantics; gates splice zero-copy)
    pub sendfile: Option<bool>,
    /// `proxy_intercept_errors` (mirrors ngx_http_proxy_module —
    /// http/server/location three-level merge; `None` = unset →
    /// default off, ngx_http_proxy_module.c:3943-3944)
    pub proxy_intercept_errors: Option<bool>,
    /// http(main)-level `if_modified_since` (mirrors
    /// NGX_HTTP_IMS_EXACT default — exact comparison)
    pub if_modified_since: ImsMode,
    /// http-level sub_filter override (mirrors
    /// ngx_http_sub_filter_module)
    pub sub_filter: SubFilterOverride,
    /// http(main)-level `resolver` (mirrors
    /// ngx_http_core_module resolver, NGX_HTTP_MAIN_CONF; `None` =
    /// unset → dynamic proxy names fall back to the system
    /// resolver — deviation recorded in docs)
    pub resolver: Option<ResolverConfig>,
    /// http-level `resolver_timeout` (mirrors
    /// ngx_conf_set_msec_slot default 30000ms —
    /// ngx_http_core_module.c:3865)
    pub resolver_timeout: Option<Duration>,
    /// http-level `max_ranges` (mirrors ngx_http_core_module's
    /// max_ranges; default NGX_MAX_INT32_VALUE —
    /// [DEFAULT_MAX_RANGES]; 0 disables range processing)
    pub max_ranges: u64,
    /// http-level `proxy_next_upstream` FT bitmask (default
    /// error|timeout — mirrors nginx's default)
    pub next_upstream: u32,
    /// http-level `proxy_next_upstream_tries` (0 = unlimited)
    pub next_upstream_tries: u32,
    /// http-level `proxy_next_upstream_timeout` (0 = unlimited)
    pub next_upstream_timeout: Duration,
}

/// Level-wise partial override of the sub_filter directive group
/// (`None` = inherit from the parent level; mirrors
/// ngx_http_sub_filter_module's subs/types/once trio and
/// ngx_conf_merge semantics).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubFilterOverride {
    /// `sub_filter string replacement;` (appended in declaration
    /// order — mirrors the subs array; override semantics: if this
    /// level declares any, the inherited value is replaced whole)
    pub subs: Option<Vec<(String, String)>>,
    /// `sub_filter_types mime-type...` (`None` = default text/html —
    /// mirrors the sub_filter_types directive; `*` = all types)
    pub types: Option<Vec<String>>,
    /// `sub_filter_once on|off` (`None` = default on — replace only
    /// the first occurrence)
    pub once: Option<bool>,
}

/// Effective sub_filter configuration (product of the three-level
/// merge in effective_sub_filter).
#[derive(Debug, Clone, PartialEq)]
pub struct SubFilterEffective {
    /// Replacement pairs (declaration order)
    pub subs: Vec<(String, String)>,
    /// Type list (default `["text/html"]`)
    pub types: Vec<String>,
    /// Replace only the first occurrence (sub_filter_once defaults
    /// to on)
    pub once: bool,
}

/// The concat directive group (mirrors ngx_http_concat_module;
/// location level only — deviation: nginx allows
/// concat_unique/concat_delimiter in http/server contexts too, this
/// projectrestricts them to location).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConcatOverride {
    /// `concat on|off` (default off)
    pub enabled: Option<bool>,
    /// `concat_files file...` (list of root-relative paths)
    pub files: Option<Vec<String>>,
    /// `concat_unique on|off` (default on — duplicate files are
    /// merged only once)
    pub unique: Option<bool>,
    /// `concat_delimiter string` (default empty)
    pub delimiter: Option<String>,
}

/// Effective concat configuration (product of `effective`; defaults
/// unique = true and empty delimiter — mirroring
/// ngx_http_concat_module's defaults).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConcatEffective {
    pub enabled: bool,
    pub files: Vec<String>,
    pub unique: bool,
    pub delimiter: String,
}

impl ConcatOverride {
    /// Resolve the effective values (`None` → defaults).
    pub fn effective(&self) -> ConcatEffective {
        ConcatEffective {
            enabled: self.enabled.unwrap_or(false),
            files: self.files.clone().unwrap_or_default(),
            unique: self.unique.unwrap_or(true),
            delimiter: self.delimiter.clone().unwrap_or_default(),
        }
    }
}

/// Level-wise partial override of the gzip directives (`None` =
/// inherit from the parent level; mirrors ngx_conf_merge's
/// per-directive merge semantics).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GzipOverride {
    /// `gzip on/off`
    pub enabled: Option<bool>,
    /// `gzip_types ...`
    pub types: Option<Vec<String>>,
    /// `gzip_min_length N`
    pub min_length: Option<usize>,
    /// `gzip_comp_level N`
    pub comp_level: Option<u32>,
    /// `gzip_vary on/off`
    pub vary: Option<bool>,
}

impl GzipOverride {
    /// Apply onto a base config (layered on top).
    pub fn apply(&self, base: &mut crate::gzip::GzipConfig) {
        if let Some(v) = self.enabled {
            base.enabled = v;
        }
        if let Some(v) = &self.types {
            // cf. ngx_http_types_slot: default text/html pre-seeded + duplicate
            // skipped (case-insensitive) — this level's override = seed ∪ list (parent
            // list discarded, cf. ngx_http_merge_types child keys win);
            // the `*` sentinel is exclusive (cf. types == (void *)-1)
            if v.iter().any(|t| t == "*") {
                base.types = vec!["*".into()];
            } else {
                let mut merged: Vec<String> = Vec::with_capacity(v.len() + 1);
                for t in std::iter::once("text/html").chain(v.iter().map(String::as_str)) {
                    if !merged.iter().any(|m| m.eq_ignore_ascii_case(t)) {
                        merged.push(t.to_string());
                    }
                }
                base.types = merged;
            }
        }
        if let Some(v) = self.min_length {
            base.min_length = v;
        }
        if let Some(v) = self.comp_level {
            base.comp_level = v;
        }
        if let Some(v) = self.vary {
            base.vary = v;
        }
    }
}

/// An `error_page` directive entry (mirrors `ngx_http_err_page_t`).
///
/// Syntax: `error_page codes... [=CODE] target;`
/// - target `/uri`: internal error page (one level only — if the
///   target itself errors, fall back to the built-in page, mirroring
///   the recursive_error_pages off default)
/// - target `http(s)://...`: external redirect (mirrors the Location
///   branch of send_error_page: used when overwrite is 3xx, else
///   302)
/// - target `@name`: named location (internal redirect, mirrors
///   ngx_http_named_location; if the target itself errors, falls back
///   to the built-in page)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorPageConfig {
    pub codes: Vec<u16>,
    /// The `=` status-code override (`None` = no `=`, keep the
    /// original error code; `Some(200)` = `=` or `=200`; mirrors
    /// err_page->overwrite)
    pub overwrite: Option<u16>,
    pub target: String,
}

/// Access-log configuration (mirrors
/// `access_log path [format];` / `off`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessLogConfig {
    pub path: PathBuf,
    /// Format name (mirrors the ngx_http_log_module format slot —
    /// resolved against `log_formats` at the LOG phase; "combined"
    /// and unknown names → the built-in combined layout)
    pub format: String,
}

/// proxy_pass configuration (subset of the URL parsing in
/// `ngx_http_proxy_module.c`; `http://` scheme only — `https://`
/// upstream would require TLS client support, not implemented).
///
/// Key points:
/// - host[:port] (IPv6 `[..]` supported, subset of
///   ngx_inet_getport/ngx_parse_url); default port 80
/// - the URI part (from the first `/`): location prefix-replacement
///   semantics (mirrors the plcf->location.len replacement + uri
///   tail concatenation in ngx_http_proxy_create_request); `None` =
///   pass the original uri through
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyPassConfig {
    pub host: String,
    pub port: u16,
    pub uri: Option<String>,
}

/// FastCGI responder target (cf. the vendor's `ngx_sockaddr_t`: an
/// IP-literal TCP endpoint or a unix-socket path — `fastcgi_pass`
/// accepts `host:port` or `unix:/path`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastcgiTarget {
    /// TCP endpoint (IP literal).
    Tcp(std::net::SocketAddr),
    /// Unix-socket path.
    Unix(std::path::PathBuf),
}

impl FastcgiTarget {
    /// Parse a `fastcgi_pass` spec: `unix:/path` → [`FastcgiTarget::Unix`]
    /// (non-empty path); otherwise an IP-literal `host:port` →
    /// [`FastcgiTarget::Tcp`]. `None` = not a valid target spec — the
    /// config-time validator and the request-time pipeline share this
    /// single source of truth.
    pub fn parse(spec: &str) -> Option<Self> {
        if let Some(rest) = spec.strip_prefix("unix:") {
            if rest.is_empty() {
                return None;
            }
            return Some(FastcgiTarget::Unix(std::path::PathBuf::from(rest)));
        }
        spec.parse::<std::net::SocketAddr>()
            .ok()
            .map(FastcgiTarget::Tcp)
    }
}

/// FastCGI configuration (subset of ngx_http_fastcgi_module — shared by
/// the server and location levels; scope: an IP-literal or unix-socket
/// `fastcgi_pass` target, `fastcgi_param` values (literal + variables),
/// `fastcgi_split_path_info`, `fastcgi_index`, the `fastcgi_*_timeout`
/// directives and `fastcgi_keep_conn`; the response relays
/// incrementally with the buffered path as the fallback — cf.
/// docs/fastcgi-streaming.md and docs/h2-fastcgi.md).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FastcgiConf {
    /// `fastcgi_pass` — the responder target: an IP-literal `host:port`
    /// or a `unix:/path` socket (config-time validated via
    /// [`FastcgiTarget::parse`]; `None` = unset).
    pub pass: Option<String>,
    /// `fastcgi_param name value` entries in declaration order
    /// (appended after the standard parameter set at request time;
    /// values may contain variables — expanded at request time, cf.
    /// the vendor's ngx_http_script_compile value evaluation).
    pub params: Vec<(String, String)>,
    /// `fastcgi_split_path_info regex` — the URI split into script
    /// name + path info (cf. ngx_http_fastcgi_module's split regex;
    /// `None` = the whole URI is the script, no path info).
    pub split: Option<CompiledRegex>,
    /// `fastcgi_index name` — appended to the script when its URI ends
    /// with '/' (cf. the vendor's `$fastcgi_script_name` trailing-slash
    /// append; `None` = unset, no append).
    pub index: Option<String>,
    /// Phase-timeout overrides (`fastcgi_connect_timeout` /
    /// `fastcgi_read_timeout` / `fastcgi_send_timeout` — each inherits
    /// independently; `None` per phase = the 60s default).
    pub timeouts: FastcgiTimeoutOverride,
    /// `fastcgi_keep_conn` — keep the responder connection alive after
    /// the response (cf. the vendor's FCGI_KEEP_CONN flag); together
    /// with the connection pool this enables reuse across requests.
    /// `None` = unset → inherit (location → server) → default off.
    pub keep_conn: Option<bool>,
}

/// A single server in an upstream group (subset of
/// `ngx_http_upstream_server_t`). `weight`: weighted round-robin
/// scheduling weight (http_server's `rr_pick`, mirrors
/// ngx_http_upstream_round_robin_peer_t.weight; must be >= 1).
/// Health-marking fields mirror ngx_http_upstream_round_robin
/// (max_fails default 1 / fail_timeout default 10s —
/// ngx_http_upstream_round_robin.c:405-406; `down` = permanently
/// unavailable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamServer {
    pub host: String,
    pub port: u16,
    pub weight: u32,
    /// `max_fails=N` (default 1 — consecutive failures before the
    /// peer is marked unavailable)
    pub max_fails: u32,
    /// `fail_timeout=T` (default 10s — unavailability window; the
    /// peer is retried after it expires)
    pub fail_timeout: Duration,
    /// `down` flag (permanently unavailable)
    pub down: bool,
}

impl Default for UpstreamServer {
    fn default() -> Self {
        UpstreamServer {
            host: String::new(),
            port: 0,
            weight: 1,
            max_fails: 1,
            fail_timeout: Duration::from_secs(10),
            down: false,
        }
    }
}

/// An `upstream` block (mirrors the ngx_http_upstream_module.c
/// directive group; server list + scheduling algorithm; no
/// failover eviction / consistent hashing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamConfig {
    pub name: String,
    pub servers: Vec<UpstreamServer>,
    /// `keepalive connections;` (mirrors the
    /// ngx_http_upstream_keepalive_module directive; default 0 =
    /// off — nginx requires explicit configuration)
    pub keepalive: usize,
    /// Scheduling algorithm (method directive inside the block;
    /// default weighted round-robin — mirrors ngx_http_upstream_
    /// round_robin as the base algorithm)
    pub algorithm: UpstreamAlgorithm,
}

/// Upstream scheduling algorithm (mirrors the ngx_http_upstream_*
/// _module method directives; one per block — duplicates rejected).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpstreamAlgorithm {
    /// Weighted round-robin (base algorithm — ngx_http_upstream_
    /// round_robin)
    #[default]
    WeightedRoundRobin,
    /// `least_conn;` (mirrors ngx_http_upstream_least_conn_module —
    /// fewest live connections relative to weight)
    LeastConn,
    /// `ip_hash;` (mirrors ngx_http_upstream_ip_hash_module — client
    /// address hash, sticky per client; deviation: FNV-1a modulo
    /// instead of nginx's murmur/consistent scheme)
    IpHash,
    /// `hash key [consistent];` (mirrors ngx_http_upstream_hash_
    /// module; deviations: key restricted to the known-variable
    /// subset $uri/$request_uri/$remote_addr/$host; `consistent`
    /// (ketama ring) not implemented — modulo hash)
    Hash { key: String },
    /// `random [two] [max_fails=N];` (mirrors ngx_http_upstream_
    /// random_module; deviations: `two` power-of-two choices and
    /// `max_fails` weighting not implemented — uniform selection)
    Random,
}

/// Proxy timeout defaults (mirrors ngx_http_proxy_module's
/// proxy_*_timeout default of 60s).
pub const DEFAULT_PROXY_TIMEOUT: Duration = Duration::from_secs(60);

/// `proxy_next_upstream` failure-type flags (mirror
/// NGX_HTTP_UPSTREAM_FT_* — ngx_http_upstream.h:20-33).
pub const FT_ERROR: u32 = 0x02;
pub const FT_TIMEOUT: u32 = 0x04;
pub const FT_INVALID_HEADER: u32 = 0x08;
pub const FT_HTTP_500: u32 = 0x10;
pub const FT_HTTP_502: u32 = 0x20;
pub const FT_HTTP_503: u32 = 0x40;
pub const FT_HTTP_504: u32 = 0x80;
pub const FT_HTTP_403: u32 = 0x100;
pub const FT_HTTP_404: u32 = 0x200;
pub const FT_HTTP_429: u32 = 0x400;
// cf. the remaining nginx FT bits: UPDATING (0x800) serves the
// proxy_cache stale paths — with no cache module the token would be
// inert, so it is deliberately not accepted; BUSY_LOCK / MAX_WAITING /
// NOLIVE / OFF are internal or directive-level (off = 0)
pub const FT_NON_IDEMPOTENT: u32 = 0x4000;

/// `proxy_next_upstream` default (nginx: `error timeout`).
pub const DEFAULT_NEXT_UPSTREAM: u32 = FT_ERROR | FT_TIMEOUT;

/// Resolved retry policy (after server/location merge — mirrors
/// the ngx_http_upstream_next_upstream decision inputs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NextUpstreamPolicy {
    /// FT bitmask (0 = retries disabled — `off`)
    pub flags: u32,
    /// `proxy_next_upstream_tries` (0 = unlimited → peer budget)
    pub tries: u32,
    /// `proxy_next_upstream_timeout` (0 = unlimited)
    pub timeout: Duration,
}

impl Default for NextUpstreamPolicy {
    fn default() -> Self {
        NextUpstreamPolicy {
            flags: DEFAULT_NEXT_UPSTREAM,
            tries: 0,
            timeout: Duration::ZERO,
        }
    }
}

/// `proxy_next_upstream` flag token → FT bit (mirrors
/// ngx_http_upstream_module's flag table; `off` = 0).
pub(crate) fn parse_next_upstream_flag(tok: &str) -> Result<u32, ConfigError> {
    match tok {
        "error" => Ok(FT_ERROR),
        "timeout" => Ok(FT_TIMEOUT),
        "invalid_header" => Ok(FT_INVALID_HEADER),
        "http_500" => Ok(FT_HTTP_500),
        "http_502" => Ok(FT_HTTP_502),
        "http_503" => Ok(FT_HTTP_503),
        "http_504" => Ok(FT_HTTP_504),
        "http_403" => Ok(FT_HTTP_403),
        "http_404" => Ok(FT_HTTP_404),
        "http_429" => Ok(FT_HTTP_429),
        "non_idempotent" => Ok(FT_NON_IDEMPOTENT),
        "off" => Ok(0),
        other => Err(ConfigError::UpstreamInvalid(format!(
            "invalid value \"{}\" in \"proxy_next_upstream\"",
            other
        ))),
    }
}

/// Resolved proxy timeout triple (after server/location merge).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProxyTimeouts {
    /// `proxy_connect_timeout` (upstream connection setup phase)
    pub connect: Duration,
    /// `proxy_read_timeout` (max gap between consecutive reads)
    pub read: Duration,
    /// `proxy_send_timeout` (max gap between consecutive writes)
    pub send: Duration,
}

impl Default for ProxyTimeouts {
    fn default() -> Self {
        ProxyTimeouts {
            connect: DEFAULT_PROXY_TIMEOUT,
            read: DEFAULT_PROXY_TIMEOUT,
            send: DEFAULT_PROXY_TIMEOUT,
        }
    }
}

/// Level-wise partial override of the proxy timeout directives
/// (`None` = inherit from the parent level; ngx_conf_merge
/// semantics — each directive inherits independently).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyTimeoutOverride {
    pub connect: Option<Duration>,
    pub read: Option<Duration>,
    pub send: Option<Duration>,
}

/// Level-wise partial override of the FastCGI phase-timeout
/// directives (`fastcgi_connect_timeout` / `fastcgi_read_timeout` /
/// `fastcgi_send_timeout` — the directive set mirrors the proxy triple;
/// each inherits independently, ngx_conf_merge semantics).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FastcgiTimeoutOverride {
    pub connect: Option<Duration>,
    pub read: Option<Duration>,
    pub send: Option<Duration>,
}

/// `if_modified_since` comparison mode (mirrors nginx
/// NGX_HTTP_IMS_OFF/EXACT/BEFORE, ngx_http_core_module.h:48-50;
/// the 1.27.4 enum replaced the legacy substring mode with
/// `before`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImsMode {
    /// `off` — If-Modified-Since is ignored (the resource is
    /// always served).
    Off,
    /// `exact` (nginx 1.27.4 default) — 304 only when the header
    /// equals the resource's last-modified time.
    #[default]
    Exact,
    /// `before` — 304 when the header equals or is later than the
    /// last-modified time (legacy substring-like behavior).
    Before,
}

/// Parse an `if_modified_since` value (off/exact/before).
pub(crate) fn parse_ims_mode(v: &str) -> Result<ImsMode, ConfigError> {
    match v {
        "off" => Ok(ImsMode::Off),
        "exact" => Ok(ImsMode::Exact),
        "before" => Ok(ImsMode::Before),
        _ => Err(ConfigError::ImsModeInvalid(v.to_string())),
    }
}

/// One configured nameserver (mirrors the ngx_resolver
/// connection list entry — nginx parses each address argument with
/// `ngx_parse_url`, default port 53).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolverServer {
    /// Nameserver IP literal (nginx accepts IP addresses only —
    /// hostnames are not resolved at config time)
    pub addr: std::net::IpAddr,
    /// UDP port (default 53 — ngx_resolver.c default_port)
    pub port: u16,
}

/// `resolver` directive group (mirrors ngx_http_core_module's
/// resolver + ngx_resolver_create parameter scan,
/// ngx_resolver.c:213-296; contexts main/server/location).
/// `servers` empty = no resolver configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolverConfig {
    /// Nameserver address list (`resolver a.b.c.d [e.f.g.h] ...`)
    pub servers: Vec<ResolverServer>,
    /// `valid=` — cache TTL override (`None` = use the response
    /// record TTL, mirroring nginx's `r->valid == 0` default;
    /// responses without TTL info fall back to the 30s constant)
    pub valid: Option<Duration>,
    /// `ipv4=` (mirrors ngx_resolver.c `r->ipv4`, default on)
    pub ipv4: bool,
    /// `ipv6=` (mirrors ngx_resolver.c `r->ipv6`, default on under
    /// NGX_HAVE_INET6)
    pub ipv6: bool,
}

impl Default for ResolverConfig {
    fn default() -> Self {
        ResolverConfig {
            servers: Vec::new(),
            valid: None,
            // nginx defaults: r->ipv4 = 1; r->ipv6 = 1 (INET6)
            ipv4: true,
            ipv6: true,
        }
    }
}

/// Parse one resolver address argument (mirrors the ngx_parse_url
/// subset of ngx_resolver.c:277-284: IP literal with optional
/// `:port`, bracketed IPv6 `[::1]:53`; default port 53).
pub(crate) fn parse_resolver_address(s: &str) -> Result<ResolverServer, ConfigError> {
    let invalid = || ConfigError::ResolverAddressInvalid(s.to_string());
    // Bracketed IPv6 form: [addr] or [addr]:port
    if let Some(rest) = s.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or_else(invalid)?;
        let addr: std::net::IpAddr = host.parse().map_err(|_| invalid())?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse::<u16>().map_err(|_| invalid())?,
            None => 53,
        };
        return Ok(ResolverServer { addr, port });
    }
    // Bare IP literal (no port)
    if let Ok(addr) = s.parse::<std::net::IpAddr>() {
        return Ok(ResolverServer { addr, port: 53 });
    }
    // host:port form (last colon splits — bare IPv6 literals without
    // brackets are ambiguous; the bracketed form is the documented
    // one)
    let (host, port_s) = s.rsplit_once(':').ok_or_else(invalid)?;
    let addr: std::net::IpAddr = host.parse().map_err(|_| invalid())?;
    let port: u16 = port_s.parse().map_err(|_| invalid())?;
    Ok(ResolverServer { addr, port })
}

/// Parse `resolver` directive arguments (mirrors ngx_resolver_create's
/// parameter scan: `valid=`/`ipv4=`/`ipv6=` prefixes recognized, all
/// other tokens are address literals; nginx EMERG
/// "invalid parameter: %V" on bad flag values, and the
/// `"ipv4" and "ipv6" cannot both be "off"` check).
pub(crate) fn parse_resolver_args(args: &[String]) -> Result<ResolverConfig, ConfigError> {
    let mut cfg = ResolverConfig::default();
    for a in args {
        if let Some(v) = a.strip_prefix("valid=") {
            cfg.valid = Some(parse_time_value(v, "resolver")?);
        } else if let Some(v) = a.strip_prefix("ipv4=") {
            cfg.ipv4 = match v {
                "on" => true,
                "off" => false,
                _ => return Err(ConfigError::ResolverInvalidParam(a.clone())),
            };
        } else if let Some(v) = a.strip_prefix("ipv6=") {
            cfg.ipv6 = match v {
                "on" => true,
                "off" => false,
                _ => return Err(ConfigError::ResolverInvalidParam(a.clone())),
            };
        } else {
            cfg.servers.push(parse_resolver_address(a)?);
        }
    }
    if !cfg.ipv4 && !cfg.ipv6 {
        return Err(ConfigError::ResolverInvalidParam(
            "\"ipv4\" and \"ipv6\" cannot both be \"off\"".to_string(),
        ));
    }
    Ok(cfg)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    pub server_name: Vec<String>,
    /// The `default_server` flag of `server_name` (mirrors
    /// ngx_http_core_server_name's default_server — the flagged
    /// server wins the per-address default over declaration order)
    pub default_server: bool,
    pub root: PathBuf,
    pub index: Vec<String>,
    pub locations: Vec<LocationConfig>,
    /// The `etag` directive (mirrors ngx_http_core_module's etag,
    /// default off)
    pub etag: bool,
    /// `if_modified_since` directive (mirrors
    /// ngx_http_core_module if_modified_since, contexts
    /// main/server/location; `None` = inherit)
    pub if_modified_since: Option<ImsMode>,
    /// The `autoindex` directive (mirrors ngx_http_autoindex_module,
    /// default off)
    pub autoindex: bool,
    /// Server-level `error_page` (`None` = inherit from http level;
    /// merge semantics)
    pub error_pages: Option<Vec<ErrorPageConfig>>,
    /// Server-level `client_max_body_size` (`None` = inherit)
    pub client_max_body_size: Option<u64>,
    /// Server-level gzip override (mirrors the
    /// ngx_http_gzip_module directive group)
    pub gzip: GzipOverride,
    /// Server-level `proxy_pass` (mirrors ngx_http_proxy_module
    /// NGX_HTTP_SRV_CONF)
    pub proxy_pass: Option<ProxyPassConfig>,
    /// Server-level FastCGI configuration (`fastcgi_pass` /
    /// `fastcgi_param`; mirrored at location level with the location
    /// override semantics below)
    pub fastcgi: FastcgiConf,
    /// Server-level proxy timeout override (proxy_*_timeout
    /// NGX_HTTP_SRV_CONF)
    pub proxy_timeout: ProxyTimeoutOverride,
    /// `listen ... ssl` (mirrors ngx_http_ssl_module
    /// NGX_HTTP_SRV_CONF)
    pub ssl: bool,
    /// `listen ... reuseport` (mirrors ngx_listening_t.reuseport —
    /// SO_REUSEPORT on the listening socket)
    pub reuseport: bool,
    /// ssl_certificate path (PEM; mirrors the ssl_certificate
    /// directive)
    pub ssl_certificate: Option<PathBuf>,
    /// ssl_certificate_key path (PEM; mirrors the
    /// ssl_certificate_key directive)
    pub ssl_certificate_key: Option<PathBuf>,
    /// Server-level `keepalive_timeout` (`None` = inherit from http
    /// level)
    pub keepalive_timeout: Option<Duration>,
    /// Server-level `client_header_timeout` (`None` = inherit from
    /// http level)
    pub client_header_timeout: Option<Duration>,
    /// `sendfile on|off` (mirrors ngx_http_core_module's sendfile;
    /// default off — nginx's default semantics; gates splice zero-copy)
    pub sendfile: Option<bool>,
    /// `proxy_intercept_errors` (mirrors ngx_http_proxy_module —
    /// http/server/location three-level merge; `None` = unset →
    /// default off, ngx_http_proxy_module.c:3943-3944)
    pub proxy_intercept_errors: Option<bool>,
    /// Server-level sub_filter override (mirrors
    /// ngx_http_sub_filter_module)
    pub sub_filter: SubFilterOverride,
    /// Server-level `resolver` (`None` = inherit from http level;
    /// mirrors ngx_http_core_module resolver NGX_HTTP_SRV_CONF)
    pub resolver: Option<ResolverConfig>,
    /// Server-level `resolver_timeout` (`None` = inherit)
    pub resolver_timeout: Option<Duration>,
    /// Server-level `max_ranges` (`None` = inherit)
    pub max_ranges: Option<u64>,
    /// Server-level `proxy_next_upstream` FT bitmask (`None` =
    /// inherit; repeated directives OR-accumulate — mirrors
    /// ngx_http_upstream_module)
    pub next_upstream: Option<u32>,
    /// Server-level `proxy_next_upstream_tries` (`None` = inherit)
    pub next_upstream_tries: Option<u32>,
    /// Server-level `proxy_next_upstream_timeout` (`None` = inherit)
    pub next_upstream_timeout: Option<Duration>,
}

/// Location match kind (mirrors nginx's
/// `location [=|~|~*|^~] pattern` modifier syntax — the LMT type
/// subset from ngx_http_core_module.c; the named location `@name`
/// is unsupported).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocationKind {
    /// `location /path` — prefix match (longest wins)
    Prefix,
    /// `location = /path` — exact match (wins immediately, mirrors
    /// the NGX_OK branch)
    Exact,
    /// `location ^~ /path` — prefix match that skips regex
    /// locations (mirrors noregex)
    PreferPrefix,
    /// `location ~ pattern` — regex (case-sensitive; first hit in
    /// declaration order wins)
    Regex,
    /// `location ~* pattern` — regex (case-insensitive)
    RegexCaseInsensitive,
    /// `location @name` — named location (mirrors clcf->named: never
    /// matched by URI; only reached via internal redirect —
    /// error_page @name / try_files @name, mirroring
    /// ngx_http_named_location: keeps the original URI and swaps
    /// loc_conf)
    Named,
}

/// A compiled-regex wrapper (regex::Regex does not implement
/// PartialEq/Eq — compares the pattern source via as_str manually;
/// Clone/Debug are delegated).
#[derive(Clone)]
pub struct CompiledRegex(regex::Regex);

impl CompiledRegex {
    /// Compile a pattern (shared by location parsing and external
    /// consumers, e.g. doc examples).
    ///
    /// ```
    /// use ngx_http::config::CompiledRegex;
    ///
    /// let re = CompiledRegex::new(r"/avatar/(\d+)", false).unwrap();
    /// assert!(re.is_match("/avatar/42"));
    /// ```
    pub fn new(pat: &str, case_insensitive: bool) -> Result<CompiledRegex, ConfigError> {
        compile_regex(pat, case_insensitive)
    }

    pub fn is_match(&self, s: &str) -> bool {
        self.0.is_match(s)
    }
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
    /// Capture groups ($1..$n — mirrors r->captures; group 0 is
    /// excluded, index N-1 ↔ $N).
    pub fn captures(&self, s: &str) -> Option<Vec<Option<String>>> {
        let caps = self.0.captures(s)?;
        let mut v = Vec::new();
        for i in 1..caps.len() {
            v.push(caps.get(i).map(|m| m.as_str().to_string()));
        }
        Some(v)
    }
}

impl std::fmt::Debug for CompiledRegex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Regex({:?})", self.0.as_str())
    }
}

impl PartialEq for CompiledRegex {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_str() == other.0.as_str()
    }
}

impl Eq for CompiledRegex {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocationConfig {
    /// Match kind (=/~/~*/^~ modifiers supported; default Prefix)
    pub kind: LocationKind,
    /// Pattern text (prefix/exact/^~: a URI prefix — alias/proxy
    /// prefix replacement uses prefix.len(), mirroring
    /// plcf->location.len; regex: the pattern source — regex
    /// locations forbid a proxy_pass URI part (mirrors the nginx
    /// EMERG), so the replacement branch is unreachable for regex)
    pub prefix: String,
    /// Compiled regex (only for Regex/RegexCaseInsensitive; compiled
    /// at parse time, failure → ConfigError::LocationInvalid)
    pub regex: Option<CompiledRegex>,
    /// Override of the server-level root (`None` = inherit)
    pub root: Option<PathBuf>,
    /// Override of the server-level index (`None` = inherit)
    pub index: Option<Vec<String>>,
    /// Override of the server-level etag (`None` = inherit)
    pub etag: Option<bool>,
    /// Override of the server-level `if_modified_since`
    /// (`None` = inherit)
    pub if_modified_since: Option<ImsMode>,
    /// Override of the server-level autoindex (`None` = inherit)
    pub autoindex: Option<bool>,
    /// Override of the server-level error_page (`None` = inherit;
    /// merge: if the location sets none, the parent level is
    /// inherited whole — no per-item merge)
    pub error_pages: Option<Vec<ErrorPageConfig>>,
    /// Override of the server-level client_max_body_size
    /// (`None` = inherit)
    pub client_max_body_size: Option<u64>,
    /// The `alias` path (NGX_HTTP_LOC_CONF: location level only;
    /// semantics: strip the location prefix length from the uri and
    /// append this path — mirrors the uri[alias..] replacement in
    /// ngx_http_map_uri_to_path)
    pub alias: Option<PathBuf>,
    /// The `try_files` argument list (mirrors the ngx_http_try_files
    /// phase; location level only). Supported forms: `$uri`,
    /// `$uri/`, `=CODE`, `/uri` (last position = internal-redirect
    /// fallback); other variables deferred.
    pub try_files: Option<Vec<String>>,
    /// Location-level gzip override
    pub gzip: GzipOverride,
    /// Location-level `proxy_pass` (NGX_HTTP_LOC_CONF: overrides the
    /// server level)
    pub proxy_pass: Option<ProxyPassConfig>,
    /// Location-level FastCGI configuration (NGX_HTTP_LOC_CONF:
    /// `fastcgi_pass` overrides the server level; `fastcgi_param`
    /// entries append to the inherited ones)
    pub fastcgi: FastcgiConf,
    /// Location-level proxy timeout override (NGX_HTTP_LOC_CONF)
    pub proxy_timeout: ProxyTimeoutOverride,
    /// Location-level `keepalive_timeout` (`None` = inherit from the
    /// parent level)
    pub keepalive_timeout: Option<Duration>,
    /// Location-level `client_header_timeout` (`None` = inherit from
    /// the parent level)
    pub client_header_timeout: Option<Duration>,
    /// `sendfile on|off` (mirrors ngx_http_core_module's sendfile;
    /// default off — nginx's default semantics; gates splice zero-copy)
    pub sendfile: Option<bool>,
    /// `proxy_intercept_errors` (mirrors ngx_http_proxy_module —
    /// http/server/location three-level merge; `None` = unset →
    /// default off, ngx_http_proxy_module.c:3943-3944)
    pub proxy_intercept_errors: Option<bool>,
    /// Location-level sub_filter override (mirrors
    /// ngx_http_sub_filter_module)
    pub sub_filter: SubFilterOverride,
    /// Location-level `resolver` (`None` = inherit; mirrors
    /// ngx_http_core_module resolver NGX_HTTP_LOC_CONF)
    pub resolver: Option<ResolverConfig>,
    /// Location-level `resolver_timeout` (`None` = inherit)
    pub resolver_timeout: Option<Duration>,
    /// Location-level `max_ranges` (`None` = inherit)
    pub max_ranges: Option<u64>,
    /// Location-level `proxy_next_upstream` FT bitmask (`None` =
    /// inherit)
    pub next_upstream: Option<u32>,
    /// Location-level `proxy_next_upstream_tries` (`None` = inherit)
    pub next_upstream_tries: Option<u32>,
    /// Location-level `proxy_next_upstream_timeout` (`None` =
    /// inherit)
    pub next_upstream_timeout: Option<Duration>,
    /// Location-level concat directive group (mirrors
    /// ngx_http_concat_module; location level only — see
    /// ConcatOverride for the deviation)
    pub concat: ConcatOverride,
}

impl ServerConfig {
    /// Resolve the effective root after location inheritance.
    /// Borrowed zero-copy per request cycle (the config outlives the
    /// request; cf. the nginx loc_conf pointer semantics).
    pub fn effective_root<'a>(&'a self, loc: Option<&'a LocationConfig>) -> &'a Path {
        loc.and_then(|l| l.root.as_deref())
            .unwrap_or(self.root.as_path())
    }

    /// Effective index list (borrowed zero-copy per request cycle —
    /// same inheritance order as [`effective_root`]).
    pub fn effective_index<'a>(&'a self, loc: Option<&'a LocationConfig>) -> &'a [String] {
        loc.and_then(|l| l.index.as_deref())
            .unwrap_or(self.index.as_slice())
    }

    /// `etag` directive inheritance (mirrors
    /// ngx_conf_merge_uint_value semantics).
    pub fn effective_etag(&self, loc: Option<&LocationConfig>) -> bool {
        loc.and_then(|l| l.etag).unwrap_or(self.etag)
    }

    /// `autoindex` directive inheritance.
    pub fn effective_autoindex(&self, loc: Option<&LocationConfig>) -> bool {
        loc.and_then(|l| l.autoindex).unwrap_or(self.autoindex)
    }

    /// Proxy timeout inheritance (per-directive ngx_conf_merge:
    /// location field → server field → default 60s).
    pub fn effective_proxy_timeouts(&self, loc: Option<&LocationConfig>) -> ProxyTimeouts {
        let pick =
            |lf: Option<Duration>, sf: Option<Duration>| lf.or(sf).unwrap_or(DEFAULT_PROXY_TIMEOUT);
        let lf = loc.map(|l| &l.proxy_timeout);
        ProxyTimeouts {
            connect: pick(lf.and_then(|o| o.connect), self.proxy_timeout.connect),
            read: pick(lf.and_then(|o| o.read), self.proxy_timeout.read),
            send: pick(lf.and_then(|o| o.send), self.proxy_timeout.send),
        }
    }

    /// `proxy_pass` inheritance (NGX_HTTP_LOC_CONF merge: location
    /// overrides server).
    pub fn effective_proxy_pass<'a>(
        &'a self,
        loc: Option<&'a LocationConfig>,
    ) -> Option<&'a ProxyPassConfig> {
        loc.and_then(|l| l.proxy_pass.as_ref())
            .or(self.proxy_pass.as_ref())
    }

    /// FastCGI target inheritance (location overrides server —
    /// mirrors the NGX_HTTP_LOC_CONF merge of ngx_http_fastcgi_module).
    pub fn effective_fastcgi_pass<'a>(
        &'a self,
        loc: Option<&'a LocationConfig>,
    ) -> Option<&'a str> {
        loc.and_then(|l| l.fastcgi.pass.as_deref())
            .or(self.fastcgi.pass.as_deref())
    }

    /// FastCGI parameter merge (server-level entries first, location
    /// entries appended — v1 simplification of the vendor's
    /// ngx_conf_merge array inheritance).
    pub fn effective_fastcgi_params(&self, loc: Option<&LocationConfig>) -> Vec<(String, String)> {
        let mut v = self.fastcgi.params.clone();
        if let Some(l) = loc {
            v.extend(l.fastcgi.params.iter().cloned());
        }
        v
    }

    /// FastCGI split-path-info inheritance (location overrides server —
    /// cf. the vendor's merge: `split_regex == NULL → prev`).
    pub fn effective_fastcgi_split<'a>(
        &'a self,
        loc: Option<&'a LocationConfig>,
    ) -> Option<&'a CompiledRegex> {
        loc.and_then(|l| l.fastcgi.split.as_ref())
            .or(self.fastcgi.split.as_ref())
    }

    /// FastCGI index inheritance (location overrides server — cf. the
    /// vendor's `ngx_conf_merge_str_value(conf->index, prev->index, "")`).
    pub fn effective_fastcgi_index<'a>(
        &'a self,
        loc: Option<&'a LocationConfig>,
    ) -> Option<&'a str> {
        loc.and_then(|l| l.fastcgi.index.as_deref())
            .or(self.fastcgi.index.as_deref())
    }

    /// FastCGI phase-timeout resolution (per-directive location →
    /// server inheritance — mirrors effective_proxy_timeouts; unset
    /// phases fall back to the 60s default).
    pub fn effective_fastcgi_timeouts(&self, loc: Option<&LocationConfig>) -> ProxyTimeouts {
        let pick =
            |lf: Option<Duration>, sf: Option<Duration>| lf.or(sf).unwrap_or(DEFAULT_PROXY_TIMEOUT);
        let lf = loc.map(|l| &l.fastcgi.timeouts);
        ProxyTimeouts {
            connect: pick(lf.and_then(|o| o.connect), self.fastcgi.timeouts.connect),
            read: pick(lf.and_then(|o| o.read), self.fastcgi.timeouts.read),
            send: pick(lf.and_then(|o| o.send), self.fastcgi.timeouts.send),
        }
    }

    /// FastCGI keep-connection resolution (location → server
    /// inheritance; default off).
    pub fn effective_fastcgi_keep_conn(&self, loc: Option<&LocationConfig>) -> bool {
        loc.and_then(|l| l.fastcgi.keep_conn)
            .or(self.fastcgi.keep_conn)
            .unwrap_or(false)
    }

    /// `client_max_body_size` inheritance.
    pub fn effective_client_max_body_size(
        &self,
        loc: Option<&LocationConfig>,
        http_default: u64,
    ) -> u64 {
        loc.and_then(|l| l.client_max_body_size)
            .or(self.client_max_body_size)
            .unwrap_or(http_default)
    }
}

/// Exact/wildcard name matching (mirrors the ngx_hash_find_combined
/// order and ngx_hash_find_wc_head/wc_tail semantics): exact >
/// leading wildcard
/// `*.suffix` (**longest suffix wins** — mirrors wc_head's
/// longest-suffix hash chain: for a.b.example.com, `*.b.example.com`
/// beats `*.example.com`/`*.com`) > trailing wildcard `prefix.*`
/// (longest prefix wins — mirrors wc_tail chaining). Returns the index
/// of the first hit; None = no match. Case-insensitive on ASCII
/// letters (mirrors the ngx_strlow A-Z range) — direct
/// zero-allocation comparison, no intermediate lowercase copies on
/// the request path.
pub fn match_wildcard_names<'a, I>(names: I, host: &str) -> Option<usize>
where
    I: IntoIterator<Item = &'a [String]>,
{
    // single pass collecting the three match classes — the priority
    // order is applied at return time (exact > leading > trailing)
    let mut exact: Option<usize> = None;
    let mut lead_best: Option<(usize, usize)> = None; // (idx, suffix length)
    let mut tail_best: Option<(usize, usize)> = None; // (idx, prefix length)
    for (i, ns) in names.into_iter().enumerate() {
        for n in ns.iter() {
            // 1. exact match (first hit wins)
            if exact.is_none() && n.eq_ignore_ascii_case(host) {
                exact = Some(i);
            }
            // 2. leading wildcard (longest suffix wins; `*.suffix` matches
            // suffix itself and subdomains)
            if let Some(suffix) = n.strip_prefix("*.") {
                if !suffix.is_empty()
                    && (ci_eq(host, suffix) || ci_ends_with_dot(host, suffix))
                    && lead_best.map(|(_, bl)| suffix.len() > bl).unwrap_or(true)
                {
                    lead_best = Some((i, suffix.len()));
                }
            }
            // 3. trailing wildcard (longest prefix wins; requires at least
            // one trailing label — cf. ngx_hash_find_wc_tail i==len → NULL)
            if let Some(prefix) = n.strip_suffix(".*") {
                if !prefix.is_empty()
                    && ci_starts_with_dot(host, prefix)
                    && tail_best.map(|(_, bl)| prefix.len() > bl).unwrap_or(true)
                {
                    tail_best = Some((i, prefix.len()));
                }
            }
        }
    }
    if exact.is_some() {
        return exact;
    }
    if let Some((i, _)) = lead_best {
        return Some(i);
    }
    tail_best.map(|(i, _)| i)
}

/// Port-stripped host for name matching (mirrors ngx_http_validate_host's
/// truncation rules: the first `:` outside an IPv6 literal ends the host;
/// `[::1]:port` keeps the bracketed address and drops everything after
/// `]`; a single trailing dot is dropped). Matching-only — stored header
/// values stay raw (cf. $http_host keeping the port). Malformed-host
/// validation (the DECLINED → 400 path) is not implemented — an empty
/// stripped value falls back to the default server instead.
pub fn strip_host_port(host: &str) -> &str {
    let mut literal = false;
    let mut end = host.len();
    for (i, b) in host.bytes().enumerate() {
        match b {
            b'[' if i == 0 => literal = true,
            b']' if literal => {
                end = i + 1;
                break;
            }
            b':' if !literal => {
                end = i;
                break;
            }
            _ => {}
        }
    }
    if end > 0 && host.as_bytes()[end - 1] == b'.' {
        end -= 1;
    }
    &host[..end]
}

/// ASCII case-insensitive string equality (mirrors the ngx_strlow
/// A-Z range — zero-allocation comparison).
fn ci_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .all(|(x, y)| x.eq_ignore_ascii_case(&y))
}

/// `hay` ends with `.` + `suffix` (case-insensitive; `.` is the
/// literal label separator — cf. the lowercase-then-ends_with check
/// without the intermediate `format!` allocation).
fn ci_ends_with_dot(hay: &str, suffix: &str) -> bool {
    if hay.len() <= suffix.len() {
        return false;
    }
    let start = hay.len() - suffix.len() - 1;
    hay.as_bytes()[start] == b'.' && ci_eq(&hay[start + 1..], suffix)
}

/// `hay` starts with `prefix` + `.` (case-insensitive — mirror of
/// [`ci_ends_with_dot`]).
fn ci_starts_with_dot(hay: &str, prefix: &str) -> bool {
    if hay.len() <= prefix.len() {
        return false;
    }
    hay.as_bytes()[prefix.len()] == b'.' && ci_eq(&hay[..prefix.len()], prefix)
}

impl HttpConfig {
    /// Three-level `error_page` resolution (ngx_conf_merge: if the
    /// location sets none → server → http level, inherited whole).
    pub fn effective_error_pages<'a>(
        &'a self,
        server: &'a ServerConfig,
        loc: Option<&'a LocationConfig>,
    ) -> &'a [ErrorPageConfig] {
        loc.and_then(|l| l.error_pages.as_deref())
            .or(server.error_pages.as_deref())
            .unwrap_or(self.error_pages.as_slice())
    }

    /// Three-level gzip resolution (per-directive ngx_conf_merge:
    /// http base → server override → location override).
    pub fn effective_gzip(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> crate::gzip::GzipConfig {
        let mut g = self.gzip.clone();
        server.gzip.apply(&mut g);
        if let Some(l) = loc {
            l.gzip.apply(&mut g);
        }
        g
    }

    /// Three-level sub_filter resolution (ngx_conf_merge: http base
    /// → server override → location override; defaults types =
    /// ["text/html"], once = true — mirroring
    /// ngx_http_sub_filter_module's defaults).
    pub fn effective_sub_filter(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> SubFilterEffective {
        let mut subs: Vec<(String, String)> = Vec::new();
        let mut types: Vec<String> = Vec::new();
        let mut once: Option<bool> = None;
        for ov in [&self.sub_filter, &server.sub_filter]
            .into_iter()
            .chain(loc.map(|l| &l.sub_filter))
        {
            if let Some(v) = &ov.subs {
                subs = v.clone();
            }
            if let Some(v) = &ov.types {
                types = v.clone();
            }
            if ov.once.is_some() {
                once = ov.once;
            }
        }
        if types.is_empty() {
            types.push("text/html".into());
        }
        SubFilterEffective {
            subs,
            types,
            once: once.unwrap_or(true),
        }
    }

    /// Three-level `if_modified_since` resolution (location →
    /// server → http(main) level; default Exact — nginx 1.27.4).
    pub fn effective_ims(&self, server: &ServerConfig, loc: Option<&LocationConfig>) -> ImsMode {
        loc.and_then(|l| l.if_modified_since)
            .or(server.if_modified_since)
            .unwrap_or(self.if_modified_since)
    }

    /// Three-level `resolver` resolution (location → server →
    /// http(main); ngx_conf_merge semantics — whole-config
    /// inheritance, no per-address merge). The result is cloned:
    /// resolution runs off the worker-level snapshot, so the
    /// main-level list is what the DNS thread actually queries
    /// (deviation recorded in http_server.rs).
    pub fn effective_resolver(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> Option<ResolverConfig> {
        loc.and_then(|l| l.resolver.clone())
            .or_else(|| server.resolver.clone())
            .or_else(|| self.resolver.clone())
    }

    /// Three-level `resolver_timeout` resolution (default 30s —
    /// mirrors the ngx_conf_set_msec_slot initial value
    /// 30000ms, ngx_http_core_module.c:3865-3866).
    pub fn effective_resolver_timeout(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> Duration {
        loc.and_then(|l| l.resolver_timeout)
            .or(server.resolver_timeout)
            .or(self.resolver_timeout)
            .unwrap_or(Duration::from_secs(30))
    }

    /// Three-level `max_ranges` resolution (location → server →
    /// http; default [DEFAULT_MAX_RANGES] — mirrors the
    /// NGX_MAX_INT32_VALUE merge default).
    pub fn effective_max_ranges(&self, server: &ServerConfig, loc: Option<&LocationConfig>) -> u64 {
        loc.and_then(|l| l.max_ranges)
            .or(server.max_ranges)
            .unwrap_or(self.max_ranges)
    }

    /// Three-level retry-policy resolution (location → server →
    /// http; defaults: error|timeout flags, unlimited tries/timeout
    /// — mirrors ngx_http_upstream_module).
    pub fn effective_next_upstream(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> NextUpstreamPolicy {
        NextUpstreamPolicy {
            flags: loc
                .and_then(|l| l.next_upstream)
                .or(server.next_upstream)
                .unwrap_or(self.next_upstream),
            tries: loc
                .and_then(|l| l.next_upstream_tries)
                .or(server.next_upstream_tries)
                .or(self.next_upstream_tries_some())
                .unwrap_or(0),
            timeout: loc
                .and_then(|l| l.next_upstream_timeout)
                .or(server.next_upstream_timeout)
                .or(self.next_upstream_timeout_some())
                .unwrap_or(Duration::ZERO),
        }
    }

    fn next_upstream_tries_some(&self) -> Option<u32> {
        (self.next_upstream_tries != 0).then_some(self.next_upstream_tries)
    }

    fn next_upstream_timeout_some(&self) -> Option<Duration> {
        (self.next_upstream_timeout != Duration::ZERO).then_some(self.next_upstream_timeout)
    }

    /// Three-level `keepalive_timeout` resolution (ngx_conf_merge:
    /// location → server → http). `None` at every level → default
    /// **75s** (mirrors nginx's NGX_HTTP_KEEPALIVE_TIMEOUT
    /// default).
    pub fn effective_keepalive_timeout(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> Duration {
        loc.and_then(|l| l.keepalive_timeout)
            .or(server.keepalive_timeout)
            .or(self.keepalive_timeout)
            .unwrap_or(DEFAULT_KEEPALIVE_TIMEOUT)
    }

    /// Three-level `client_header_timeout` resolution (ngx_conf_merge:
    /// location → server → http). `None` at every level → default
    /// **60s** (mirrors the ngx_http_core_module.c:3497 merge
    /// default).
    pub fn effective_client_header_timeout(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> Duration {
        loc.and_then(|l| l.client_header_timeout)
            .or(server.client_header_timeout)
            .or(self.client_header_timeout)
            .unwrap_or(DEFAULT_CLIENT_HEADER_TIMEOUT)
    }

    /// Three-level `proxy_intercept_errors` resolution (location →
    /// server → http). `None` at every level → default **off** (the
    /// ngx_http_proxy_module.c:3943-3944 merge default — real upstream
    /// error bodies pass through).
    pub fn effective_proxy_intercept_errors(
        &self,
        server: &ServerConfig,
        loc: Option<&LocationConfig>,
    ) -> bool {
        loc.and_then(|l| l.proxy_intercept_errors)
            .or(server.proxy_intercept_errors)
            .or(self.proxy_intercept_errors)
            .unwrap_or(false)
    }

    /// Three-level sendfile resolution (location → server → http →
    /// default off — mirrors ngx_http_core_module's merge semantics;
    /// nginx defaults to off).
    pub fn effective_sendfile(&self, server: &ServerConfig, loc: Option<&LocationConfig>) -> bool {
        loc.and_then(|l| l.sendfile)
            .or(server.sendfile)
            .or(self.sendfile)
            .unwrap_or(false)
    }
}

impl HttpConfig {
    /// Server selection (default server = servers[0] — single-listener
    /// semantics).
    pub fn find_server(&self, host: Option<&str>) -> &ServerConfig {
        self.find_server_for(host, 0)
    }

    /// Server selection (mirrors ngx_http_find_virtual_server +
    /// ngx_hash_find_combined + ngx_http_core_server_name).
    /// Unscoped variant (scans all servers — single-listener semantics;
    /// production routing scopes to the accepting listener's group via
    /// [`Self::find_server_in_group`]).
    /// Priority: exact (case-insensitive) → leading wildcard
    /// `*.suffix` (the suffix itself and subdomains) → trailing
    /// wildcard `prefix.*` (at least one subdomain label) → regex
    /// `~pat` (declaration order) → default server (`default_idx` —
    /// for multiple listeners, the `default_server`-flagged server
    /// of that address when present, else the first server declared
    /// for it — mirroring ngx_http.c's per-addr default_server).
    pub fn find_server_for(&self, host: Option<&str>, default_idx: usize) -> &ServerConfig {
        let default_idx = default_idx.min(self.servers.len() - 1);
        let Some(h) = host else {
            return &self.servers[default_idx];
        };
        // port-stripped matching host (cf. ngx_http_validate_host —
        // "name:port" matches server_name "name"; the stored header
        // value stays raw, cf. $http_host)
        let h = strip_host_port(h);
        if h.is_empty() {
            return &self.servers[default_idx];
        }
        // 1-3. exact/wildcard (cf. the ngx_hash_find_combined order + wc_head/
        // wc_tail semantics — longest suffix/prefix wins, see match_wildcard_names;
        // zero-allocation ASCII case-insensitive direct comparison)
        if let Some(i) = match_wildcard_names(self.servers.iter().map(|s| &s.server_name[..]), h) {
            return &self.servers[i];
        }
        // 4. regex server_name (`~pat`; nginx declaration order — this project approximates by
        // flattening in server declaration order. Casing: pattern contains uppercase → caseless, cf.
        // the NGX_REGEX_CASELESS decision of ngx_http_core_server_name).
        // The lowercase host copy is built here only (cold path — regex
        // server_names are rare; the hot exact/wildcard path stays zero-alloc)
        let hl = h.to_lowercase();
        for s in &self.servers {
            for n in &s.server_name {
                let Some(pat) = n.strip_prefix('~') else {
                    continue;
                };
                if let Some(re) = server_name_regex(pat) {
                    if re.is_match(&hl) {
                        return s;
                    }
                }
            }
        }
        // 5. default server (per-listener: default_idx)
        &self.servers[default_idx]
    }

    /// Listener-scoped server selection (mirrors the nginx per-addr_conf
    /// virtual_names scoping — ngx_http_find_virtual_server and
    /// ngx_http_ssl_servername search `hc->addr_conf->virtual_names`, so
    /// another listener's server_name can never capture this connection).
    /// `group` holds the global server indices sharing the connection's
    /// listener; `default_idx` is the fallback (a global index — the
    /// listener's default server). Same priority as find_server_for:
    /// exact → leading wildcard → trailing wildcard → regex (declaration
    /// order) → default.
    pub fn find_server_in_group(
        &self,
        group: &[usize],
        host: Option<&str>,
        default_idx: usize,
    ) -> &ServerConfig {
        let default_idx = default_idx.min(self.servers.len() - 1);
        let Some(raw) = host else {
            return &self.servers[default_idx];
        };
        // port-stripped matching host (cf. ngx_http_validate_host)
        let h = strip_host_port(raw);
        if h.is_empty() {
            return &self.servers[default_idx];
        }
        // 1-3. exact/wildcard within the group (match indices are relative
        // to the group iteration — remapped to global server indices)
        if let Some(rel) =
            match_wildcard_names(group.iter().map(|&i| &self.servers[i].server_name[..]), h)
        {
            return &self.servers[group[rel]];
        }
        // 4. regex server_name within the group (declaration order — the
        // lowercase copy is built only here, cold path, as find_server_for)
        let hl = h.to_lowercase();
        for &i in group {
            for n in &self.servers[i].server_name {
                let Some(pat) = n.strip_prefix('~') else {
                    continue;
                };
                if let Some(re) = server_name_regex(pat) {
                    if re.is_match(&hl) {
                        return &self.servers[i];
                    }
                }
            }
        }
        // 5. default server (per-listener: default_idx)
        &self.servers[default_idx]
    }

    /// Upstream group lookup (a proxy_pass host matching a group
    /// name; mirrors ngx_http_upstream_get_by_name — deviation:
    /// case-sensitive exact matching, nginx is case-insensitive).
    pub fn find_upstream(&self, name: &str) -> Option<usize> {
        self.upstreams.iter().position(|u| u.name == name)
    }

    /// Location selection (mirrors ngx_http_core_find_location +
    /// find_static_location semantics):
    /// exact (`=`) wins immediately > `^~` longest prefix (skips
    /// regex — mirrors noregex) > first regex hit in declaration
    /// order > longest prefix. Returns `None` when no location is
    /// configured → the http layer uses the server default.
    pub fn find_location<'a>(
        &self,
        server: &'a ServerConfig,
        uri_path: &str,
    ) -> Option<&'a LocationConfig> {
        let mut exact: Option<&LocationConfig> = None;
        let mut best: Option<&LocationConfig> = None;
        for loc in &server.locations {
            match loc.kind {
                LocationKind::Exact => {
                    if uri_path == loc.prefix {
                        exact = Some(loc);
                    }
                }
                LocationKind::Prefix | LocationKind::PreferPrefix => {
                    if uri_path.starts_with(loc.prefix.as_str()) {
                        best = match best {
                            None => Some(loc),
                            Some(b) if loc.prefix.len() > b.prefix.len() => Some(loc),
                            Some(b) => Some(b),
                        };
                    }
                }
                LocationKind::Regex | LocationKind::RegexCaseInsensitive => {
                    // regex evaluated later (prefix/exact first)
                }
                LocationKind::Named => {
                    // named locations never participate in URI matching (cf.
                    // ngx_http_named_location is only reached via internal redirect)
                }
            }
        }
        if exact.is_some() {
            return exact;
        }
        if let Some(b) = best {
            if b.kind == LocationKind::PreferPrefix {
                return Some(b);
            }
        }
        for loc in &server.locations {
            if let Some(re) = loc.regex.as_ref() {
                if re.is_match(uri_path) {
                    return Some(loc);
                }
            }
        }
        best
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    NoServer,
    ServerNoBlock,
    ListenMissing,
    ListenInvalid(String),
    LocationNoPrefix,
    LocationNoBlockArg(String),
    LocationInvalid(String),
    AccessLogNoPath,
    ErrorPageInvalid(String),
    SizeInvalid(String),
    TryFilesInvalid(String),
    ProxyPassInvalid(String),
    AddressInvalid(String),
    UpstreamNoBlock,
    UpstreamInvalid(String),
    TimeInvalid(String),
    /// Unknown directive (mirrors nginx EMERG "unknown directive
    /// \"%V\", in %V" — removing a module makes its directives
    /// unknown: a direct consequence of registry dispatch)
    UnknownDirective(String),
    /// Invalid server_name (mirrors the ngx_http_core_server_name
    /// EMERG "server name \"%V\" is invalid")
    ServerNameInvalid(String),
    /// Invalid `if_modified_since` value (mirrors ngx_conf_set_enum_slot
    /// rejecting values outside off/exact/before)
    ImsModeInvalid(String),
    /// Invalid `resolver` parameter (mirrors ngx_resolver.c EMERG
    /// "invalid parameter: %V" for bad ipv4=/ipv6= values, plus the
    /// `"ipv4" and "ipv6" cannot both be "off"` check)
    ResolverInvalidParam(String),
    /// Invalid `resolver` address argument (mirrors the
    /// `%s in resolver "%V"` EMERG on ngx_parse_url failure —
    /// nginx accepts IP literals only)
    ResolverAddressInvalid(String),
    /// Duplicate `resolver` directive at one level (mirrors
    /// ngx_http_core_resolver's "is duplicate" return)
    ResolverDuplicate,
    /// Invalid `max_ranges` argument (mirrors ngx_conf_set_num_slot
    /// EMERG "the argument \"%V\" must be a number")
    MaxRangesInvalid(String),
    /// Duplicate `default_server` flag for one address:port
    /// (mirrors ngx_http.c:1305-1317 EMERG "a duplicate default
    /// server for %V")
    DuplicateDefaultServer(String),
    /// Invalid `log_format` definition (unknown variable / bad
    /// escape value / duplicate format name)
    LogFormatInvalid(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::NoServer => write!(f, "no server directive in http block"),
            ConfigError::ServerNoBlock => write!(f, "server directive requires a block"),
            ConfigError::ListenMissing => write!(f, "server requires a listen directive"),
            ConfigError::ListenInvalid(s) => write!(f, "invalid listen address '{}'", s),
            ConfigError::LocationNoPrefix => write!(f, "location requires a prefix argument"),
            ConfigError::LocationNoBlockArg(s) => {
                write!(f, "invalid directive argument in location: {}", s)
            }
            ConfigError::LocationInvalid(s) => write!(f, "invalid location: {}", s),
            ConfigError::AccessLogNoPath => write!(f, "access_log requires a path argument"),
            ConfigError::ErrorPageInvalid(s) => write!(f, "invalid error_page: {}", s),
            ConfigError::SizeInvalid(s) => write!(f, "invalid size '{}'", s),
            ConfigError::TryFilesInvalid(s) => write!(f, "invalid try_files: {}", s),
            ConfigError::ProxyPassInvalid(s) => write!(f, "invalid proxy_pass: {}", s),
            ConfigError::AddressInvalid(s) => write!(f, "invalid address: {}", s),
            ConfigError::UpstreamNoBlock => write!(f, "upstream directive requires a block"),
            ConfigError::UpstreamInvalid(s) => write!(f, "invalid upstream: {}", s),
            ConfigError::TimeInvalid(s) => write!(f, "invalid time value: {}", s),
            ConfigError::UnknownDirective(s) => write!(f, "unknown directive {}", s),
            ConfigError::ServerNameInvalid(s) => {
                write!(f, "server name \"{}\" is invalid", s)
            }
            ConfigError::ImsModeInvalid(s) => {
                write!(
                    f,
                    "invalid value \"{}\" (if_modified_since), must be \"off\", \"exact\" or \"before\"",
                    s
                )
            }
            ConfigError::ResolverInvalidParam(s) => {
                write!(f, "invalid parameter: {} (resolver)", s)
            }
            ConfigError::ResolverAddressInvalid(s) => {
                write!(f, "invalid address in resolver \"{}\"", s)
            }
            ConfigError::ResolverDuplicate => {
                write!(f, "\"resolver\" directive is duplicate")
            }
            ConfigError::MaxRangesInvalid(s) => {
                write!(f, "the argument \"{}\" must be a number (max_ranges)", s)
            }
            ConfigError::DuplicateDefaultServer(a) => {
                write!(f, "a duplicate default server for {}", a)
            }
            ConfigError::LogFormatInvalid(s) => write!(f, "invalid log format: {}", s),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Parse the http block contents (the caller finds the `http`
/// directive in the top-level tree and passes its block). Uses the
/// default module registry (assembly entry point — mirrors
/// ngx_modules[]).
///
/// ```
/// use ngx_conf::{parse, tokenize};
/// use ngx_http::config::parse_http;
///
/// let conf = "http { server { listen 8080; } }";
/// let top = parse(&tokenize(conf).unwrap()).unwrap();
/// let http_block = top[0].block.as_deref().unwrap();
/// let cfg = parse_http(http_block).unwrap();
/// assert_eq!(cfg.servers[0].listen.port(), 8080);
/// ```
pub fn parse_http(block: &[Directive]) -> Result<HttpConfig, ConfigError> {
    parse_http_with(block, &default_registry())
}

/// Parse an http block with a custom registry (**module assembly** —
/// adding/removing modules changes the available directives and
/// phase behavior; mirrors nginx's build-time auto/modules
/// selection).
pub fn parse_http_with(
    block: &[Directive],
    reg: &ModuleRegistry,
) -> Result<HttpConfig, ConfigError> {
    let mut servers = Vec::new();
    let mut access_log = None;
    let mut log_formats: Vec<(String, crate::access_log::LogFormat)> = Vec::new();
    let mut error_pages = Vec::new();
    let mut client_max_body_size = DEFAULT_CLIENT_MAX_BODY_SIZE;
    let mut gzip_over = GzipOverride::default();
    let mut sub_filter_over = SubFilterOverride::default();
    let mut upstreams = Vec::new();
    let mut module_kv = Vec::new();
    let mut keepalive_timeout: Option<Duration> = None;
    let mut client_header_timeout: Option<Duration> = None;
    let mut sendfile: Option<bool> = None;
    let mut proxy_intercept_errors: Option<bool> = None;
    let mut ims_mode = ImsMode::default();
    let mut resolver: Option<ResolverConfig> = None;
    let mut resolver_timeout: Option<Duration> = None;
    let mut max_ranges = DEFAULT_MAX_RANGES;
    let mut next_upstream = DEFAULT_NEXT_UPSTREAM;
    let mut next_upstream_tries = 0u32;
    let mut next_upstream_timeout = Duration::ZERO;
    // directive registry dispatch (cf. ngx_conf_file dispatching by the ngx_command_t registry;
    // unknown directive → error, cf. the nginx EMERG "unknown directive")
    for d in block {
        let m = reg
            .find_command(&d.name, CmdContext::Http)
            .ok_or_else(|| unknown_directive(d))?;
        let mut scope = ScopeMut::http(HttpScope {
            servers: &mut servers,
            access_log: &mut access_log,
            log_formats: &mut log_formats,
            error_pages: &mut error_pages,
            client_max_body_size: &mut client_max_body_size,
            gzip_over: &mut gzip_over,
            sub_filter_over: &mut sub_filter_over,
            upstreams: &mut upstreams,
            module_kv: &mut module_kv,
            keepalive_timeout: &mut keepalive_timeout,
            client_header_timeout: &mut client_header_timeout,
            sendfile: &mut sendfile,
            proxy_intercept_errors: &mut proxy_intercept_errors,
            if_modified_since: &mut ims_mode,
            resolver: &mut resolver,
            resolver_timeout: &mut resolver_timeout,
            max_ranges: &mut max_ranges,
            next_upstream: &mut next_upstream,
            next_upstream_tries: &mut next_upstream_tries,
            next_upstream_timeout: &mut next_upstream_timeout,
        });
        m.apply_command(d, &mut scope, reg)?;
    }
    if servers.is_empty() {
        return Err(ConfigError::NoServer);
    }
    // default_server flag duplicate check (cf. ngx_http.c 1305-1317:
    // at most one default_server per address:port — duplicate → EMERG)
    let mut flagged_addrs: Vec<SocketAddr> = Vec::new();
    for s in &servers {
        if !s.default_server {
            continue;
        }
        if flagged_addrs.contains(&s.listen) {
            return Err(ConfigError::DuplicateDefaultServer(s.listen.to_string()));
        }
        flagged_addrs.push(s.listen);
    }
    // http-level gzip: default base + this level's override
    let mut gzip = crate::gzip::GzipConfig::default();
    gzip_over.apply(&mut gzip);
    // log_format duplicate-name check (cf. the ngx_http_log_module duplicate rejection)
    for (i, (name, _)) in log_formats.iter().enumerate() {
        if log_formats[..i].iter().any(|(n, _)| n == name) {
            return Err(ConfigError::LogFormatInvalid(format!(
                "duplicate log format \"{}\"",
                name
            )));
        }
    }
    Ok(HttpConfig {
        servers,
        access_log,
        log_formats,
        error_pages,
        client_max_body_size,
        gzip,
        upstreams,
        module_kv,
        keepalive_timeout,
        client_header_timeout,
        sendfile,
        proxy_intercept_errors,
        if_modified_since: ims_mode,
        sub_filter: sub_filter_over,
        resolver,
        resolver_timeout,
        max_ranges,
        next_upstream,
        next_upstream_tries,
        next_upstream_timeout,
    })
}

/// Unknown-directive error (mirrors a subset of nginx's EMERG
/// `unknown directive "%V"` format: directive name + line number; the
/// file path is carried by the caller's error context).
fn unknown_directive(d: &Directive) -> ConfigError {
    ConfigError::UnknownDirective(format!("\"{}\" (line {})", d.name, d.line))
}

/// gzip directive group parsing (mirrors ngx_http_gzip_module's
/// directive set).
pub(crate) fn apply_gzip_directive(
    d: &Directive,
    over: &mut GzipOverride,
) -> Result<(), ConfigError> {
    match d.name.as_str() {
        "gzip" => over.enabled = Some(parse_bool_flag(d, "gzip")?),
        "gzip_types" => {
            if d.args.is_empty() {
                return Err(ConfigError::LocationNoBlockArg("gzip_types".into()));
            }
            // duplicate MIME skipped (cf. the types_slot WARN + goto
            // next — case-insensitive dedup, order kept)
            let mut seen: Vec<String> = Vec::with_capacity(d.args.len());
            for t in &d.args {
                if !seen.iter().any(|s| s.eq_ignore_ascii_case(t)) {
                    seen.push(t.clone());
                }
            }
            over.types = Some(seen);
        }
        "gzip_min_length" => {
            let s = first_arg(d, "gzip_min_length")?;
            over.min_length = Some(s.parse().map_err(|_| ConfigError::SizeInvalid(s.clone()))?);
        }
        "gzip_comp_level" => {
            let s = first_arg(d, "gzip_comp_level")?;
            let n: u32 = s.parse().map_err(|_| ConfigError::SizeInvalid(s.clone()))?;
            // cf. the nginx comp_level range 1-9
            if n > 9 {
                return Err(ConfigError::SizeInvalid(s));
            }
            over.comp_level = Some(n);
        }
        "gzip_vary" => over.vary = Some(parse_bool_flag(d, "gzip_vary")?),
        _ => {}
    }
    Ok(())
}

/// sub_filter directive parsing (mirrors ngx_http_sub_filter_module's
/// directive group: `sub_filter string replacement;` (TAKE2) /
/// `sub_filter_types mime...` / `sub_filter_once on|off`).
pub(crate) fn apply_sub_filter_directive(
    d: &Directive,
    over: &mut SubFilterOverride,
) -> Result<(), ConfigError> {
    match d.name.as_str() {
        "sub_filter" => {
            if d.args.len() != 2 {
                return Err(ConfigError::LocationNoBlockArg(
                    "sub_filter requires string and replacement".into(),
                ));
            }
            let mut subs = over.subs.clone().unwrap_or_default();
            subs.push((d.args[0].clone(), d.args[1].clone()));
            over.subs = Some(subs);
        }
        "sub_filter_types" => {
            if d.args.is_empty() {
                return Err(ConfigError::LocationNoBlockArg("sub_filter_types".into()));
            }
            over.types = Some(d.args.clone());
        }
        "sub_filter_once" => {
            over.once = Some(parse_bool_flag(d, "sub_filter_once")?);
        }
        _ => {}
    }
    Ok(())
}

/// Concat directive-group parsing (mirrors ngx_http_concat_module:
/// `concat on|off;` / `concat_files file...;` / `concat_unique
/// on|off;` / `concat_delimiter string;`).
pub(crate) fn apply_concat_directive(
    d: &Directive,
    over: &mut ConcatOverride,
) -> Result<(), ConfigError> {
    match d.name.as_str() {
        "concat" => over.enabled = Some(parse_bool_flag(d, "concat")?),
        "concat_files" => {
            if d.args.is_empty() {
                return Err(ConfigError::LocationNoBlockArg("concat_files".into()));
            }
            over.files = Some(d.args.clone());
        }
        "concat_unique" => over.unique = Some(parse_bool_flag(d, "concat_unique")?),
        "concat_delimiter" => {
            over.delimiter = Some(first_arg(d, "concat_delimiter")?);
        }
        _ => {}
    }
    Ok(())
}

/// Size directive parsing (subset of ngx_parse_size): decimal byte
/// count + optional `k`/`K`/`m`/`M` suffix (base 1024).
pub(crate) fn parse_size(d: &Directive, what: &str) -> Result<u64, ConfigError> {
    let s = first_arg(d, what)?;
    let (digits, mult) = match s.bytes().last() {
        Some(b'k') | Some(b'K') => (&s[..s.len() - 1], 1024u64),
        Some(b'm') | Some(b'M') => (&s[..s.len() - 1], 1024 * 1024),
        _ => (s.as_str(), 1u64),
    };
    let n: u64 = digits
        .parse()
        .map_err(|_| ConfigError::SizeInvalid(s.clone()))?;
    Ok(n.saturating_mul(mult))
}

/// error_page directive parsing (mirrors ngx_http_core_module's
/// error_page handling): `error_page 404 403 [=CODE| =] target;`
/// - leading numeric arguments = status code list
/// - `=CODE` / `=` → overwrite (bare `=` = 200)
/// - last argument = target (`/uri`, `@name`, `http(s)://...`)
pub(crate) fn parse_error_page(d: &Directive) -> Result<ErrorPageConfig, ConfigError> {
    let mut codes: Vec<u16> = Vec::new();
    let mut overwrite: Option<u16> = None;
    let mut target: Option<String> = None;

    for a in &d.args {
        if target.is_some() {
            return Err(ConfigError::ErrorPageInvalid(format!(
                "unexpected argument '{}' after target",
                a
            )));
        }
        if let Some(rest) = a.strip_prefix('=') {
            overwrite = Some(if rest.is_empty() {
                200
            } else {
                rest.parse()
                    .map_err(|_| ConfigError::ErrorPageInvalid(a.clone()))?
            });
        } else if !a.is_empty() && a.chars().all(|c| c.is_ascii_digit()) {
            codes.push(
                a.parse()
                    .map_err(|_| ConfigError::ErrorPageInvalid(a.clone()))?,
            );
        } else {
            target = Some(a.clone());
        }
    }

    if codes.is_empty() {
        return Err(ConfigError::ErrorPageInvalid("no status codes".into()));
    }
    let target = target.ok_or_else(|| ConfigError::ErrorPageInvalid("no target".into()))?;
    Ok(ErrorPageConfig {
        codes,
        overwrite,
        target,
    })
}

/// access_log directive parsing (mirrors ngx_http_log_module):
/// - `access_log off;` → None
/// - `access_log path;` → combined (default format)
/// - `access_log path combined;` → Combined (the only named format;
///   unknown format names warn and fall back to combined)
pub(crate) fn parse_access_log(d: &Directive) -> Result<Option<AccessLogConfig>, ConfigError> {
    let first = d.args.first().map(String::as_str);
    match first {
        None => Err(ConfigError::AccessLogNoPath),
        Some("off") => Ok(None),
        Some(path) => {
            // format name freely parsed (cf. the ngx_http_log_module format slot —
            // the LOG phase resolves log_formats; unknown names fall back to combined)
            let format = d
                .args
                .get(1)
                .cloned()
                .unwrap_or_else(|| "combined".to_string());
            Ok(Some(AccessLogConfig {
                path: PathBuf::from(path),
                format,
            }))
        }
    }
}

/// host[:port] splitting (subset of ngx_parse_url; IPv6 `[..]`
/// supported). `ctx` is the error context (the full directive
/// string).
fn split_hostport(hostport: &str, ctx: &str) -> Result<(String, u16), ConfigError> {
    let (host, port) = if hostport.starts_with('[') {
        let end = hostport
            .find(']')
            .ok_or_else(|| ConfigError::AddressInvalid(format!("unterminated '[' in '{}'", ctx)))?;
        let h = &hostport[1..end];
        let after = &hostport[end + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse::<u16>().map_err(|_| {
                ConfigError::AddressInvalid(format!("invalid port '{}' in '{}'", p, ctx))
            })?,
            None => 80,
        };
        (h, port)
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (
                h,
                p.parse::<u16>().map_err(|_| {
                    ConfigError::AddressInvalid(format!("invalid port '{}' in '{}'", p, ctx))
                })?,
            ),
            None => (hostport, 80),
        }
    };
    if host.is_empty() {
        return Err(ConfigError::AddressInvalid(format!(
            "empty host in '{}'",
            ctx
        )));
    }
    Ok((host.to_string(), port))
}

/// proxy_pass parsing (subset of ngx_http_proxy_module's URL):
/// `http://host[:port][/uri]`; IPv6 supported as
/// `http://[::1]:8080/x`.
pub(crate) fn parse_proxy_pass(d: &Directive) -> Result<ProxyPassConfig, ConfigError> {
    let s = first_arg(d, "proxy_pass")?;
    let rest = if let Some(r) = s.strip_prefix("http://") {
        r
    } else if s.starts_with("https://") {
        return Err(ConfigError::ProxyPassInvalid(
            "https scheme requires TLS upstream support (not implemented)".into(),
        ));
    } else {
        return Err(ConfigError::ProxyPassInvalid(format!(
            "unsupported scheme in '{}'",
            s
        )));
    };
    // URI part: from the first '/' (cf. the nginx URL split); the rest is host[:port]
    let (hostport, uri) = match rest.find('/') {
        Some(p) => (&rest[..p], Some(rest[p..].to_string())),
        None => (rest, None),
    };
    if hostport.is_empty() {
        return Err(ConfigError::ProxyPassInvalid(format!("no host in '{}'", s)));
    }
    let (host, port) = split_hostport(hostport, &s)?;
    Ok(ProxyPassConfig { host, port, uri })
}

/// `fastcgi_pass host:port` parse (cf. ngx_http_fastcgi_module's
/// pass target; v1 scope: an IP-literal target — the resolver /
/// unix-socket forms are deferred, the error names the directive for
/// the config-check message).
pub(crate) fn parse_fastcgi_pass(d: &Directive) -> Result<String, ConfigError> {
    let s = first_arg(d, "fastcgi_pass")?;
    // the target spec must parse as a unix-socket path (`unix:/path`) or
    // an IP-literal `host:port` (cf. the vendor's ngx_sockaddr_t target —
    // no URI part); the raw spec is stored and interpreted by the
    // request-time pipeline ([`FastcgiTarget::parse`])
    if FastcgiTarget::parse(&s).is_none() {
        return Err(ConfigError::LocationInvalid(format!(
            "fastcgi_pass takes a unix socket path ('unix:/path') or an IP-literal host:port, got '{}'",
            s
        )));
    }
    Ok(s.clone())
}

/// `fastcgi_param name value` parse (cf. ngx_http_fastcgi_module's
/// param list; v1 scope: literal values — variable expansion in the
/// value is deferred).
pub(crate) fn parse_fastcgi_param(d: &Directive) -> Result<(String, String), ConfigError> {
    let name = first_arg(d, "fastcgi_param")?;
    let value = d.args.get(1).cloned().ok_or_else(|| {
        ConfigError::LocationInvalid("fastcgi_param requires a name and a value".to_string())
    })?;
    if name.is_empty() || value.is_empty() {
        return Err(ConfigError::LocationInvalid(
            "fastcgi_param requires a non-empty name and value".to_string(),
        ));
    }
    Ok((name, value))
}

/// `fastcgi_split_path_info regex` parse (cf. ngx_http_fastcgi_module's
/// split regex — the URI splits into script name + path info; compiled
/// at config time, failure → ConfigError).
pub(crate) fn parse_fastcgi_split_path_info(d: &Directive) -> Result<CompiledRegex, ConfigError> {
    let s = first_arg(d, "fastcgi_split_path_info")?;
    CompiledRegex::new(&s, false)
}

/// `fastcgi_index name` parse (cf. ngx_http_fastcgi_module's raw string
/// slot — `ngx_conf_set_str_slot`, no validation; the value appends to a
/// script whose URI ends with '/').
pub(crate) fn parse_fastcgi_index(d: &Directive) -> Result<String, ConfigError> {
    first_arg(d, "fastcgi_index")
}

/// Upstream block parsing (subset of `ngx_http_upstream.c`'s server
/// directive): `server addr[:port] [weight=N] ...;`.
///
/// weight takes effect through weighted round-robin scheduling
/// (http_server `rr_pick`); max_fails/fail_timeout drive the health
/// marking exclusion window (http_server peer health); `backups` is
/// not implemented.
pub(crate) fn parse_upstream(
    name: &str,
    block: &[Directive],
) -> Result<UpstreamConfig, ConfigError> {
    let mut servers = Vec::new();
    let mut ka = 0usize;
    let mut algorithm = UpstreamAlgorithm::default();
    let mut alg_set = false;
    // method directive flag setting (cf. each *_module's duplicate rejection semantics)
    let set_alg = |alg: UpstreamAlgorithm,
                   set: &mut bool,
                   cur: &mut UpstreamAlgorithm|
     -> Result<(), ConfigError> {
        if *set {
            return Err(ConfigError::UpstreamInvalid(
                "duplicate method directive in upstream".into(),
            ));
        }
        *set = true;
        *cur = alg;
        Ok(())
    };
    for d in block {
        match d.name.as_str() {
            "server" => {
                let arg = first_arg(d, "server")?;
                let (host, port) = split_hostport(&arg, &format!("upstream {} {}", name, arg))?;
                let mut weight = 1u32;
                // health-marking parameters (cf. ngx_http_upstream_round_robin
                // 405-406 defaults: max_fails=1 / fail_timeout=10s)
                let mut max_fails = 1u32;
                let mut fail_timeout = Duration::from_secs(10);
                let mut down = false;
                for a in &d.args[1..] {
                    if let Some(w) = a.strip_prefix("weight=") {
                        weight = w.parse::<u32>().map_err(|_| {
                            ConfigError::UpstreamInvalid(format!("invalid weight '{}'", w))
                        })?;
                        if weight == 0 {
                            return Err(ConfigError::UpstreamInvalid("weight must be >= 1".into()));
                        }
                    } else if let Some(v) = a.strip_prefix("max_fails=") {
                        max_fails = v.parse().map_err(|_| {
                            ConfigError::UpstreamInvalid(format!("invalid max_fails '{}'", v))
                        })?;
                    } else if let Some(v) = a.strip_prefix("fail_timeout=") {
                        fail_timeout = parse_time_value(v, "fail_timeout")?;
                    } else if a == "down" {
                        down = true;
                    }
                    // backups: parsed but unused (cf. the backup semantics deferred)
                }
                servers.push(UpstreamServer {
                    host,
                    port,
                    weight,
                    max_fails,
                    fail_timeout,
                    down,
                });
            }
            // scheduling-algorithm method directives (cf. ngx_http_upstream_*_module)
            "least_conn" => set_alg(UpstreamAlgorithm::LeastConn, &mut alg_set, &mut algorithm)?,
            "ip_hash" => set_alg(UpstreamAlgorithm::IpHash, &mut alg_set, &mut algorithm)?,
            "hash" => {
                let key = first_arg(d, "hash")?.to_string();
                // consistent parameter parsed but not implemented (ketama ring deviation — noted in docs)
                set_alg(
                    UpstreamAlgorithm::Hash { key },
                    &mut alg_set,
                    &mut algorithm,
                )?
            }
            "random" => set_alg(UpstreamAlgorithm::Random, &mut alg_set, &mut algorithm)?,
            // cf. the ngx_http_upstream_keepalive_module keepalive directive
            "keepalive" => {
                let n: usize = first_arg(d, "keepalive")?
                    .parse()
                    .map_err(|_| ConfigError::UpstreamInvalid("invalid keepalive count".into()))?;
                ka = n;
            }
            _ => {
                ngx_core::ngx_warn!("upstream {}: ignoring unknown directive '{}'", name, d.name);
            }
        }
    }
    if servers.is_empty() {
        return Err(ConfigError::UpstreamInvalid(format!(
            "upstream '{}' has no server entries",
            name
        )));
    }
    Ok(UpstreamConfig {
        name: name.to_string(),
        servers,
        keepalive: ka,
        algorithm,
    })
}

/// Time value parsing (subset of ngx_parse_time): `Ns`/`Nm`/`Nh`/
/// `Nms`/bare number (seconds). 0 is valid (nginx treats 0 as
/// disable for some directives — current semantics: 0 means
/// immediate timeout; disable semantics deferred).
pub(crate) fn parse_time_value(s: &str, what: &str) -> Result<Duration, ConfigError> {
    let (num, mult): (&str, Duration) = if let Some(v) = s.strip_suffix("ms") {
        (v, Duration::from_millis(1))
    } else if let Some(v) = s.strip_suffix('s') {
        (v, Duration::from_secs(1))
    } else if let Some(v) = s.strip_suffix('m') {
        (v, Duration::from_secs(60))
    } else if let Some(v) = s.strip_suffix('h') {
        (v, Duration::from_secs(3600))
    } else {
        (s, Duration::from_secs(1))
    };
    let n: u32 = num
        .trim()
        .parse()
        .map_err(|_| ConfigError::TimeInvalid(format!("{}: '{}'", what, s)))?;
    Ok(mult * n)
}

/// Proxy timeout directive dispatch (mirrors
/// proxy_connect_timeout/read/send).
pub(crate) fn apply_proxy_timeout(
    d: &Directive,
    over: &mut ProxyTimeoutOverride,
) -> Result<(), ConfigError> {
    let what = d.name.as_str();
    let v = parse_time_value(&first_arg(d, what)?, what)?;
    match what {
        "proxy_connect_timeout" => over.connect = Some(v),
        "proxy_read_timeout" => over.read = Some(v),
        "proxy_send_timeout" => over.send = Some(v),
        _ => unreachable!(),
    }
    Ok(())
}

/// FastCGI timeout directive dispatch (mirrors
/// fastcgi_connect_timeout/read/send — the ngx_http_fastcgi_module
/// timeout conf).
pub(crate) fn apply_fastcgi_timeout(
    d: &Directive,
    over: &mut FastcgiTimeoutOverride,
) -> Result<(), ConfigError> {
    let what = d.name.as_str();
    let v = parse_time_value(&first_arg(d, what)?, what)?;
    match what {
        "fastcgi_connect_timeout" => over.connect = Some(v),
        "fastcgi_read_timeout" => over.read = Some(v),
        "fastcgi_send_timeout" => over.send = Some(v),
        _ => unreachable!(),
    }
    Ok(())
}

/// Parse a server block (registry dispatch — mirrors parse_server's
/// ngx_conf block handling; the core module's "server" directive
/// recurses into this function).
pub(crate) fn parse_server_with(
    block: &[Directive],
    reg: &ModuleRegistry,
) -> Result<ServerConfig, ConfigError> {
    let mut listen: Option<(SocketAddr, bool)> = None;
    let mut reuseport = false;
    let mut ssl_certificate: Option<PathBuf> = None;
    let mut ssl_certificate_key: Option<PathBuf> = None;
    let mut server_name = Vec::new();
    let mut root: Option<PathBuf> = None;
    let mut index: Option<Vec<String>> = None;
    let mut locations = Vec::new();
    let mut etag = false;
    let mut autoindex = false;
    let mut error_pages: Option<Vec<ErrorPageConfig>> = None;
    let mut client_max_body_size: Option<u64> = None;
    let mut gzip_over = GzipOverride::default();
    let mut sub_filter_over = SubFilterOverride::default();
    let mut proxy_pass: Option<ProxyPassConfig> = None;
    let mut fastcgi = FastcgiConf::default();
    let mut proxy_timeout_over = ProxyTimeoutOverride::default();
    let mut keepalive_timeout: Option<Duration> = None;
    let mut client_header_timeout: Option<Duration> = None;
    let mut sendfile: Option<bool> = None;
    let mut proxy_intercept_errors: Option<bool> = None;
    let mut ims_mode: Option<ImsMode> = None;
    let mut resolver: Option<ResolverConfig> = None;
    let mut resolver_timeout: Option<Duration> = None;
    let mut max_ranges: Option<u64> = None;
    let mut default_server = false;
    let mut next_upstream: Option<u32> = None;
    let mut next_upstream_tries: Option<u32> = None;
    let mut next_upstream_timeout: Option<Duration> = None;

    for d in block {
        let m = reg
            .find_command(&d.name, CmdContext::Server)
            .ok_or_else(|| unknown_directive(d))?;
        let mut scope = ScopeMut::server(ServerScope {
            listen: &mut listen,
            reuseport: &mut reuseport,
            ssl_certificate: &mut ssl_certificate,
            ssl_certificate_key: &mut ssl_certificate_key,
            server_name: &mut server_name,
            root: &mut root,
            index: &mut index,
            etag: &mut etag,
            autoindex: &mut autoindex,
            error_pages: &mut error_pages,
            client_max_body_size: &mut client_max_body_size,
            gzip_over: &mut gzip_over,
            sub_filter_over: &mut sub_filter_over,
            proxy_pass: &mut proxy_pass,
            fastcgi: &mut fastcgi,
            proxy_timeout: &mut proxy_timeout_over,
            locations: &mut locations,
            keepalive_timeout: &mut keepalive_timeout,
            client_header_timeout: &mut client_header_timeout,
            sendfile: &mut sendfile,
            proxy_intercept_errors: &mut proxy_intercept_errors,
            if_modified_since: &mut ims_mode,
            resolver: &mut resolver,
            resolver_timeout: &mut resolver_timeout,
            max_ranges: &mut max_ranges,
            default_server: &mut default_server,
            next_upstream: &mut next_upstream,
            next_upstream_tries: &mut next_upstream_tries,
            next_upstream_timeout: &mut next_upstream_timeout,
        });
        m.apply_command(d, &mut scope, reg)?;
    }

    let (listen, ssl) = listen.ok_or(ConfigError::ListenMissing)?;
    Ok(ServerConfig {
        listen,
        ssl,
        reuseport,
        ssl_certificate,
        ssl_certificate_key,
        server_name,
        root: root.unwrap_or_else(|| PathBuf::from(DEFAULT_ROOT)),
        index: index.unwrap_or_else(|| vec![DEFAULT_INDEX.to_string()]),
        locations,
        etag,
        if_modified_since: ims_mode,
        autoindex,
        error_pages,
        client_max_body_size,
        gzip: gzip_over,
        sub_filter: sub_filter_over,
        proxy_pass,
        fastcgi,
        proxy_timeout: proxy_timeout_over,
        keepalive_timeout,
        client_header_timeout,
        sendfile,
        proxy_intercept_errors,
        resolver,
        resolver_timeout,
        max_ranges,
        default_server,
        next_upstream,
        next_upstream_tries,
        next_upstream_timeout,
    })
}

/// on/off boolean directive parsing (mirrors ngx_conf_parse's
/// on/off flag).
pub(crate) fn parse_bool_flag(d: &Directive, what: &str) -> Result<bool, ConfigError> {
    match d.args.first().map(String::as_str) {
        Some("on") => Ok(true),
        Some("off") => Ok(false),
        _ => Err(ConfigError::LocationNoBlockArg(what.to_string())),
    }
}

/// listen parsing (subset of ngx_listen semantics):
/// - `8080` → 0.0.0.0:8080 (mirrors nginx's default-address behavior)
/// - `127.0.0.1:8080` / `[::1]:8080` → explicit address
/// - `... ssl` argument → TLS flag (mirrors the listen ssl argument)
pub(crate) fn parse_listen(d: &Directive) -> Result<(SocketAddr, bool, bool), ConfigError> {
    let s = first_arg(d, "listen")?;
    let ssl = d.args[1..].iter().any(|a| a == "ssl");
    // reuseport parameter (cf. ngx_listening_t.reuseport — the listen directive
    // parameter-set subset: ssl/reuseport)
    let reuseport = d.args[1..].iter().any(|a| a == "reuseport");
    // bare port
    if let Ok(port) = s.parse::<u16>() {
        return Ok((SocketAddr::from(([0, 0, 0, 0], port)), ssl, reuseport));
    }
    Ok((
        s.parse::<SocketAddr>()
            .map_err(|_| ConfigError::ListenInvalid(s))?,
        ssl,
        reuseport,
    ))
}

/// Parse a location directive (modifiers resolved into structure
/// logic; block directives dispatched through the registry — mirrors
/// parse_location's ngx_conf block handling).
pub(crate) fn parse_location_with(
    d: &Directive,
    reg: &ModuleRegistry,
) -> Result<LocationConfig, ConfigError> {
    // modifier parsing (cf. the ngx_http_core_location branches):
    // - two-arg form (`location = /x`): the first arg must be a valid modifier, otherwise
    //   EMERG "invalid location modifier"
    // - single/multi-arg other forms (the nginx else branch takes only value[1], extra args
    //   ignored — quirk replicated): glued prefix stripping (`=/x`, `^~/x`,
    //   `~x`, `~*x`); otherwise the whole token is the prefix
    if d.args.is_empty() {
        return Err(ConfigError::LocationNoPrefix);
    }
    let (kind, prefix) = if d.args.len() == 2 {
        match d.args[0].as_str() {
            "=" => (LocationKind::Exact, d.args[1].clone()),
            "^~" => (LocationKind::PreferPrefix, d.args[1].clone()),
            "~" => (LocationKind::Regex, d.args[1].clone()),
            "~*" => (LocationKind::RegexCaseInsensitive, d.args[1].clone()),
            other => {
                return Err(ConfigError::LocationInvalid(format!(
                    "invalid location modifier \"{}\"",
                    other
                )))
            }
        }
    } else {
        let token = d.args[0].as_str();
        // order-sensitive: ~* judged before ~ (cf. nginx checking data[1] after data[0]=='~')
        if let Some(rest) = token.strip_prefix('=') {
            (LocationKind::Exact, rest.to_string())
        } else if let Some(rest) = token.strip_prefix("^~") {
            (LocationKind::PreferPrefix, rest.to_string())
        } else if let Some(rest) = token.strip_prefix("~*") {
            (LocationKind::RegexCaseInsensitive, rest.to_string())
        } else if let Some(rest) = token.strip_prefix('~') {
            (LocationKind::Regex, rest.to_string())
        } else if let Some(rest) = token.strip_prefix('@') {
            // named location (cf. the ngx_http_core_location '@' branch:
            // clcf->named = 1; the two-arg `= @x` form is not recognized — cf. the nginx
            // modifier branch having no '@' check)
            (LocationKind::Named, rest.to_string())
        } else {
            (LocationKind::Prefix, token.to_string())
        }
    };
    // regex compilation (parse time — cf. the ngx_http_core_regex compile-failure EMERG)
    let compiled = match kind {
        LocationKind::Regex => Some(compile_regex(&prefix, false)?),
        LocationKind::RegexCaseInsensitive => Some(compile_regex(&prefix, true)?),
        _ => None,
    };
    let mut root = None;
    let mut index = None;
    let mut etag = None;
    let mut autoindex = None;
    let mut error_pages: Option<Vec<ErrorPageConfig>> = None;
    let mut client_max_body_size: Option<u64> = None;
    let mut alias: Option<PathBuf> = None;
    let mut try_files: Option<Vec<String>> = None;
    let mut gzip_over = GzipOverride::default();
    let mut sub_filter_over = SubFilterOverride::default();
    let mut concat_over = ConcatOverride::default();
    let mut proxy_pass: Option<ProxyPassConfig> = None;
    let mut fastcgi = FastcgiConf::default();
    let mut proxy_timeout_over = ProxyTimeoutOverride::default();
    let mut keepalive_timeout: Option<Duration> = None;
    let mut client_header_timeout: Option<Duration> = None;
    let mut sendfile: Option<bool> = None;
    let mut proxy_intercept_errors: Option<bool> = None;
    let mut ims_mode: Option<ImsMode> = None;
    let mut resolver: Option<ResolverConfig> = None;
    let mut resolver_timeout: Option<Duration> = None;
    let mut max_ranges: Option<u64> = None;
    let mut next_upstream: Option<u32> = None;
    let mut next_upstream_tries: Option<u32> = None;
    let mut next_upstream_timeout: Option<Duration> = None;
    if let Some(block) = &d.block {
        // directive registry dispatch (cf. the ngx_command_t LOC_CONF set)
        for inner in block {
            let m = reg
                .find_command(&inner.name, CmdContext::Location)
                .ok_or_else(|| unknown_directive(inner))?;
            let mut scope = ScopeMut::location(LocationScope {
                kind,
                prefix: prefix.clone(),
                regex: compiled.clone(),
                root: &mut root,
                index: &mut index,
                etag: &mut etag,
                autoindex: &mut autoindex,
                error_pages: &mut error_pages,
                client_max_body_size: &mut client_max_body_size,
                alias: &mut alias,
                try_files: &mut try_files,
                gzip_over: &mut gzip_over,
                sub_filter_over: &mut sub_filter_over,
                concat_over: &mut concat_over,
                proxy_pass: &mut proxy_pass,
                fastcgi: &mut fastcgi,
                proxy_timeout: &mut proxy_timeout_over,
                keepalive_timeout: &mut keepalive_timeout,
                client_header_timeout: &mut client_header_timeout,
                sendfile: &mut sendfile,
                proxy_intercept_errors: &mut proxy_intercept_errors,
                if_modified_since: &mut ims_mode,
                resolver: &mut resolver,
                resolver_timeout: &mut resolver_timeout,
                max_ranges: &mut max_ranges,
                next_upstream: &mut next_upstream,
                next_upstream_tries: &mut next_upstream_tries,
                next_upstream_timeout: &mut next_upstream_timeout,
            });
            m.apply_command(inner, &mut scope, reg)?;
        }
    }
    // nginx parity check (ngx_http_proxy_module.c 4427-4446): regex
    // locations forbid the proxy_pass URI part (config-time EMERG — without a URI
    // loc_len=0 passes the whole uri through, matching this implementation's replacement branch). Regex alias
    // already supports capture variable expansion ($1..$9 — expand_alias_captures)
    if matches!(
        kind,
        LocationKind::Regex | LocationKind::RegexCaseInsensitive
    ) && proxy_pass.as_ref().and_then(|pp| pp.uri.as_ref()).is_some()
    {
        return Err(ConfigError::LocationInvalid(
            "\"proxy_pass\" cannot have URI part in location given by regular expression".into(),
        ));
    }
    Ok(LocationConfig {
        kind,
        prefix,
        regex: compiled,
        root,
        index,
        etag,
        autoindex,
        error_pages,
        client_max_body_size,
        alias,
        try_files,
        gzip: gzip_over,
        sub_filter: sub_filter_over,
        concat: concat_over,
        proxy_pass,
        fastcgi,
        proxy_timeout: proxy_timeout_over,
        keepalive_timeout,
        client_header_timeout,
        sendfile,
        proxy_intercept_errors,
        if_modified_since: ims_mode,
        resolver,
        resolver_timeout,
        max_ranges,
        next_upstream,
        next_upstream_tries,
        next_upstream_timeout,
    })
}

/// try_files argument validation (mirrors ngx_http_core_module
/// try_files' config-time errors): `$uri`, `$uri/`, `=CODE`, `/uri`
/// supported; other forms rejected.
pub(crate) fn parse_try_files(d: &Directive) -> Result<Vec<String>, ConfigError> {
    if d.args.is_empty() {
        return Err(ConfigError::TryFilesInvalid("no arguments".into()));
    }
    for a in &d.args {
        let ok = a == "$uri"
            || a == "$uri/"
            || (a.starts_with('=')
                && !a[1..].is_empty()
                && a[1..].chars().all(|c| c.is_ascii_digit()))
            || a.starts_with('/');
        if !ok {
            return Err(ConfigError::TryFilesInvalid(format!(
                "unsupported form '{}' (supported: $uri, $uri/, =CODE, /uri)",
                a
            )));
        }
    }
    Ok(d.args.clone())
}

pub(crate) fn first_arg(d: &Directive, what: &str) -> Result<String, ConfigError> {
    d.args
        .first()
        .cloned()
        .ok_or_else(|| ConfigError::LocationNoBlockArg(what.to_string()))
}

/// Regex compilation (mirrors ngx_http_core_regex's config-time PCRE
/// compile-failure EMERG; `~*` → case_insensitive). pub(crate): used
/// by http_server test construction.
pub(crate) fn compile_regex(
    pat: &str,
    case_insensitive: bool,
) -> Result<CompiledRegex, ConfigError> {
    let mut b = regex::RegexBuilder::new(pat);
    if case_insensitive {
        b.case_insensitive(true);
    }
    b.build()
        .map(CompiledRegex)
        .map_err(|e| ConfigError::LocationInvalid(format!("invalid regex '{}': {}", pat, e)))
}

/// server_name regex cache (mirrors ngx_http_core_server_name's
/// config-time PCRE compilation: invalid patterns EMERG at config
/// time — validate_server_names; at runtime the cache hit avoids
/// recompilation). Case rule mirrors nginx: a pattern containing
/// uppercase → NGX_REGEX_CASELESS.
pub(crate) fn server_name_regex(pat: &str) -> Option<CompiledRegex> {
    static CACHE: OnceLock<Mutex<HashMap<String, CompiledRegex>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    {
        let c = cache.lock().expect("sn regex cache");
        if let Some(re) = c.get(pat) {
            return Some(re.clone());
        }
    }
    let caseless = pat.chars().any(|c| c.is_uppercase());
    let re = compile_regex(pat, caseless).ok()?;
    cache
        .lock()
        .expect("sn regex cache")
        .insert(pat.to_string(), re.clone());
    Some(re)
}

/// server_name config-time validation (mirrors
/// ngx_http_core_server_name: a leading `*` requires len ≥ 3 with
/// `.` as the next character; a leading `.` requires len ≥ 2; a `~`
/// regex must be non-empty and compilable — invalid → EMERG).
pub(crate) fn validate_server_names(names: &[String]) -> Result<(), ConfigError> {
    for n in names {
        let b = n.as_bytes();
        if !b.is_empty() && b[0] == b'*' && (n.len() < 3 || b[1] != b'.') {
            return Err(ConfigError::ServerNameInvalid(n.clone()));
        }
        if !b.is_empty() && b[0] == b'.' && n.len() < 2 {
            return Err(ConfigError::ServerNameInvalid(n.clone()));
        }
        if let Some(pat) = n.strip_prefix('~') {
            if pat.is_empty() {
                return Err(ConfigError::ServerNameInvalid(n.clone()));
            }
            let caseless = pat.chars().any(|c| c.is_uppercase());
            if compile_regex(pat, caseless).is_err() {
                return Err(ConfigError::ServerNameInvalid(n.clone()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ngx_conf::{parse, tokenize};

    fn dirs(src: &str) -> Vec<Directive> {
        parse(&tokenize(src).unwrap()).unwrap()
    }

    fn http_block(src: &str) -> Vec<Directive> {
        // src is content **inside** the http block
        dirs(src)
    }

    #[test]
    fn typical_config() {
        let block = http_block(
            r#"
            server {
                listen       8080;
                server_name  localhost;
                root         html;

                location /api {
                    root /srv/api;
                }

                location / {
                    index index.html;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.servers.len(), 1);
        let s = &cfg.servers[0];
        assert_eq!(
            s.listen,
            ([0, 0, 0, 0], 8080).into(),
            "纯端口 → 0.0.0.0:8080（对照 nginx 缺省地址行为）"
        );
        assert_eq!(s.listen.to_string(), "0.0.0.0:8080");
        assert_eq!(s.server_name, vec!["localhost"]);
        assert_eq!(s.root, PathBuf::from("html"));
        assert_eq!(s.index, vec!["index.html"]);
        assert_eq!(s.locations.len(), 2);
    }

    #[test]
    fn listen_variants() {
        let block = http_block("server { listen 127.0.0.1:9090; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.servers[0].listen.to_string(), "127.0.0.1:9090");

        let block = http_block("server { listen [::1]:80; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.servers[0].listen.to_string(), "[::1]:80");
    }

    #[test]
    fn listen_invalid() {
        let block = http_block("server { listen not_an_addr; }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::ListenInvalid(_))
        ));
    }

    #[test]
    fn listen_missing() {
        let block = http_block("server { root html; }");
        assert_eq!(parse_http(&block), Err(ConfigError::ListenMissing));
    }

    #[test]
    fn location_inheritance() {
        let block = http_block(
            r#"
            server {
                listen 80;
                root /srv;
                index a.html b.html;
                location /x {
                    root /other;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let loc = cfg.find_location(s, "/x/y").unwrap();
        assert_eq!(s.effective_root(Some(loc)), Path::new("/other"));
        assert_eq!(
            s.effective_index(Some(loc)),
            vec!["a.html", "b.html"],
            "index 未覆盖 → 继承 server"
        );
    }

    #[test]
    fn longest_prefix_wins() {
        let block = http_block(
            r#"
            server {
                listen 80;
                location / { root /a; }
                location /api { root /b; }
                location /api/v2 { root /c; }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert_eq!(
            cfg.find_location(s, "/api/v2/x").unwrap().prefix,
            "/api/v2",
            "最长前缀优先"
        );
        assert_eq!(cfg.find_location(s, "/api/x").unwrap().prefix, "/api");
        assert_eq!(cfg.find_location(s, "/other").unwrap().prefix, "/");
    }

    #[test]
    fn server_name_exact_match_and_default() {
        let block = http_block(
            r#"
            server {
                listen 80;
                server_name first.example;
            }
            server {
                listen 80;
                server_name second.example;
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        assert_eq!(
            cfg.find_server(Some("second.example")).server_name,
            vec!["second.example"]
        );
        assert_eq!(
            cfg.find_server(Some("unknown.example")).server_name,
            vec!["first.example"],
            "未匹配 → 第一个 server（默认）"
        );
        assert_eq!(
            cfg.find_server(None).server_name,
            vec!["first.example"],
            "无 Host → 默认 server"
        );
    }

    /// Host port stripping (cf. ngx_http_validate_host's colon truncation).
    #[test]
    fn strip_host_port_rules() {
        assert_eq!(strip_host_port("example.com"), "example.com");
        assert_eq!(strip_host_port("example.com:8080"), "example.com");
        assert_eq!(strip_host_port("[::1]:8080"), "[::1]");
        assert_eq!(strip_host_port("[::1]"), "[::1]");
        assert_eq!(strip_host_port("example.com."), "example.com");
        assert_eq!(strip_host_port(""), "");
        assert_eq!(strip_host_port(":8080"), "");
    }

    /// Listener-scoped selection (mirrors ngx_http_find_virtual_server's
    /// per-addr_conf virtual_names scoping — another listener's
    /// server_name can never capture this connection).
    #[test]
    fn find_server_in_group_scopes_to_listener() {
        let block = http_block(
            r#"
            server {
                listen 8080;
                server_name exact.test;
            }
            server {
                listen 8080;
            }
            server {
                listen 8081;
                server_name other.test;
            }
            server {
                listen 8080;
                server_name *.wild.test;
            }
            server {
                listen 8081;
                server_name ~^re\.test$;
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        // the 8080 listener group [0, 1, 3]
        let g8080 = [0usize, 1, 3];
        assert_eq!(
            cfg.find_server_in_group(&g8080, Some("exact.test"), 1)
                .server_name,
            vec!["exact.test"],
            "精确命中"
        );
        assert_eq!(
            cfg.find_server_in_group(&g8080, Some("EXACT.TEST"), 1)
                .server_name,
            vec!["exact.test"],
            "大小写不敏感"
        );
        assert_eq!(
            cfg.find_server_in_group(&g8080, Some("x.wild.test"), 1)
                .server_name,
            vec!["*.wild.test"],
            "前导通配子域"
        );
        assert_eq!(
            cfg.find_server_in_group(&g8080, Some("wild.test"), 1)
                .server_name,
            vec!["*.wild.test"],
            "前导通配本体"
        );
        assert!(
            cfg.find_server_in_group(&g8080, Some("other.test"), 1)
                .server_name
                .is_empty(),
            "他监听器名不应命中（作用域外）→ 默认"
        );
        assert!(
            cfg.find_server_in_group(&g8080, None, 1)
                .server_name
                .is_empty(),
            "无 Host → 默认"
        );
        assert!(
            cfg.find_server_in_group(&g8080, Some(""), 1)
                .server_name
                .is_empty(),
            "空 Host → 默认"
        );
        // the 8081 listener group [2, 4]
        let g8081 = [2usize, 4];
        assert_eq!(
            cfg.find_server_in_group(&g8081, Some("other.test"), 2)
                .server_name,
            vec!["other.test"],
            "精确命中"
        );
        assert_eq!(
            cfg.find_server_in_group(&g8081, Some("re.test"), 2)
                .server_name,
            vec!["~^re\\.test$"],
            "正则命中"
        );
        assert_eq!(
            cfg.find_server_in_group(&g8081, Some("exact.test"), 2)
                .server_name,
            vec!["other.test"],
            "组外名 → 默认"
        );
    }

    /// server_name's `default_server` flag (mirrors
    /// ngx_http_core_server_name token extraction + the ngx_http.c
    /// 1305-1317 duplicate check): the flag stays out of the name
    /// list; a duplicate for one address → EMERG.
    #[test]
    fn server_name_default_server_flag() {
        let block = http_block(
            r#"
            server {
                listen 80;
                server_name first.example;
            }
            server {
                listen 80;
                server_name second.example default_server;
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.servers[0].server_name, vec!["first.example"]);
        assert!(!cfg.servers[0].default_server);
        assert_eq!(
            cfg.servers[1].server_name,
            vec!["second.example"],
            "标志非名字"
        );
        assert!(cfg.servers[1].default_server);

        // duplicate flag on the same address → config-time error (cf. "a duplicate default
        // server for %V")
        let block = http_block(
            r#"
            server {
                listen 80;
                server_name a.example default_server;
            }
            server {
                listen 80;
                server_name b.example default_server;
            }
        "#,
        );
        let e = parse_http(&block).unwrap_err();
        assert!(
            matches!(e, ConfigError::DuplicateDefaultServer(_)),
            "{:?}",
            e
        );

        // different addresses each carrying the flag → legal
        let block = http_block(
            r#"
            server {
                listen 8080;
                server_name a.example default_server;
            }
            server {
                listen 8081;
                server_name b.example default_server;
            }
        "#,
        );
        assert!(parse_http(&block).is_ok());
    }

    /// Named locations: `location @name` parses as Named (prefix
    /// minus '@'); find_location never matches a named location
    /// (mirrors ngx_http_named_location being reachable only via
    /// internal redirects).
    #[test]
    fn named_location_parse_and_skip() {
        let block = http_block(
            r#"
            server {
                listen 80;
                location / { }
                location @fallback { root /err; }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert_eq!(s.locations.len(), 2);
        assert_eq!(s.locations[1].kind, LocationKind::Named);
        assert_eq!(s.locations[1].prefix, "fallback");
        // URI matching never returns a named location (prefix / fallback hit)
        let l = cfg.find_location(s, "/zzz").unwrap();
        assert!(!matches!(l.kind, LocationKind::Named));
        assert_eq!(l.prefix, "/");
    }

    /// Full server_name matching semantics (mirrors
    /// ngx_http_find_virtual_server + ngx_hash_find_combined):
    /// exact > leading wildcard > trailing wildcard > regex >
    /// default; case-insensitive.
    #[test]
    fn server_name_wildcard_regex_priority() {
        let block = http_block(
            r#"
            server {
                listen 80;
                server_name default.srv;
            }
            server {
                listen 80;
                server_name "*.wild.example";
            }
            server {
                listen 80;
                server_name "tail.*";
            }
            server {
                listen 80;
                server_name exact.wild.example;
            }
            server {
                listen 80;
                server_name "~^reg\.example$";
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let names = |h: &str| cfg.find_server(Some(h)).server_name.clone();

        // exact beats wildcard (same suffix)
        assert_eq!(names("exact.wild.example"), vec!["exact.wild.example"]);
        // leading wildcard: subdomain match + self match (cf. the wc_head "both" bit)
        assert_eq!(names("www.wild.example"), vec!["*.wild.example"]);
        assert_eq!(names("a.b.wild.example"), vec!["*.wild.example"]);
        assert_eq!(names("wild.example"), vec!["*.wild.example"]);
        // trailing wildcard: at least one trailing label
        assert_eq!(names("tail.anything"), vec!["tail.*"]);
        assert_eq!(
            names("tail"),
            vec!["default.srv"],
            "尾通配不匹配裸前缀（对照 ngx_hash_find_wc_tail i==len → NULL）"
        );
        // regex (declaration order; anchored pattern)
        assert_eq!(names("reg.example"), vec![r"~^reg\.example$"]);
        assert_eq!(names("xreg.example"), vec!["default.srv"], "锚定不匹配");
        // case-insensitive (cf. ngx_strlow)
        assert_eq!(names("WWW.WILD.EXAMPLE"), vec!["*.wild.example"]);
        assert_eq!(names("Exact.Wild.Example"), vec!["exact.wild.example"]);
        // no match → default (first)
        assert_eq!(names("nope.other"), vec!["default.srv"]);
    }

    /// server_name config-time validation (mirrors
    /// ngx_http_core_server_name EMERG): a leading `*` requires
    /// `*.` and len ≥ 3; a leading `.` requires len ≥ 2; a `~`
    /// regex must be non-empty and compilable.
    #[test]
    fn server_name_validation() {
        let ok = |names: &str| {
            let block = format!(
                "server {{ listen 80; server_name {names}; }}\n\
                 server {{ listen 80; }}"
            );
            parse_http(&http_block(&block))
        };
        assert!(ok("*.example").is_ok(), "`*.example` 合法");
        assert!(ok("example.*").is_ok(), "`example.*` 合法");
        assert!(ok("~^www\\.").is_ok(), "合法正则");
        assert!(ok("~(WwW)\\.").is_ok(), "含大写 → caseless 编译");
        // illegal: leading * but the next char is not .
        assert!(matches!(
            ok("*example"),
            Err(ConfigError::ServerNameInvalid(_))
        ));
        // illegal: bare *
        assert!(matches!(ok("*"), Err(ConfigError::ServerNameInvalid(_))));
        // illegal: bare . (len < 2 — cf. nginx rejecting only len<2; ".example" is legal)
        assert!(matches!(ok("."), Err(ConfigError::ServerNameInvalid(_))));
        assert!(ok(".example").is_ok(), "`.example` 合法（len ≥ 2）");
        // illegal: empty regex / uncompilable regex
        assert!(matches!(ok("~"), Err(ConfigError::ServerNameInvalid(_))));
        assert!(matches!(ok("~(["), Err(ConfigError::ServerNameInvalid(_))));
    }

    #[test]
    fn no_server_error() {
        let block = http_block("keepalive_timeout 65;");
        assert_eq!(parse_http(&block), Err(ConfigError::NoServer));
    }

    #[test]
    fn etag_autoindex_directives() {
        // default off
        let block = http_block("server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert!(!cfg.servers[0].etag);
        assert!(!cfg.servers[0].autoindex);

        // server-level on
        let block = http_block("server { listen 80; etag on; autoindex on; }");
        let cfg = parse_http(&block).unwrap();
        assert!(cfg.servers[0].etag);
        assert!(cfg.servers[0].autoindex);

        // location-level override + inheritance (server: etag on, autoindex off)
        let block = http_block(
            r#"
            server {
                listen 80;
                etag on;
                location /files {
                    autoindex on;
                }
                location /api {
                    etag off;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let files = cfg.find_location(s, "/files/x").unwrap();
        assert!(s.effective_etag(Some(files)), "etag 继承 server");
        assert!(s.effective_autoindex(Some(files)), "autoindex 覆盖 on");
        let api = cfg.find_location(s, "/api/x").unwrap();
        assert!(!s.effective_etag(Some(api)), "etag 覆盖 off");
        assert!(
            !s.effective_autoindex(Some(api)),
            "autoindex 继承 server（off）"
        );

        // illegal flag → error
        let block = http_block("server { listen 80; etag yes; }");
        assert!(parse_http(&block).is_err());
    }

    /// proxy_next_upstream directive group (mirrors
    /// ngx_http_upstream_module: FT bit accumulation + off clearing;
    /// tries/timeout three-level inheritance; invalid values error).
    #[test]
    fn proxy_next_upstream_directive_group() {
        // default error|timeout (cf. the nginx documented default)
        let block = http_block("server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let p = cfg.effective_next_upstream(s, None);
        assert_eq!(p.flags, FT_ERROR | FT_TIMEOUT);
        assert_eq!(p.tries, 0);
        assert_eq!(p.timeout, Duration::ZERO);

        // http-level accumulation (OR-stacked onto the default)
        let block = http_block("proxy_next_upstream http_502; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert_eq!(
            cfg.effective_next_upstream(s, None).flags,
            FT_ERROR | FT_TIMEOUT | FT_HTTP_502
        );

        // http_429 token (cf. the ngx_http_proxy_next_upstream_masks table)
        let block = http_block("proxy_next_upstream http_429; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert_eq!(
            cfg.effective_next_upstream(s, None).flags,
            FT_ERROR | FT_TIMEOUT | FT_HTTP_429
        );

        // off → cleared (cf. the ngx_http_upstream off branch)
        let block = http_block("proxy_next_upstream off; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert_eq!(cfg.effective_next_upstream(s, None).flags, 0);

        // tries/timeout + server-level inheritance
        let block = http_block(
            r#"
            proxy_next_upstream_tries 3;
            proxy_next_upstream_timeout 5s;
            server {
                listen 80;
                location /a { }
                location /b { proxy_next_upstream_tries 1; }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let a = cfg.find_location(s, "/a/x").unwrap();
        let b = cfg.find_location(s, "/b/x").unwrap();
        let pa = cfg.effective_next_upstream(s, Some(a));
        assert_eq!(pa.tries, 3, "location 继承 http");
        assert_eq!(pa.timeout, Duration::from_secs(5));
        let pb = cfg.effective_next_upstream(s, Some(b));
        assert_eq!(pb.tries, 1, "location 覆盖");

        // illegal value → config-time error
        let block = http_block("proxy_next_upstream bogus; server { listen 80; }");
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::UpstreamInvalid(_)), "{:?}", e);
    }

    /// listen directive argument set (mirrors ngx_listening_t:
    /// ssl/reuseport flag extraction; address forms consistent with
    /// existing tests).
    #[test]
    fn listen_reuseport_flag() {
        let block = http_block("server { listen 8080 reuseport; }");
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert_eq!(s.listen.port(), 8080);
        assert!(!s.ssl);
        assert!(s.reuseport, "reuseport 参数应置位");

        // coexists with ssl
        let block = http_block("server { listen 8443 ssl reuseport; }");
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert!(s.ssl && s.reuseport);

        // no parameter → default
        let block = http_block("server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert!(!cfg.servers[0].reuseport);
    }

    /// match_wildcard_names (mirrors the ngx_hash_find_combined
    /// order + wc_head/wc_tail semantics): exact first; leading
    /// wildcard longest-suffix first; trailing wildcard
    /// longest-prefix first; no hit → None.
    #[test]
    fn match_wildcard_names_semantics() {
        let n = |v: &[&str]| -> Vec<String> { v.iter().map(|s| s.to_string()).collect() };
        let lists: Vec<Vec<String>> = vec![
            n(&["exact.local"]),
            n(&["*.com"]),
            n(&["*.example.com"]),
            n(&["*.sub.deep.local"]),
            n(&["tailwild.*"]),
            n(&["a.b.*"]),
        ];
        let refs: Vec<&[String]> = lists.iter().map(|v| v.as_slice()).collect();

        // exact beats wildcard
        assert_eq!(
            match_wildcard_names(refs.iter().copied(), "exact.local"),
            Some(0)
        );
        // longest suffix wins: x.sub.deep.local → *.sub.deep.local(3) rather than
        // a short suffix like *.example.com (cf. the wc_head chain)
        assert_eq!(
            match_wildcard_names(refs.iter().copied(), "x.sub.deep.local"),
            Some(3)
        );
        assert_eq!(
            match_wildcard_names(refs.iter().copied(), "x.deep.local"),
            None,
            "无通配命中"
        );
        assert_eq!(
            match_wildcard_names(refs.iter().copied(), "a.b.c.example.com"),
            Some(2)
        );
        assert_eq!(
            match_wildcard_names(refs.iter().copied(), "y.com"),
            Some(1),
            "*.com 匹配裸后缀 y.com"
        );
        // trailing wildcard: longest prefix wins (a.b.* beats tailwild.*? different prefixes match separately)
        assert_eq!(
            match_wildcard_names(refs.iter().copied(), "tailwild.example"),
            Some(4)
        );
        assert_eq!(match_wildcard_names(refs.iter().copied(), "a.b.c"), Some(5));
        // case-insensitive
        assert_eq!(
            match_wildcard_names(refs.iter().copied(), "EXACT.LOCAL"),
            Some(0)
        );
        assert_eq!(
            match_wildcard_names(refs.iter().copied(), "X.SUB.DEEP.LOCAL"),
            Some(3)
        );
        // no hit
        assert_eq!(match_wildcard_names(refs.iter().copied(), "nope.org"), None);
        // trailing wildcard requires at least one trailing label (cf. wc_tail i==len → NULL)
        let only: Vec<Vec<String>> = vec![n(&["prefix.*"])];
        let refs2: Vec<&[String]> = only.iter().map(|v| v.as_slice()).collect();
        assert_eq!(match_wildcard_names(refs2.iter().copied(), "prefix"), None);
        assert_eq!(
            match_wildcard_names(refs2.iter().copied(), "prefix.x"),
            Some(0)
        );
        // mixed-case configured names (ASCII ci comparison — cf. ngx_strlow)
        let mixed: Vec<Vec<String>> = vec![n(&["*.COM"]), n(&["A.B.*"])];
        let mrefs: Vec<&[String]> = mixed.iter().map(|v| v.as_slice()).collect();
        assert_eq!(
            match_wildcard_names(mrefs.iter().copied(), "y.com"),
            Some(0),
            "*.COM 大小写不敏感匹配 y.com"
        );
        assert_eq!(
            match_wildcard_names(mrefs.iter().copied(), "a.b.c"),
            Some(1),
            "A.B.* 大小写不敏感匹配 a.b.c"
        );
        assert_eq!(
            match_wildcard_names(mrefs.iter().copied(), "y.COM"),
            Some(0)
        );
    }

    /// log_format directive (mirrors ngx_http_log_module: name +
    /// escape + format strings; duplicate names error; access_log
    /// references by name).
    #[test]
    fn log_format_directive() {
        let block = http_block(
            r#"
            log_format custom '$remote_addr "$request" $status';
            log_format jsonf escape=json '{"ip": "$remote_addr", "st": $status}';
            access_log /tmp/x.log custom;
            server { listen 80; }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.log_formats.len(), 2);
        assert_eq!(cfg.log_formats[0].0, "custom");
        assert_eq!(
            cfg.log_formats[1].1.escape,
            crate::access_log::LogEscape::Json
        );
        let al = cfg.access_log.as_ref().unwrap();
        assert_eq!(al.format, "custom", "access_log 按名引用");

        // duplicate name → error (cf. the duplicate rejection)
        let block = http_block(
            r#"
            log_format dup '$status';
            log_format dup '$remote_addr';
            server { listen 80; }
        "#,
        );
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::LogFormatInvalid(_)), "{:?}", e);

        // unknown variable → error
        let block = http_block("log_format bad '$no_such'; server { listen 80; }");
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::LogFormatInvalid(_)), "{:?}", e);
    }

    /// Scheduling algorithm method directives (mirrors
    /// ngx_http_upstream_*_module: least_conn/ip_hash/hash/random;
    /// duplicate method directives error).
    #[test]
    fn upstream_algorithm_directives() {
        use crate::config::UpstreamAlgorithm;
        // default weighted round-robin
        let block = http_block(
            r#"
            server { listen 80; }
            upstream g1 { server 10.0.0.1:80; }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        assert_eq!(
            cfg.upstreams[0].algorithm,
            UpstreamAlgorithm::WeightedRoundRobin
        );

        // each method directive
        for (src_alg, expect) in [
            ("least_conn", UpstreamAlgorithm::LeastConn),
            ("ip_hash", UpstreamAlgorithm::IpHash),
            ("random", UpstreamAlgorithm::Random),
        ] {
            let block = http_block(&format!(
                "server {{ listen 80; }}\nupstream g {{ {}; server 10.0.0.1:80; }}",
                src_alg
            ));
            let cfg = parse_http(&block).unwrap();
            assert_eq!(cfg.upstreams[0].algorithm, expect, "{}", src_alg);
        }

        // hash key (the consistent parameter is parsed but does not affect the key — ketama deviation)
        let block = http_block(
            "server { listen 80; }\nupstream g { hash $request_uri consistent; server 10.0.0.1:80; }",
        );
        let cfg = parse_http(&block).unwrap();
        assert_eq!(
            cfg.upstreams[0].algorithm,
            UpstreamAlgorithm::Hash {
                key: "$request_uri".into()
            }
        );

        // duplicate method directive → error (cf. each module's duplicate rejection)
        let block = http_block(
            "server { listen 80; }\nupstream g { least_conn; ip_hash; server 10.0.0.1:80; }",
        );
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::UpstreamInvalid(_)), "{:?}", e);
    }

    /// upstream server health parameters (mirrors
    /// ngx_http_upstream_round_robin 405-406 defaults: max_fails=1 /
    /// fail_timeout=10s; the down flag).
    #[test]
    fn upstream_server_health_params() {
        let block = http_block(
            r#"
            server {
                listen 80;
            }
            upstream grp {
                server 10.0.0.1:8001 max_fails=3 fail_timeout=5s;
                server 10.0.0.2:8002 down;
                server 10.0.0.3:8003;
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let u = &cfg.upstreams[0];
        assert_eq!(u.servers[0].max_fails, 3);
        assert_eq!(u.servers[0].fail_timeout, Duration::from_secs(5));
        assert!(!u.servers[0].down);
        assert!(u.servers[1].down);
        assert_eq!(u.servers[2].max_fails, 1, "缺省 max_fails=1");
        assert_eq!(
            u.servers[2].fail_timeout,
            Duration::from_secs(10),
            "缺省 10s"
        );
    }

    /// max_ranges directive (mirrors ngx_conf_set_num_slot + merge
    /// default NGX_MAX_INT32_VALUE): three-level inheritance, 0 =
    /// disabled, invalid values error.
    #[test]
    fn max_ranges_directive() {
        // default NGX_MAX_INT32_VALUE (cf. the 3811-3812 merge default)
        let block = http_block("server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.max_ranges, DEFAULT_MAX_RANGES);
        let s = &cfg.servers[0];
        assert_eq!(cfg.effective_max_ranges(s, None), DEFAULT_MAX_RANGES);

        // http-level override + server-level override + location inheritance
        let block = http_block(
            r#"
            max_ranges 8;
            server {
                listen 80;
                max_ranges 4;
                location /a { }
                location /b { max_ranges 0; }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.max_ranges, 8);
        let s = &cfg.servers[0];
        let a = cfg.find_location(s, "/a/x").unwrap();
        let b = cfg.find_location(s, "/b/x").unwrap();
        assert_eq!(
            cfg.effective_max_ranges(s, Some(a)),
            4,
            "location 继承 server"
        );
        assert_eq!(
            cfg.effective_max_ranges(s, Some(b)),
            0,
            "location 覆盖（0 = 禁用）"
        );

        // illegal value → config-time error (cf. the ngx_conf_set_num_slot EMERG)
        let block = http_block("server { listen 80; max_ranges abc; }");
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::MaxRangesInvalid(_)), "{:?}", e);
    }

    /// resolver directive group (mirrors ngx_http_core_module
    /// resolver + ngx_resolver_create parameter scanning):
    /// address/port/valid/ipv6 parsing, three-level inheritance,
    /// duplicate errors, invalid-parameter errors.
    #[test]
    fn resolver_directive_group() {
        // default: no resolver; resolver_timeout defaults to 30s (cf.
        // the ngx_conf_set_msec_slot 30000ms initial value)
        let block = http_block("server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert!(cfg.resolver.is_none());
        let s = &cfg.servers[0];
        assert_eq!(cfg.effective_resolver(s, None), None);
        assert_eq!(
            cfg.effective_resolver_timeout(s, None),
            std::time::Duration::from_secs(30)
        );

        // http level: multi-address + valid + ipv6 parameters
        let block = http_block(
            "resolver 127.0.0.1 10.0.0.2:5353 valid=60s ipv6=off; server { listen 80; }",
        );
        let cfg = parse_http(&block).unwrap();
        let r = cfg.resolver.as_ref().unwrap();
        assert_eq!(r.servers.len(), 2);
        assert_eq!(r.servers[0].addr.to_string(), "127.0.0.1");
        assert_eq!(r.servers[0].port, 53, "缺省端口 53");
        assert_eq!(r.servers[1].port, 5353);
        assert_eq!(r.valid, Some(std::time::Duration::from_secs(60)));
        assert!(!r.ipv6 && r.ipv4, "ipv6=off → 仅 A 查询");

        // server-level override + location inheritance (cf. ngx_conf_merge)
        let block = http_block(
            r#"
            server {
                listen 80;
                resolver 192.0.2.53 valid=30s;
                resolver_timeout 10s;
                location /a { }
                location /b { resolver 198.51.100.53; }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let a = cfg.find_location(s, "/a/x").unwrap();
        let b = cfg.find_location(s, "/b/x").unwrap();
        let ra = cfg.effective_resolver(s, Some(a)).unwrap();
        assert_eq!(
            ra.servers[0].addr.to_string(),
            "192.0.2.53",
            "location 继承 server"
        );
        assert_eq!(
            cfg.effective_resolver_timeout(s, Some(a)),
            std::time::Duration::from_secs(10)
        );
        let rb = cfg.effective_resolver(s, Some(b)).unwrap();
        assert_eq!(
            rb.servers[0].addr.to_string(),
            "198.51.100.53",
            "location 覆盖"
        );

        // bracketed IPv6 form [::1]:5353
        let block = http_block("resolver [::1]:5353; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        let r = cfg.resolver.unwrap();
        assert_eq!(r.servers[0].addr.to_string(), "::1");
        assert_eq!(r.servers[0].port, 5353);

        // duplicate → error (cf. the ngx_http_core_resolver "is duplicate")
        let block = http_block("resolver 127.0.0.1; resolver 10.0.0.1; server { listen 80; }");
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::ResolverDuplicate), "{:?}", e);
        let block = http_block("server { listen 80; resolver 127.0.0.1; resolver 10.0.0.1; }");
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::ResolverDuplicate), "{:?}", e);

        // illegal parameter / address → config-time error (cf. the EMERG "invalid
        // parameter" / ngx_parse_url failure path)
        let block = http_block("resolver 127.0.0.1 ipv6=yes; server { listen 80; }");
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::ResolverInvalidParam(_)), "{:?}", e);
        let block = http_block("resolver 127.0.0.1 ipv4=off ipv6=off; server { listen 80; }");
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::ResolverInvalidParam(_)), "{:?}", e);
        let block = http_block("resolver not-an-ip; server { listen 80; }");
        let e = parse_http(&block).unwrap_err();
        assert!(
            matches!(e, ConfigError::ResolverAddressInvalid(_)),
            "{:?}",
            e
        );
    }

    #[test]
    fn if_modified_since_directive() {
        use crate::config::ImsMode;

        // default exact (cf. the nginx 1.27.4 NGX_HTTP_IMS_EXACT default)
        let block = http_block("server { listen 80; }");
        let cfg = parse_http(&block);
        let cfg = cfg.unwrap();
        assert_eq!(cfg.if_modified_since, ImsMode::Exact);
        assert_eq!(cfg.effective_ims(&cfg.servers[0], None), ImsMode::Exact);

        // http(main)-level override
        let block = http_block("if_modified_since off; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.if_modified_since, ImsMode::Off);

        // server-level override + location inheritance
        let block = http_block(
            r#"
            server {
                listen 80;
                if_modified_since before;
                location /a { }
                location /b { if_modified_since exact; }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let a = cfg.find_location(s, "/a/x").unwrap();
        let b = cfg.find_location(s, "/b/x").unwrap();
        assert_eq!(
            cfg.effective_ims(s, Some(a)),
            ImsMode::Before,
            "location 继承 server"
        );
        assert_eq!(
            cfg.effective_ims(s, Some(b)),
            ImsMode::Exact,
            "location 覆盖"
        );

        // illegal value → config-time error (cf. the ngx_conf_set_enum_slot)
        let block = http_block("server { listen 80; if_modified_since substring; }");
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::ImsModeInvalid(_)), "{:?}", e);
    }

    #[test]
    fn location_level_core_directives() {
        // location-level root/index/client_max_body_size/keepalive_timeout
        // (inheritance semantics: None = inherit from the parent)
        let block = http_block(
            r#"
            server {
                listen 80;
                root /srv/base;
                client_max_body_size 2m;
                keepalive_timeout 30s;
                location /alt {
                    root /srv/alt;
                    index alt.html other.html;
                    client_max_body_size 10k;
                    keepalive_timeout 5s;
                }
                location /plain { }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];

        let alt = cfg.find_location(s, "/alt/x").unwrap();
        assert_eq!(alt.root, Some(PathBuf::from("/srv/alt")));
        assert_eq!(s.effective_root(Some(alt)), Path::new("/srv/alt"));
        assert_eq!(
            alt.index,
            Some(vec!["alt.html".to_string(), "other.html".to_string()])
        );
        assert_eq!(s.effective_index(Some(alt)), vec!["alt.html", "other.html"]);
        assert_eq!(alt.client_max_body_size, Some(10 * 1024));
        assert_eq!(
            s.effective_client_max_body_size(Some(alt), 1024 * 1024),
            10 * 1024,
            "location 覆盖 http/server"
        );
        assert_eq!(
            cfg.effective_keepalive_timeout(s, Some(alt)),
            Duration::from_secs(5)
        );

        // not configured → full inheritance (server root / http-level 1m / server-level 30s)
        let plain = cfg.find_location(s, "/plain/x").unwrap();
        assert_eq!(s.effective_root(Some(plain)), Path::new("/srv/base"));
        assert_eq!(s.effective_index(Some(plain)), vec!["index.html"]);
        assert_eq!(
            s.effective_client_max_body_size(Some(plain), 1024),
            2 * 1024 * 1024
        );
        assert_eq!(
            cfg.effective_keepalive_timeout(s, Some(plain)),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn client_max_body_size_directive() {
        // default 1m (cf. the nginx compile-time default)
        let block = http_block("server { listen 80; }");
        assert_eq!(
            parse_http(&block).unwrap().client_max_body_size,
            DEFAULT_CLIENT_MAX_BODY_SIZE
        );

        // byte size + k/m suffix (cf. ngx_parse_size)
        let block = http_block("client_max_body_size 10; server { listen 80; }");
        assert_eq!(parse_http(&block).unwrap().client_max_body_size, 10);
        let block = http_block("client_max_body_size 2k; server { listen 80; }");
        assert_eq!(parse_http(&block).unwrap().client_max_body_size, 2048);
        let block = http_block("client_max_body_size 1m; server { listen 80; }");
        assert_eq!(parse_http(&block).unwrap().client_max_body_size, 1_048_576);

        // server/location inheritance
        let block = http_block(
            r#"
            server {
                listen 80;
                client_max_body_size 100;
                location /up { client_max_body_size 5m; }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert_eq!(
            s.effective_client_max_body_size(None, cfg.client_max_body_size),
            100
        );
        let up = cfg.find_location(s, "/up/x").unwrap();
        assert_eq!(
            s.effective_client_max_body_size(Some(up), cfg.client_max_body_size),
            5 * 1024 * 1024
        );

        // illegal value
        assert!(parse_http(&http_block(
            "client_max_body_size abc; server { listen 80; }"
        ))
        .is_err());
    }

    #[test]
    fn gzip_directives() {
        // default: off + types default text/html + min_length 20 + level 1
        let block = http_block("server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert!(!cfg.gzip.enabled);
        assert_eq!(cfg.gzip.types, vec!["text/html"]);
        assert_eq!(cfg.gzip.min_length, 20);
        assert_eq!(cfg.gzip.comp_level, 1);
        assert!(!cfg.gzip.vary, "gzip_vary 缺省 off（对照 nginx）");

        // http-level all directives
        let block = http_block(
            r#"
            gzip on;
            gzip_types text/plain text/css;
            gzip_min_length 100;
            gzip_comp_level 5;
            gzip_vary on;
            server { listen 80; }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        assert!(cfg.gzip.enabled);
        // cf. the types_slot default text/html pre-seed (seed ∪ list)
        assert_eq!(cfg.gzip.types, vec!["text/html", "text/plain", "text/css"]);
        assert_eq!(cfg.gzip.min_length, 100);
        assert_eq!(cfg.gzip.comp_level, 5);
        assert!(cfg.gzip.vary);

        // three-level merge: http base → server override → location override
        let block = http_block(
            r#"
            gzip on;
            server {
                listen 80;
                gzip_min_length 50;
                location /t {
                    gzip_types text/html;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let g = cfg.effective_gzip(s, None);
        assert!(g.enabled, "http 级 on");
        assert_eq!(g.min_length, 50, "server 级覆盖");
        assert_eq!(g.types, vec!["text/html"], "http 级缺省 types");
        let loc = cfg.find_location(s, "/t/x").unwrap();
        let g2 = cfg.effective_gzip(s, Some(loc));
        assert_eq!(g2.types, vec!["text/html"], "location 级覆盖");
        assert_eq!(g2.min_length, 50, "min_length 继承 server");

        // the `*` sentinel (cf. types_slot (void *)-1): matches any type;
        // duplicate items skipped (cf. the WARN + goto next)
        let block = http_block("server { listen 80; gzip_types text/plain text/PLAIN text/css; }");
        let cfg = parse_http(&block).unwrap();
        let g = cfg.effective_gzip(&cfg.servers[0], None);
        assert_eq!(g.types, vec!["text/html", "text/plain", "text/css"]);
        let block = http_block("server { listen 80; gzip_types *; }");
        let cfg = parse_http(&block).unwrap();
        let g = cfg.effective_gzip(&cfg.servers[0], None);
        assert_eq!(g.types, vec!["*"]);

        // illegal comp_level (>9)
        assert!(parse_http(&http_block("gzip_comp_level 10; server { listen 80; }")).is_err());
    }

    #[test]
    fn sub_filter_directives() {
        // default: no subs + types default text/html + once default on
        let block = http_block("server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let sf = cfg.effective_sub_filter(s, None);
        assert!(sf.subs.is_empty());
        assert_eq!(sf.types, vec!["text/html"]);
        assert!(sf.once);

        // http-level all directives (subs appended in declaration order)
        let block = http_block(
            r#"
            sub_filter foo bar;
            sub_filter baz qux;
            sub_filter_types text/plain text/css;
            sub_filter_once off;
            server { listen 80; }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let sf = cfg.effective_sub_filter(s, None);
        assert_eq!(
            sf.subs,
            vec![
                ("foo".to_string(), "bar".to_string()),
                ("baz".to_string(), "qux".to_string()),
            ]
        );
        assert_eq!(sf.types, vec!["text/plain", "text/css"]);
        assert!(!sf.once);

        // three-level merge: server-level subs wholesale override the http level; once inherits the http level
        let block = http_block(
            r#"
            sub_filter foo bar;
            sub_filter_once off;
            server {
                listen 80;
                sub_filter hello world;
                location /t {
                    sub_filter_once on;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let sf = cfg.effective_sub_filter(s, None);
        assert_eq!(sf.subs, vec![("hello".to_string(), "world".to_string())]);
        assert!(!sf.once, "once 继承 http 级");
        let loc = cfg.find_location(s, "/t/x").unwrap();
        let sf2 = cfg.effective_sub_filter(s, Some(loc));
        assert!(sf2.once, "location 级覆盖 once");

        // illegal forms: args != 2 / types without args / once non-boolean
        assert!(parse_http(&http_block("sub_filter foo; server { listen 80; }")).is_err());
        assert!(parse_http(&http_block("sub_filter_types; server { listen 80; }")).is_err());
        assert!(parse_http(&http_block("sub_filter_once yes2; server { listen 80; }")).is_err());
    }

    #[test]
    fn concat_directives() {
        // default: all off + unique on + delimiter empty (effective parsing)
        let ov = ConcatOverride::default();
        let eff = ov.effective();
        assert!(!eff.enabled);
        assert!(eff.files.is_empty());
        assert!(eff.unique, "concat_unique 缺省 on");
        assert_eq!(eff.delimiter, "");

        // location-level all directives
        let block = http_block(
            r#"
            server {
                listen 80;
                location /c {
                    concat on;
                    concat_files /a.css /b.css /a.css;
                    concat_delimiter ====;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let loc = cfg.find_location(&cfg.servers[0], "/c/x").unwrap();
        let eff = loc.concat.effective();
        assert!(eff.enabled);
        assert_eq!(eff.files, vec!["/a.css", "/b.css", "/a.css"]);
        assert_eq!(eff.delimiter, "====");
        assert!(eff.unique);

        // concat_unique off → no dedup
        let block = http_block(
            r#"
            server {
                listen 80;
                location /c {
                    concat on;
                    concat_files /a.css /a.css;
                    concat_unique off;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let loc = cfg.find_location(&cfg.servers[0], "/c/x").unwrap();
        assert_eq!(loc.concat.effective().files.len(), 2);

        // illegal forms: on/off non-boolean / concat_files without args
        assert!(parse_http(&http_block(
            "server { listen 80; location /c { concat maybe; } }"
        ))
        .is_err());
        assert!(parse_http(&http_block(
            "server { listen 80; location /c { concat_files; } }"
        ))
        .is_err());

        // not accepted in http/server context (location only — deviation recorded)
        assert!(parse_http(&http_block("concat on; server { listen 80; }")).is_err());
    }

    #[test]
    fn try_files_directive() {
        // common forms: $uri $uri/ /index.html
        let block = http_block(
            r#"
            server {
                listen 80;
                location / {
                    try_files $uri $uri/ /index.html;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let loc = cfg.find_location(&cfg.servers[0], "/x").unwrap();
        assert_eq!(
            loc.try_files,
            Some(vec![
                "$uri".to_string(),
                "$uri/".to_string(),
                "/index.html".to_string()
            ])
        );

        // =CODE form
        let block = http_block("server { listen 80; location / { try_files $uri =404; } }");
        let cfg = parse_http(&block).unwrap();
        let loc = cfg.find_location(&cfg.servers[0], "/x").unwrap();
        assert_eq!(
            loc.try_files.clone().unwrap(),
            vec!["$uri".to_string(), "=404".to_string()]
        );

        // illegal forms (unknown variable / no args)
        assert!(parse_http(&http_block(
            "server { listen 80; location / { try_files $other; } }"
        ))
        .is_err());
        assert!(parse_http(&http_block(
            "server { listen 80; location / { try_files; } }"
        ))
        .is_err());
    }

    #[test]
    fn alias_directive() {
        // location-level alias
        let block = http_block(
            r#"
            server {
                listen 80;
                location /images/ {
                    alias /data/pic/;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let loc = cfg.find_location(s, "/images/a.png").unwrap();
        assert_eq!(loc.alias, Some(PathBuf::from("/data/pic/")));

        // no alias → None (root path)
        let block = http_block("server { listen 80; location / { root /srv; } }");
        let cfg = parse_http(&block).unwrap();
        let loc = cfg.find_location(&cfg.servers[0], "/x").unwrap();
        assert_eq!(loc.alias, None);
    }

    #[test]
    fn error_page_directive() {
        // basic form: codes + target
        let block = http_block("error_page 404 /404.html; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(
            cfg.error_pages,
            vec![ErrorPageConfig {
                codes: vec![404],
                overwrite: None,
                target: "/404.html".into(),
            }]
        );

        // multiple codes + =CODE override
        let block = http_block("error_page 500 502 503 =503 /err.html; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        let ep = &cfg.error_pages[0];
        assert_eq!(ep.codes, vec![500, 502, 503]);
        assert_eq!(ep.overwrite, Some(503));

        // bare = → 200
        let block = http_block("error_page 404 = /ok.html; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.error_pages[0].overwrite, Some(200));

        // server level + location-level inheritance
        let block = http_block(
            r#"
            server {
                listen 80;
                error_page 404 /srv404.html;
                location /api {
                    error_page 404 /api404.html;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let api = cfg.find_location(s, "/api/x").unwrap();
        let pages = cfg.effective_error_pages(s, Some(api));
        assert_eq!(pages[0].target, "/api404.html", "location 级覆盖");
        let pages = cfg.effective_error_pages(s, None);
        assert_eq!(pages[0].target, "/srv404.html", "server 级");

        // http-level inheritance (server not configured)
        let block = http_block(
            r#"
            error_page 404 /http404.html;
            server { listen 80; }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert_eq!(
            cfg.effective_error_pages(s, None)[0].target,
            "/http404.html"
        );

        // illegal form
        assert!(parse_http(&http_block("error_page /404.html; server { listen 80; }")).is_err());
        assert!(parse_http(&http_block("error_page 404; server { listen 80; }")).is_err());
        assert!(parse_http(&http_block("error_page 404 =xyz /x; server { listen 80; }")).is_err());
    }

    #[test]
    fn access_log_directive() {
        // default (no directive) → None (simplification: enabled only by explicit configuration)
        let block = http_block("server { listen 80; }");
        assert_eq!(parse_http(&block).unwrap().access_log, None);

        // off → None
        let block = http_block("access_log off; server { listen 80; }");
        assert_eq!(parse_http(&block).unwrap().access_log, None);

        // path → combined default format
        let block = http_block("access_log logs/access.log; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(
            cfg.access_log,
            Some(AccessLogConfig {
                path: PathBuf::from("logs/access.log"),
                format: "combined".to_string(),
            })
        );

        // explicit combined
        let block =
            http_block("access_log /var/log/nginx/access.log combined; server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(
            cfg.access_log.unwrap().path,
            PathBuf::from("/var/log/nginx/access.log")
        );

        // no args → error
        let block = http_block("access_log; server { listen 80; }");
        assert_eq!(parse_http(&block), Err(ConfigError::AccessLogNoPath));
    }

    /// Unknown directive → config-time error (mirrors nginx EMERG
    /// "unknown directive" — after registry dispatch, directive
    /// ownership is the whitelist)
    #[test]
    fn unknown_directive_error() {
        let block = http_block(
            r#"
            gzip on;
            server {
                listen 80;
                some_future_directive x;
            }
        "#,
        );
        let err = parse_http(&block).unwrap_err();
        assert!(matches!(err, ConfigError::UnknownDirective(_)), "{:?}", err);
        assert!(err.to_string().contains("unknown directive"));
        assert!(err.to_string().contains("some_future_directive"));
    }

    /// Module add/remove semantics (a direct consequence of
    /// registry dispatch):
    /// - removing the proxy module → proxy_pass/upstream become
    ///   unknown directives
    /// - removing the gzip module → the gzip directive family is
    ///   unknown
    /// - default registry → all directives available (core
    ///   directives such as keepalive_timeout)
    #[test]
    fn module_removal_makes_directives_unknown() {
        use crate::modules::ModuleRegistry;

        let full = "server { listen 80; location /api { proxy_pass http://b:9000; } } gzip on;";
        assert!(parse_http(&http_block(full)).is_ok());

        // registry without the proxy module
        let no_proxy: Vec<std::sync::Arc<dyn crate::modules::HttpModule>> =
            crate::modules::default_modules()
                .into_iter()
                .filter(|m| m.name() != "proxy")
                .collect();
        let reg = ModuleRegistry::new(no_proxy);
        let err = parse_http_with(&http_block(full), &reg).unwrap_err();
        assert!(
            matches!(err, ConfigError::UnknownDirective(_))
                && err.to_string().contains("proxy_pass"),
            "{:?}",
            err
        );

        // no gzip module
        let no_gzip: Vec<_> = crate::modules::default_modules()
            .into_iter()
            .filter(|m| m.name() != "gzip")
            .collect();
        let reg2 = ModuleRegistry::new(no_gzip);
        let block2 = http_block("gzip on;\nserver { listen 80; }");
        let err2 = parse_http_with(&block2, &reg2).unwrap_err();
        assert!(
            matches!(err2, ConfigError::UnknownDirective(_)) && err2.to_string().contains("gzip"),
            "{:?}",
            err2
        );
    }

    /// keepalive_timeout: the registered directive passes syntax
    /// validation, the value is not enforced (deferred); invalid
    /// time values still error (mirrors ngx_conf_set_msec_slot)
    #[test]
    fn keepalive_timeout_registered() {
        let block = http_block("keepalive_timeout 65;\nserver { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.keepalive_timeout, Some(Duration::from_secs(65)));
        let bad = http_block("keepalive_timeout abc;\nserver { listen 80; }");
        assert!(parse_http(&bad).is_err());
    }

    /// keepalive_timeout three-level inheritance (mirrors
    /// ngx_conf_merge: location → server → http; all unset →
    /// default 75s).
    #[test]
    fn keepalive_timeout_inheritance() {
        let block = http_block(
            r#"
            keepalive_timeout 60;
            server {
                listen 80;
                keepalive_timeout 30;
                location /l { keepalive_timeout 10; }
                location /s { }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let loc_l = cfg.find_location(s, "/l/x").unwrap();
        let loc_s = cfg.find_location(s, "/s/x").unwrap();
        assert_eq!(
            cfg.effective_keepalive_timeout(s, Some(loc_l)),
            Duration::from_secs(10),
            "location 级优先"
        );
        assert_eq!(
            cfg.effective_keepalive_timeout(s, Some(loc_s)),
            Duration::from_secs(30),
            "server 级覆盖 http"
        );
        assert_eq!(
            cfg.effective_keepalive_timeout(s, None),
            Duration::from_secs(30)
        );
        // all unconfigured → default 75s (cf. the nginx NGX_HTTP_KEEPALIVE_TIMEOUT)
        let block2 = http_block("server { listen 80; }");
        let cfg2 = parse_http(&block2).unwrap();
        assert_eq!(
            cfg2.effective_keepalive_timeout(&cfg2.servers[0], None),
            Duration::from_secs(75)
        );
    }

    /// client_header_timeout registered directive: http-level parse +
    /// invalid-value rejection (cf. the keepalive_timeout registration
    /// precedent).
    #[test]
    fn client_header_timeout_registered() {
        let block = http_block("client_header_timeout 10;\nserver { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.client_header_timeout, Some(Duration::from_secs(10)));
        let bad = http_block("client_header_timeout abc;\nserver { listen 80; }");
        assert!(parse_http(&bad).is_err());
    }

    /// client_header_timeout three-level inheritance (mirrors
    /// ngx_conf_merge: location → server → http; all unset → default
    /// **60s** — the ngx_http_core_module.c:3497 merge default).
    #[test]
    fn client_header_timeout_inheritance() {
        let block = http_block(
            r#"
            client_header_timeout 60;
            server {
                listen 80;
                client_header_timeout 15;
                location /l { client_header_timeout 2; }
                location /s { }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let loc_l = cfg.find_location(s, "/l/x").unwrap();
        let loc_s = cfg.find_location(s, "/s/x").unwrap();
        assert_eq!(
            cfg.effective_client_header_timeout(s, Some(loc_l)),
            Duration::from_secs(2),
            "location 级优先"
        );
        assert_eq!(
            cfg.effective_client_header_timeout(s, Some(loc_s)),
            Duration::from_secs(15),
            "server 级覆盖 http"
        );
        assert_eq!(
            cfg.effective_client_header_timeout(s, None),
            Duration::from_secs(15)
        );
        // all unconfigured → default 60s (cf. ngx_http_core_module.c:3497)
        let block2 = http_block("server { listen 80; }");
        let cfg2 = parse_http(&block2).unwrap();
        assert_eq!(
            cfg2.effective_client_header_timeout(&cfg2.servers[0], None),
            Duration::from_secs(60)
        );
    }

    /// proxy_intercept_errors registered directive: three-level parse +
    /// the default off (mirrors the ngx_http_proxy_module merge default).
    #[test]
    fn proxy_intercept_errors_directive() {
        let block = http_block("server { listen 80; proxy_intercept_errors on; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.servers[0].proxy_intercept_errors, Some(true));
        let block2 = http_block("proxy_intercept_errors off;\nserver { listen 80; }");
        let cfg2 = parse_http(&block2).unwrap();
        assert_eq!(cfg2.proxy_intercept_errors, Some(false));
        let bad = http_block("proxy_intercept_errors abc;\nserver { listen 80; }");
        assert!(parse_http(&bad).is_err());
    }

    /// proxy_intercept_errors three-level inheritance (location →
    /// server → http; all unset → default off).
    #[test]
    fn proxy_intercept_errors_inheritance() {
        let block = http_block(
            r#"
            proxy_intercept_errors on;
            server {
                listen 80;
                location /a { proxy_intercept_errors off; }
                location /b { }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let loc_a = cfg.find_location(s, "/a/x").unwrap();
        let loc_b = cfg.find_location(s, "/b/x").unwrap();
        assert!(
            !cfg.effective_proxy_intercept_errors(s, Some(loc_a)),
            "location 级 off 覆盖 http 级 on"
        );
        assert!(
            cfg.effective_proxy_intercept_errors(s, Some(loc_b)),
            "http 级 on 被继承"
        );
        // all unconfigured → default off (the ngx_http_proxy_module.c:3943 merge default)
        let block2 = http_block("server { listen 80; }");
        let cfg2 = parse_http(&block2).unwrap();
        assert!(!cfg2.effective_proxy_intercept_errors(&cfg2.servers[0], None));
    }

    #[test]
    fn proxy_pass_basic_forms() {
        let block = http_block(
            r#"
            server {
                listen 8080;
                location /api { proxy_pass http://backend:9000; }
                location /v2 { proxy_pass http://127.0.0.1:9001/v2/; }
                location /bare { proxy_pass http://upstream.local; }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let loc = |p: &str| s.locations.iter().find(|l| l.prefix == p).unwrap();
        assert_eq!(
            loc("/api").proxy_pass,
            Some(ProxyPassConfig {
                host: "backend".into(),
                port: 9000,
                uri: None,
            })
        );
        assert_eq!(
            loc("/v2").proxy_pass,
            Some(ProxyPassConfig {
                host: "127.0.0.1".into(),
                port: 9001,
                uri: Some("/v2/".into()),
            })
        );
        // no port → default 80 (cf. ngx_parse_url)
        assert_eq!(
            loc("/bare").proxy_pass,
            Some(ProxyPassConfig {
                host: "upstream.local".into(),
                port: 80,
                uri: None,
            })
        );
    }

    #[test]
    fn proxy_pass_ipv6_and_server_level() {
        let block = http_block(
            r#"
            server {
                listen 8080;
                proxy_pass http://[::1]:8081;
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        assert_eq!(
            cfg.servers[0].proxy_pass,
            Some(ProxyPassConfig {
                host: "::1".into(),
                port: 8081,
                uri: None,
            })
        );
        assert!(cfg.servers[0].effective_proxy_pass(None).is_some());
    }

    #[test]
    fn proxy_pass_inheritance() {
        let block = http_block(
            r#"
            server {
                listen 8080;
                proxy_pass http://server-level:8000;
                location /a { proxy_pass http://loc-level:8001; }
                location /b { }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let loc_a = s.locations.iter().find(|l| l.prefix == "/a").unwrap();
        let loc_b = s.locations.iter().find(|l| l.prefix == "/b").unwrap();
        // location overrides server
        assert_eq!(
            s.effective_proxy_pass(Some(loc_a)).unwrap().host,
            "loc-level"
        );
        // location unconfigured → inherit server (cf. the merge semantics)
        assert_eq!(
            s.effective_proxy_pass(Some(loc_b)).unwrap().host,
            "server-level"
        );
        assert_eq!(s.effective_proxy_pass(None).unwrap().host, "server-level");
    }

    #[test]
    fn proxy_pass_invalid_forms() {
        // https unsupported (needs a TLS upstream)
        let block = http_block("server { listen 80; location /a { proxy_pass https://b/; } }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::ProxyPassInvalid(_))
        ));
        // unknown scheme
        let block = http_block("server { listen 80; location /a { proxy_pass ftp://b/; } }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::ProxyPassInvalid(_))
        ));
        // illegal port (split_hostport → AddressInvalid)
        let block = http_block("server { listen 80; location /a { proxy_pass http://b:xxx/; } }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::AddressInvalid(_))
        ));
        // empty host (empty hostport → ProxyPassInvalid pre-check)
        let block = http_block("server { listen 80; location /a { proxy_pass http:///x; } }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::ProxyPassInvalid(_))
        ));
    }

    #[test]
    fn upstream_block_parsing() {
        let block = http_block(
            r#"
            upstream backend {
                server 127.0.0.1:8080;
                server 10.0.0.2:80 weight=3;
                server [::1];
            }
            server {
                listen 8080;
                location /api { proxy_pass http://backend; }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.upstreams.len(), 1);
        let u = &cfg.upstreams[0];
        assert_eq!(u.name, "backend");
        assert_eq!(u.servers.len(), 3);
        assert_eq!(u.servers[0].host, "127.0.0.1");
        assert_eq!(u.servers[0].port, 8080);
        assert_eq!(u.servers[0].weight, 1);
        assert_eq!(u.servers[1].weight, 3);
        assert_eq!(u.servers[2].host, "::1");
        assert_eq!(u.servers[2].port, 80);
        // keepalive default 0 (cf. nginx requiring explicit configuration)
        assert_eq!(u.keepalive, 0);
        // group-name lookup
        assert_eq!(cfg.find_upstream("backend"), Some(0));
        assert_eq!(cfg.find_upstream("other"), None);
    }

    #[test]
    fn time_value_parsing() {
        assert_eq!(
            parse_time_value("60s", "x").unwrap(),
            Duration::from_secs(60)
        );
        assert_eq!(
            parse_time_value("30", "x").unwrap(),
            Duration::from_secs(30)
        );
        assert_eq!(
            parse_time_value("5m", "x").unwrap(),
            Duration::from_secs(300)
        );
        assert_eq!(
            parse_time_value("2h", "x").unwrap(),
            Duration::from_secs(7200)
        );
        assert_eq!(
            parse_time_value("250ms", "x").unwrap(),
            Duration::from_millis(250)
        );
        assert!(parse_time_value("abc", "x").is_err());
    }

    #[test]
    fn proxy_timeout_directives_and_inheritance() {
        let block = http_block(
            r#"
            server {
                listen 80;
                proxy_connect_timeout 5s;
                proxy_read_timeout 30s;
                location /a { proxy_pass http://b/; proxy_read_timeout 100ms; }
                location /c { proxy_pass http://d/; }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let loc = |pfx: &str| s.locations.iter().find(|l| l.prefix == pfx).unwrap();
        // location overrides server (per-directive inheritance)
        let ta = s.effective_proxy_timeouts(Some(loc("/a")));
        assert_eq!(ta.connect, Duration::from_secs(5));
        assert_eq!(ta.read, Duration::from_millis(100));
        assert_eq!(ta.send, DEFAULT_PROXY_TIMEOUT);
        // location-unconfigured fields → inherit server
        let tc = s.effective_proxy_timeouts(Some(loc("/c")));
        assert_eq!(tc.read, Duration::from_secs(30));
        // no location → inherit server-level directives
        let td = s.effective_proxy_timeouts(None);
        assert_eq!(td.connect, Duration::from_secs(5));
        assert_eq!(td.read, Duration::from_secs(30));
        assert_eq!(td.send, DEFAULT_PROXY_TIMEOUT);
    }

    #[test]
    fn listen_ssl_and_cert_directives() {
        let block = http_block(
            r#"
            server {
                listen 443 ssl;
                ssl_certificate certs/server.pem;
                ssl_certificate_key certs/server.key;
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert!(s.ssl);
        assert_eq!(s.ssl_certificate, Some(PathBuf::from("certs/server.pem")));
        assert_eq!(
            s.ssl_certificate_key,
            Some(PathBuf::from("certs/server.key"))
        );
        assert_eq!(s.listen.port(), 443);
        // no ssl parameter → false
        let block = http_block("server { listen 8080; }");
        let cfg = parse_http(&block).unwrap();
        assert!(!cfg.servers[0].ssl);
    }

    #[test]
    fn upstream_invalid_forms() {
        // no block
        let block = http_block("upstream x; server { listen 80; }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::UpstreamNoBlock)
        ));
        // empty group (no server)
        let block = http_block("upstream x { } server { listen 80; }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::UpstreamInvalid(_))
        ));
        // weight=0 / illegal
        let block = http_block("upstream x { server 1.2.3.4:80 weight=0; } server { listen 80; }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::UpstreamInvalid(_))
        ));
        let block =
            http_block("upstream x { server 1.2.3.4:80 weight=abc; } server { listen 80; }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::UpstreamInvalid(_))
        ));
        // illegal address port
        let block = http_block("upstream x { server 1.2.3.4:xxx; } server { listen 80; }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::AddressInvalid(_))
        ));
    }

    /// location modifier syntax parsing (mirrors
    /// `location [=|~|~*|^~] pattern`)
    #[test]
    fn location_modifier_kinds() {
        let block = http_block(
            r#"
            server {
                listen 8080;
                location = /exact { }
                location ^~ /pre/ { }
                location ~ \.php$ { }
                location ~* PNG$ { }
                location /plain/ { }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert_eq!(s.locations.len(), 5);
        assert_eq!(s.locations[0].kind, LocationKind::Exact);
        assert_eq!(s.locations[0].prefix, "/exact");
        assert!(s.locations[0].regex.is_none());
        assert_eq!(s.locations[1].kind, LocationKind::PreferPrefix);
        assert_eq!(s.locations[1].prefix, "/pre/");
        assert_eq!(s.locations[2].kind, LocationKind::Regex);
        assert_eq!(s.locations[2].prefix, r"\.php$");
        assert!(s.locations[2].regex.is_some());
        assert_eq!(s.locations[3].kind, LocationKind::RegexCaseInsensitive);
        assert_eq!(s.locations[3].prefix, "PNG$");
        assert_eq!(s.locations[4].kind, LocationKind::Prefix);
        assert_eq!(s.locations[4].prefix, "/plain/");
    }

    /// Glued modifiers (mirrors ngx_http_core_location's
    /// single-argument branch: `=/x`, `^~/x`, `~x`, `~*x`) and
    /// two-argument forms with invalid modifiers EMERG
    #[test]
    fn location_joined_modifiers_and_invalid() {
        let block = http_block(
            r#"
            server {
                listen 8080;
                location =/exact { }
                location ^~/priv/ { }
                location ~\.php$ { }
                location ~*PNG$ { }
                location /plain/ { }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert_eq!(s.locations[0].kind, LocationKind::Exact);
        assert_eq!(s.locations[0].prefix, "/exact");
        assert_eq!(s.locations[1].kind, LocationKind::PreferPrefix);
        assert_eq!(s.locations[1].prefix, "/priv/");
        assert_eq!(s.locations[2].kind, LocationKind::Regex);
        assert_eq!(s.locations[2].prefix, r"\.php$");
        assert!(s.locations[2].regex.is_some());
        assert_eq!(s.locations[3].kind, LocationKind::RegexCaseInsensitive);
        assert_eq!(s.locations[3].prefix, "PNG$");
        assert_eq!(s.locations[4].kind, LocationKind::Prefix);
        assert_eq!(s.locations[4].prefix, "/plain/");

        // two-arg form illegal modifier → EMERG (cf. "invalid location modifier":
        // the `location /foo bar` mod-branch rejection)
        let block = http_block("server { listen 8080; location /foo bar { } }");
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::LocationInvalid(_)));
        assert!(e.to_string().contains("invalid location modifier"));
    }

    /// location selection algorithm (mirrors
    /// ngx_http_core_find_location: exact > ^~ prefix (skipping
    /// regexes) > first regex in declaration order > longest
    /// prefix)
    #[test]
    fn find_location_selection() {
        let block = http_block(
            r#"
            server {
                listen 8080;
                location / { }
                location /dir/ { }
                location = /exact { }
                location ^~ /priv/ { }
                location ~ \.php$ { }
                location ~ img$ { }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let find = |uri: &str| {
            cfg.find_location(&cfg.servers[0], uri)
                .map(|l| l.prefix.clone())
        };
        // exact wins immediately
        assert_eq!(find("/exact").as_deref(), Some("/exact"));
        // ^~ longest prefix skips regex (cf. noregex)
        assert_eq!(find("/priv/a.php").as_deref(), Some("/priv/"));
        // first regex hit in declaration order (\.php$ before img$)
        assert_eq!(find("/a.php").as_deref(), Some(r"\.php$"));
        assert_eq!(find("/b.img").as_deref(), Some("img$"));
        // regex beats plain prefix (without a prefix ^~)
        assert_eq!(find("/dir/x.php").as_deref(), Some(r"\.php$"));
        // no regex hit → longest prefix
        assert_eq!(find("/dir/x").as_deref(), Some("/dir/"));
        assert_eq!(find("/other").as_deref(), Some("/"));
    }

    /// ~* case-insensitive matching
    #[test]
    fn find_location_case_insensitive() {
        let block = http_block("server { listen 8080; location ~* PNG$ { } location / { } }");
        let cfg = parse_http(&block).unwrap();
        let find = |uri: &str| {
            cfg.find_location(&cfg.servers[0], uri)
                .map(|l| l.prefix.clone())
        };
        assert_eq!(find("/a.png").as_deref(), Some("PNG$"));
        assert_eq!(find("/a.PNG").as_deref(), Some("PNG$"));
        // cf.: ~ is case-sensitive
        let block = http_block("server { listen 8080; location ~ PNG$ { } location / { } }");
        let cfg = parse_http(&block).unwrap();
        let find = |uri: &str| {
            cfg.find_location(&cfg.servers[0], uri)
                .map(|l| l.prefix.clone())
        };
        assert_eq!(find("/a.png").as_deref(), Some("/"));
        assert_eq!(find("/a.PNG").as_deref(), Some("PNG$"));
    }

    /// Regex-location config-time validation (mirrors nginx EMERG
    /// semantics): invalid regex / proxy_pass URI part rejected;
    /// alias capture variables supported
    #[test]
    fn location_regex_errors() {
        // illegal regex ("*" is not a valid pattern)
        let block = http_block("server { listen 8080; location ~ * { } }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::LocationInvalid(_))
        ));
        // regex + proxy_pass URI part (cf. ngx_http_proxy_module 4427-4446)
        let block = http_block(
            "server { listen 8080; location ~ /x$ { proxy_pass http://127.0.0.1:9/; } }",
        );
        let e = parse_http(&block).unwrap_err();
        assert!(matches!(e, ConfigError::LocationInvalid(_)));
        assert!(e.to_string().contains("cannot have URI part"));
        // regex + alias: capture variable expansion implemented ($1..$9) — parsing is legal
        let block =
            http_block("server { listen 8080; location ~ ^/x/(\\d+)$ { alias /tmp/$1.dat; } }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(
            cfg.servers[0].locations[0].alias.as_deref(),
            Some(std::path::Path::new("/tmp/$1.dat"))
        );
        // single-arg degenerate form: `location = { }` → the nginx else-branch semantics (empty
        // exact pattern) — replicated as-is (cf. the data[0]=='=' stripping)
        let block = http_block("server { listen 8080; location = { } }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(cfg.servers[0].locations[0].kind, LocationKind::Exact);
        assert_eq!(cfg.servers[0].locations[0].prefix, "");
    }

    /// regex-location proxy_pass without a URI part: full uri
    /// pass-through (mirrors loc_len=0 semantics — the replacement
    /// branch is unreachable, parsing is legal)
    #[test]
    fn regex_location_proxy_no_uri_ok() {
        let block =
            http_block("server { listen 8080; location ~ /x$ { proxy_pass http://127.0.0.1:9; } }");
        let cfg = parse_http(&block).unwrap();
        let loc = cfg.find_location(&cfg.servers[0], "/x").unwrap();
        assert_eq!(loc.kind, LocationKind::Regex);
        assert!(loc.proxy_pass.as_ref().unwrap().uri.is_none());
    }

    #[test]
    fn sendfile_directive() {
        // default off (cf. the nginx sendfile default semantics)
        let block = http_block("server { listen 80; }");
        let cfg = parse_http(&block).unwrap();
        assert!(!cfg.effective_sendfile(&cfg.servers[0], None));
        // http-level on + server-level override + location level (three-level resolution)
        let block = http_block(
            r#"
            sendfile on;
            server {
                listen 80;
                location /a { sendfile off; }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert!(cfg.effective_sendfile(s, None), "http 级 on");
        let loc = cfg.find_location(s, "/a/x").unwrap();
        assert!(
            !cfg.effective_sendfile(s, Some(loc)),
            "location 级 off 覆盖"
        );
        // illegal value rejected (cf. the ngx_conf_set_flag_slot)
        let bad = http_block("sendfile yes_please;\nserver { listen 80; }");
        assert!(parse_http(&bad).is_err());
    }

    #[test]
    fn proxy_pass_uri_variables() {
        // legal variable-URI form (cf. the proxy_pass docs: the URI supports variables)
        let block =
            http_block("server { listen 127.0.0.1:80; proxy_pass http://backend/$uri?$args; }");
        let cfg = parse_http(&block).unwrap();
        let pp = cfg.servers[0].proxy_pass.as_ref().unwrap();
        assert_eq!(pp.uri.as_deref(), Some("/$uri?$args"));

        // unknown variable → config-time rejection (cf. the ngx_http_script compile-time
        // unknown variable EMERG)
        let block = http_block("server { listen 127.0.0.1:80; proxy_pass http://b/$nope; }");
        let err = parse_http(&block).unwrap_err();
        match err {
            ConfigError::ProxyPassInvalid(msg) => {
                assert!(msg.contains("$nope"), "{}", msg);
            }
            other => panic!("{:?}", other),
        }

        // the ${name} brace form is validated too (cf. the nginx conf lexer: { is
        // an in-word special character — the brace form needs quotes, cf. ngx_conf_read_token)
        let block =
            http_block("server { listen 127.0.0.1:80; proxy_pass \"http://b/${alsono}\"; }");
        assert!(matches!(
            parse_http(&block),
            Err(ConfigError::ProxyPassInvalid(_))
        ));

        // the $$ escape is not a variable
        let block = http_block("server { listen 127.0.0.1:80; proxy_pass http://b/$$lit; }");
        let cfg = parse_http(&block).unwrap();
        assert_eq!(
            cfg.servers[0].proxy_pass.as_ref().unwrap().uri.as_deref(),
            Some("/$$lit")
        );
    }

    /// Directive constructor for parse-function unit tests.
    fn dir(name: &str, args: &[&str]) -> Directive {
        Directive {
            name: name.to_string(),
            args: args.iter().map(|s| s.to_string()).collect(),
            block: None,
            line: 1,
        }
    }

    #[test]
    fn fastcgi_pass_forms_and_errors() {
        // valid IPv4 literal
        let d = dir("fastcgi_pass", &["127.0.0.1:9000"]);
        assert_eq!(parse_fastcgi_pass(&d).unwrap(), "127.0.0.1:9000");
        // bracketed IPv6 tolerated (v1 target set: IP literals only)
        let d = dir("fastcgi_pass", &["[::1]:9000"]);
        assert_eq!(parse_fastcgi_pass(&d).unwrap(), "[::1]:9000");
        // URI part rejected (cf. the vendor's addr-only target)
        let d = dir("fastcgi_pass", &["127.0.0.1:9000/uri"]);
        assert!(matches!(
            parse_fastcgi_pass(&d),
            Err(ConfigError::LocationInvalid(_))
        ));
        // missing port
        let d = dir("fastcgi_pass", &["127.0.0.1"]);
        assert!(matches!(
            parse_fastcgi_pass(&d),
            Err(ConfigError::LocationInvalid(_))
        ));
        // hostname (non-IP) rejected in v1
        let d = dir("fastcgi_pass", &["backend:9000"]);
        assert!(matches!(
            parse_fastcgi_pass(&d),
            Err(ConfigError::LocationInvalid(_))
        ));
        // unix-socket target accepted (cf. the vendor's unix family)
        let d = dir("fastcgi_pass", &["unix:/run/php-fpm.sock"]);
        assert_eq!(
            parse_fastcgi_pass(&d).unwrap(),
            "unix:/run/php-fpm.sock",
            "unix 路径原样存储（请求期解析）"
        );
        // unix: with an empty path rejected
        let d = dir("fastcgi_pass", &["unix:"]);
        assert!(matches!(
            parse_fastcgi_pass(&d),
            Err(ConfigError::LocationInvalid(_))
        ));
        // missing argument
        let d = dir("fastcgi_pass", &[]);
        assert!(matches!(
            parse_fastcgi_pass(&d),
            Err(ConfigError::LocationNoBlockArg(_))
        ));
    }

    #[test]
    fn fastcgi_param_forms_and_errors() {
        let d = dir("fastcgi_param", &["SCRIPT_FILENAME", "/srv/app/index.php"]);
        assert_eq!(
            parse_fastcgi_param(&d).unwrap(),
            (
                "SCRIPT_FILENAME".to_string(),
                "/srv/app/index.php".to_string()
            )
        );
        // missing value
        let d = dir("fastcgi_param", &["ONLY_NAME"]);
        assert!(matches!(
            parse_fastcgi_param(&d),
            Err(ConfigError::LocationInvalid(_))
        ));
        // empty name / value
        let d = dir("fastcgi_param", &["", "v"]);
        assert!(matches!(
            parse_fastcgi_param(&d),
            Err(ConfigError::LocationInvalid(_))
        ));
    }

    #[test]
    fn fastcgi_split_path_info_forms_and_errors() {
        let d = dir("fastcgi_split_path_info", &["^(.+\\.php)(/.+)$"]);
        let rx = parse_fastcgi_split_path_info(&d).unwrap();
        // capture semantics: group 1 = script name, group 2 = path info
        // (group 0 excluded — cf. ngx_http_fastcgi_split's captures[])
        let caps = rx.captures("/index.php/about").unwrap();
        assert_eq!(caps[0].as_deref(), Some("/index.php"));
        assert_eq!(caps[1].as_deref(), Some("/about"));
        // optional group 2 not participating → None (no path info)
        let rx2 = CompiledRegex::new("^(.+\\.php)$", false).unwrap();
        let caps2 = rx2.captures("/index.php").unwrap();
        assert_eq!(caps2[0].as_deref(), Some("/index.php"));
        assert_eq!(caps2.len(), 1);
        // invalid regex → config-time error (cf. PCRE compile EMERG)
        let d = dir("fastcgi_split_path_info", &["([unclosed"]);
        assert!(parse_fastcgi_split_path_info(&d).is_err());
    }

    /// `fastcgi_index` parse + location-over-server inheritance (cf. the
    /// vendor's raw string slot merged through the loc_conf chain — the
    /// value appends to a script whose URI ends with '/', see
    /// $fastcgi_script_name).
    #[test]
    fn fastcgi_index_parse_and_inheritance() {
        let block = http_block(
            r#"
            server {
                listen 80;
                fastcgi_index default-index.php;

                location /php {
                    fastcgi_index index.php;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        assert_eq!(s.fastcgi.index.as_deref(), Some("default-index.php"));
        let loc = |p: &str| s.locations.iter().find(|l| l.prefix == p).unwrap();
        assert_eq!(
            s.effective_fastcgi_index(Some(loc("/php"))),
            Some("index.php")
        );
        assert_eq!(
            s.effective_fastcgi_index(None),
            Some("default-index.php"),
            "无 location → server 值"
        );
        // unset → None（无追加）
        let cfg2 = parse_http(&http_block("server { listen 80; }")).unwrap();
        assert_eq!(cfg2.servers[0].effective_fastcgi_index(None), None);
    }

    /// FastCGI phase-timeout directives (parse + per-directive location
    /// inheritance — mirrors the proxy trio; unset phases → 60s).
    #[test]
    fn fastcgi_timeouts_parse_and_inheritance() {
        let block = http_block(
            r#"
            server {
                listen 80;
                fastcgi_connect_timeout 30s;
                fastcgi_read_timeout 90s;

                location /php {
                    fastcgi_send_timeout 5s;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let loc = |p: &str| s.locations.iter().find(|l| l.prefix == p).unwrap();
        let t = s.effective_fastcgi_timeouts(Some(loc("/php")));
        assert_eq!(t.connect, Duration::from_secs(30), "server 级");
        assert_eq!(t.read, Duration::from_secs(90), "server 级");
        assert_eq!(t.send, Duration::from_secs(5), "location 覆盖");
        let t2 = s.effective_fastcgi_timeouts(None);
        assert_eq!(t2.send, Duration::from_secs(60), "未配置 → 60s 缺省");
    }

    /// `fastcgi_keep_conn` parses as a boolean flag and inherits
    /// location → server (cf. the vendor's ngx_http_fastcgi_module
    /// keep_conn conf flag); unset defaults to off.
    #[test]
    fn fastcgi_keep_conn_parse_and_inheritance() {
        let block = http_block(
            r#"
            server {
                listen 80;
                fastcgi_keep_conn on;

                location /php {
                }
                location /noremote {
                    fastcgi_keep_conn off;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let loc = |p: &str| s.locations.iter().find(|l| l.prefix == p).unwrap();
        assert!(
            s.effective_fastcgi_keep_conn(Some(loc("/php"))),
            "server 级 on → location 继承"
        );
        assert!(
            !s.effective_fastcgi_keep_conn(Some(loc("/noremote"))),
            "location 覆盖 off"
        );
        assert!(
            s.effective_fastcgi_keep_conn(None),
            "server 级显式 on，无 location 时仍为 on"
        );
        // A server with nothing set defaults to off.
        let block2 = http_block(
            r#"
            server {
                listen 80;
            }
        "#,
        );
        let cfg2 = parse_http(&block2).unwrap();
        assert!(
            !cfg2.servers[0].effective_fastcgi_keep_conn(None),
            "未配置 → 缺省 off"
        );
    }

    /// fastcgi_param values support variables (cf. the vendor compiling
    /// each value through ngx_http_script_compile): a known variable
    /// parses (the value is stored raw — expanded at request time); an
    /// unknown one is a config-time error.
    #[test]
    fn fastcgi_param_variable_validation() {
        let block = http_block(
            r#"
            server {
                listen 80;
                fastcgi_pass 127.0.0.1:9000;
                fastcgi_param X-Forwarded-For $remote_addr;
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        assert_eq!(
            cfg.servers[0].fastcgi.params[0].1, "$remote_addr",
            "值原样存储（请求期展开）"
        );
        let block = http_block(
            r#"
            server {
                listen 80;
                fastcgi_pass 127.0.0.1:9000;
                fastcgi_param X-Bogus $no_such_var;
            }
        "#,
        );
        let e = parse_http(&block).unwrap_err();
        assert!(
            matches!(e, ConfigError::LocationInvalid(_)) && e.to_string().contains("no_such_var"),
            "{e:?}"
        );
    }

    #[test]
    fn fastcgi_inheritance_server_vs_location() {
        let block = http_block(
            r#"
            server {
                listen 8080;
                fastcgi_pass 127.0.0.1:9000;
                fastcgi_param SERVER_SOFTWARE anginx;
                fastcgi_split_path_info ^(.+\.php)(/.+)$;

                location /php {
                    fastcgi_pass 127.0.0.1:9001;
                    fastcgi_param PHP_VALUE x=1;
                }

                location /plain {
                    root /srv;
                }
            }
        "#,
        );
        let cfg = parse_http(&block).unwrap();
        let s = &cfg.servers[0];
        let loc = |p: &str| s.locations.iter().find(|l| l.prefix == p).unwrap();

        // pass: location overrides server
        assert_eq!(
            s.effective_fastcgi_pass(Some(loc("/php"))),
            Some("127.0.0.1:9001")
        );
        assert_eq!(
            s.effective_fastcgi_pass(Some(loc("/plain"))),
            Some("127.0.0.1:9000")
        );
        // params: server entries first, location entries appended
        let params = s.effective_fastcgi_params(Some(loc("/php")));
        assert_eq!(
            params,
            vec![
                ("SERVER_SOFTWARE".to_string(), "anginx".to_string()),
                ("PHP_VALUE".to_string(), "x=1".to_string()),
            ]
        );
        // split: inherited from server when the location sets none
        assert!(s.effective_fastcgi_split(Some(loc("/plain"))).is_some());
        assert!(s.effective_fastcgi_split(None).is_some());
        assert!(s.effective_fastcgi_split(Some(loc("/php"))).is_some());
    }
}

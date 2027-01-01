//! Config value types and per-directive overrides: gzip / sub_filter /
//! concat / error pages / access log / proxy_pass / fastcgi / upstream
//! (algorithms, `next_upstream` flags, timeouts) / resolver, plus the
//! small value parsers bound to those types.
//!
//! Mirrors nginx's per-module configuration structs (e.g.
//! `ngx_http_upstream_conf_t` in `src/http/ngx_http_upstream.h`) and the
//! core-module conf fields handled in `src/http/ngx_http_core_module.c`.

use std::path::PathBuf;
use std::time::Duration;

use super::error::ConfigError;
use super::parse::parse_time_value;
use super::server::CompiledRegex;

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

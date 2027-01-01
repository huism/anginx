//! Directive parsing: the http/server/location trees to semantic
//! config, the directive dispatch loop through the module registry,
//! and the per-directive parse/apply helpers (listen, root, proxy_pass,
//! fastcgi_*, upstream, try_files, timeouts, ...).
//!
//! Mirrors nginx's `ngx_conf_parse` directive loop
//! (`src/core/ngx_conf_file.c`), the `ngx_http_core_server` /
//! `ngx_http_core_location` / `ngx_http_core_listen` handlers in
//! `src/http/ngx_http_core_module.c`, and the per-module `set_*`
//! config parsers.

use crate::modules::{
    default_registry, CmdContext, HttpScope, LocationScope, ModuleRegistry, ScopeMut, ServerScope,
};
use ngx_conf::Directive;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use super::error::ConfigError;
use super::http::HttpConfig;
use super::server::{compile_regex, CompiledRegex, LocationConfig, LocationKind, ServerConfig};
use super::types::{
    AccessLogConfig, ConcatOverride, ErrorPageConfig, FastcgiConf, FastcgiTarget,
    FastcgiTimeoutOverride, GzipOverride, ImsMode, ProxyPassConfig, ProxyTimeoutOverride,
    ResolverConfig, SubFilterOverride, UpstreamAlgorithm, UpstreamConfig, UpstreamServer,
    DEFAULT_NEXT_UPSTREAM,
};
use super::{DEFAULT_CLIENT_MAX_BODY_SIZE, DEFAULT_INDEX, DEFAULT_MAX_RANGES, DEFAULT_ROOT};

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

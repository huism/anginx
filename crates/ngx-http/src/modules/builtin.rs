//! Built-in modules (one-to-one cf. the modules of nginx
//! src/http/modules/).
//!
//! Registration order is the assembly order (cf. ngx_modules[]):
//! core → ssl → access_log → gzip → try_files → proxy → static. In
//! the CONTENT phase proxy comes before static (static is the
//! fallback); same-phase handlers run in registry order.

use std::path::PathBuf;
use std::sync::Arc;

use ngx_conf::Directive;

use super::{
    static_request_of, CmdContext, CommandDef, FastcgiPlan, FilterCtx, HttpModule, LogCtx,
    ModuleRegistry, Phase, PhaseCtx, PhaseHandlers, PhaseOutcome, ProxyPlan, ScopeMut,
};
use crate::config::{
    self, parse_access_log, parse_bool_flag, parse_error_page, parse_fastcgi_index,
    parse_fastcgi_param, parse_fastcgi_pass, parse_fastcgi_split_path_info, parse_listen,
    parse_proxy_pass, parse_size, parse_try_files, parse_upstream, ConfigError, LocationKind,
    ServerConfig,
};
use crate::parse::Method;
use crate::response::{error_page, HttpResponse};

// ---------------------------------------------------------------------------
// core (cf. ngx_http_core_module.c)
// ---------------------------------------------------------------------------

/// Core module: structural directives (server/location blocks) plus
/// general ones (`listen`, `root`, `index`, `etag`, `autoindex`,
/// `error_page`, `client_max_body_size`, `alias`, `server_name`).
/// Mirrors `ngx_http_core_module`'s `ngx_http_commands[]`.
pub struct CoreModule;

const CORE_COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "server",
        contexts: &[CmdContext::Http],
    },
    CommandDef {
        name: "location",
        contexts: &[CmdContext::Server],
    },
    CommandDef {
        name: "listen",
        contexts: &[CmdContext::Server],
    },
    CommandDef {
        name: "server_name",
        contexts: &[CmdContext::Server],
    },
    CommandDef {
        name: "root",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "index",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "etag",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "if_modified_since",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "resolver",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "resolver_timeout",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "max_ranges",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "proxy_next_upstream",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "proxy_next_upstream_tries",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "proxy_next_upstream_timeout",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "autoindex",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "alias",
        contexts: &[CmdContext::Location],
    },
    CommandDef {
        name: "error_page",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "client_max_body_size",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    // keepalive_timeout: registered to eliminate unknown-directive false reports (used in the §4 example config);
    // the value is parsed and validated but not enforced (idle keepalive timeout enforcement is deferred — same
    // precedent as worker_connections; cf. the ngx_http_core_module directive ownership)
    CommandDef {
        name: "keepalive_timeout",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    // client_header_timeout: request-line/header wait deadline (cf.
    // the ngx_http_core_module directive — default 60s; http/server/
    // location contexts, three-level merge)
    CommandDef {
        name: "client_header_timeout",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    // sendfile: splice zero-copy gate (cf. the ngx_http_core_module
    // sendfile directive; default off — nginx default semantics)
    CommandDef {
        name: "sendfile",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
];

impl HttpModule for CoreModule {
    fn name(&self) -> &'static str {
        "core"
    }

    fn commands(&self) -> &'static [CommandDef] {
        CORE_COMMANDS
    }

    fn apply_command(
        &self,
        d: &Directive,
        scope: &mut ScopeMut<'_>,
        reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        match d.name.as_str() {
            // structured block: recursive parse (cf. the ngx_conf block dispatch + parse_server)
            "server" => {
                let dirs = d.block.as_ref().ok_or(ConfigError::ServerNoBlock)?;
                let srv = config::parse_server_with(dirs, reg)?;
                scope
                    .http
                    .as_mut()
                    .expect("server 指令仅 http 上下文")
                    .servers
                    .push(srv);
                Ok(())
            }
            "location" => {
                let loc = config::parse_location_with(d, reg)?;
                scope
                    .server
                    .as_mut()
                    .expect("location 指令仅 server 上下文")
                    .locations
                    .push(loc);
                Ok(())
            }
            "listen" => {
                let s = scope.server.as_mut().expect("listen 仅 server 上下文");
                let (addr, ssl, reuseport) = parse_listen(d)?;
                *s.listen = Some((addr, ssl));
                *s.reuseport = reuseport;
                Ok(())
            }
            "server_name" => {
                let s = scope.server.as_mut().expect("server_name 仅 server 上下文");
                // default_server flag extraction (cf. the ngx_http_core_server_name
                // "default_server" token — not a name; sets the clcf flag;
                // the remaining tokens form the name list)
                let flagged = d.args.iter().any(|a| a == "default_server");
                let names: Vec<String> = d
                    .args
                    .iter()
                    .filter(|a| a.as_str() != "default_server")
                    .cloned()
                    .collect();
                // config-time validation (cf. the ngx_http_core_server_name EMERG)
                config::validate_server_names(&names)?;
                *s.server_name = names;
                *s.default_server = flagged;
                Ok(())
            }
            "root" => {
                let p = PathBuf::from(config::first_arg(d, "root")?);
                if let Some(s) = scope.server.as_mut() {
                    *s.root = Some(p);
                } else if let Some(l) = scope.location.as_mut() {
                    *l.root = Some(p);
                }
                Ok(())
            }
            "index" => {
                // server level: empty args are an error (cf. current behavior); location level: empty ignored
                if let Some(s) = scope.server.as_mut() {
                    if d.args.is_empty() {
                        return Err(ConfigError::LocationNoBlockArg("index".into()));
                    }
                    *s.index = Some(d.args.clone());
                } else if let Some(l) = scope.location.as_mut() {
                    if !d.args.is_empty() {
                        *l.index = Some(d.args.clone());
                    }
                }
                Ok(())
            }
            "etag" => {
                let v = parse_bool_flag(d, "etag")?;
                if let Some(s) = scope.server.as_mut() {
                    *s.etag = v;
                } else if let Some(l) = scope.location.as_mut() {
                    *l.etag = Some(v);
                }
                Ok(())
            }
            "if_modified_since" => {
                // cf. ngx_conf_set_enum_slot (off/exact/before,
                // ngx_http_core_module.c 132-136)
                let v =
                    d.args.first().map(|s| s.as_str()).ok_or_else(|| {
                        ConfigError::ImsModeInvalid("missing argument".to_string())
                    })?;
                let mode = crate::config::parse_ims_mode(v)?;
                if let Some(h) = scope.http.as_mut() {
                    *h.if_modified_since = mode;
                } else if let Some(s) = scope.server.as_mut() {
                    *s.if_modified_since = Some(mode);
                } else if let Some(l) = scope.location.as_mut() {
                    *l.if_modified_since = Some(mode);
                }
                Ok(())
            }
            "resolver" => {
                // cf. ngx_http_core_resolver: at most one per level
                // (duplicate → error); argument scanning cf.
                // ngx_resolver_create (valid=/ipv4=/ipv6= prefixes,
                // the rest are address literals)
                let parsed = config::parse_resolver_args(&d.args)?;
                if let Some(h) = scope.http.as_mut() {
                    if h.resolver.is_some() {
                        return Err(ConfigError::ResolverDuplicate);
                    }
                    *h.resolver = Some(parsed);
                } else if let Some(s) = scope.server.as_mut() {
                    if s.resolver.is_some() {
                        return Err(ConfigError::ResolverDuplicate);
                    }
                    *s.resolver = Some(parsed);
                } else if let Some(l) = scope.location.as_mut() {
                    if l.resolver.is_some() {
                        return Err(ConfigError::ResolverDuplicate);
                    }
                    *l.resolver = Some(parsed);
                }
                Ok(())
            }
            "resolver_timeout" => {
                // cf. ngx_conf_set_msec_slot (default 30000ms —
                // the effective_resolver_timeout default)
                let v = config::first_arg(d, "resolver_timeout")?;
                let dur = config::parse_time_value(&v, "resolver_timeout")?;
                if let Some(h) = scope.http.as_mut() {
                    *h.resolver_timeout = Some(dur);
                } else if let Some(s) = scope.server.as_mut() {
                    *s.resolver_timeout = Some(dur);
                } else if let Some(l) = scope.location.as_mut() {
                    *l.resolver_timeout = Some(dur);
                }
                Ok(())
            }
            "max_ranges" => {
                // cf. ngx_conf_set_num_slot (default NGX_MAX_INT32_VALUE
                // = DEFAULT_MAX_RANGES; 0 = disable Range handling —
                // ngx_http_range_filter_module line 166)
                let v = config::first_arg(d, "max_ranges")?;
                let n: u64 = v
                    .parse()
                    .map_err(|_| ConfigError::MaxRangesInvalid(v.to_string()))?;
                if let Some(h) = scope.http.as_mut() {
                    *h.max_ranges = n;
                } else if let Some(s) = scope.server.as_mut() {
                    *s.max_ranges = Some(n);
                } else if let Some(l) = scope.location.as_mut() {
                    *l.max_ranges = Some(n);
                }
                Ok(())
            }
            "proxy_next_upstream" => {
                // cf. ngx_http_upstream_module: FT-bit accumulation (repeated directives
                // OR-merged; off → cleared — a subset of the ngx_http_upstream
                // next_upstream |= flags semantics)
                let mut bits = 0u32;
                let mut off = false;
                for a in &d.args {
                    let b = config::parse_next_upstream_flag(a)?;
                    if b == 0 {
                        off = true;
                    } else {
                        bits |= b;
                    }
                }
                if let Some(h) = scope.http.as_mut() {
                    // off → clear-and-replace (cf. the ngx_http_upstream
                    // off branch); otherwise OR-accumulate
                    if off {
                        *h.next_upstream = 0;
                    } else {
                        *h.next_upstream |= bits;
                    }
                } else if let Some(s) = scope.server.as_mut() {
                    let cur = s.next_upstream.unwrap_or_default();
                    *s.next_upstream = Some(if off { 0 } else { cur | bits });
                } else if let Some(l) = scope.location.as_mut() {
                    let cur = l.next_upstream.unwrap_or_default();
                    *l.next_upstream = Some(if off { 0 } else { cur | bits });
                }
                Ok(())
            }
            "proxy_next_upstream_tries" => {
                // cf. ngx_conf_set_num_slot (0 = unlimited → peer budget)
                let v = config::first_arg(d, "proxy_next_upstream_tries")?;
                let n: u32 = v
                    .parse()
                    .map_err(|_| ConfigError::UpstreamInvalid(format!("invalid tries '{}'", v)))?;
                if let Some(h) = scope.http.as_mut() {
                    *h.next_upstream_tries = n;
                } else if let Some(s) = scope.server.as_mut() {
                    *s.next_upstream_tries = Some(n);
                } else if let Some(l) = scope.location.as_mut() {
                    *l.next_upstream_tries = Some(n);
                }
                Ok(())
            }
            "proxy_next_upstream_timeout" => {
                // cf. ngx_conf_set_msec_slot (0 = unlimited)
                let v = config::first_arg(d, "proxy_next_upstream_timeout")?;
                let dur = config::parse_time_value(&v, "proxy_next_upstream_timeout")?;
                if let Some(h) = scope.http.as_mut() {
                    *h.next_upstream_timeout = dur;
                } else if let Some(s) = scope.server.as_mut() {
                    *s.next_upstream_timeout = Some(dur);
                } else if let Some(l) = scope.location.as_mut() {
                    *l.next_upstream_timeout = Some(dur);
                }
                Ok(())
            }
            "autoindex" => {
                let v = parse_bool_flag(d, "autoindex")?;
                if let Some(s) = scope.server.as_mut() {
                    *s.autoindex = v;
                } else if let Some(l) = scope.location.as_mut() {
                    *l.autoindex = Some(v);
                }
                Ok(())
            }
            "alias" => {
                let l = scope.location.as_mut().expect("alias 仅 location 上下文");
                *l.alias = Some(PathBuf::from(config::first_arg(d, "alias")?));
                Ok(())
            }
            "error_page" => {
                // multiple accumulate (cf. the error_pages array append)
                let ep = parse_error_page(d)?;
                if let Some(h) = scope.http.as_mut() {
                    h.error_pages.push(ep);
                } else if let Some(s) = scope.server.as_mut() {
                    s.error_pages.get_or_insert_with(Vec::new).push(ep);
                } else if let Some(l) = scope.location.as_mut() {
                    l.error_pages
                        .get_or_insert_with(Vec::new)
                        .push(parse_error_page(d)?);
                }
                Ok(())
            }
            "client_max_body_size" => {
                let v = parse_size(d, "client_max_body_size")?;
                if let Some(h) = scope.http.as_mut() {
                    *h.client_max_body_size = v;
                } else if let Some(s) = scope.server.as_mut() {
                    *s.client_max_body_size = Some(v);
                } else if let Some(l) = scope.location.as_mut() {
                    *l.client_max_body_size = Some(v);
                }
                Ok(())
            }
            // keepalive_timeout: time-value parse + three-level accumulation (cf.
            // the ngx_http_core_module merge semantics; idle enforcement see
            // effective_keepalive_timeout)
            "keepalive_timeout" => {
                let v = config::first_arg(d, "keepalive_timeout")?;
                let dur = config::parse_time_value(&v, "keepalive_timeout")?;
                if let Some(h) = scope.http.as_mut() {
                    *h.keepalive_timeout = Some(dur);
                } else if let Some(s) = scope.server.as_mut() {
                    *s.keepalive_timeout = Some(dur);
                } else if let Some(l) = scope.location.as_mut() {
                    *l.keepalive_timeout = Some(dur);
                }
                Ok(())
            }
            // client_header_timeout: time-value parse + three-level
            // accumulation (cf. the ngx_http_core_module merge
            // semantics; enforcement see effective_client_header_timeout)
            "client_header_timeout" => {
                let v = config::first_arg(d, "client_header_timeout")?;
                let dur = config::parse_time_value(&v, "client_header_timeout")?;
                if let Some(h) = scope.http.as_mut() {
                    *h.client_header_timeout = Some(dur);
                } else if let Some(s) = scope.server.as_mut() {
                    *s.client_header_timeout = Some(dur);
                } else if let Some(l) = scope.location.as_mut() {
                    *l.client_header_timeout = Some(dur);
                }
                Ok(())
            }
            // sendfile: bool three-level accumulation (cf. ngx_http_core_module;
            // consumed by the http_server splice gate)
            "sendfile" => {
                let v = config::parse_bool_flag(d, "sendfile")?;
                if let Some(h) = scope.http.as_mut() {
                    *h.sendfile = Some(v);
                } else if let Some(s) = scope.server.as_mut() {
                    *s.sendfile = Some(v);
                } else if let Some(l) = scope.location.as_mut() {
                    *l.sendfile = Some(v);
                }
                Ok(())
            }
            other => Err(ConfigError::LocationInvalid(format!(
                "core: unhandled directive '{}'",
                other
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// ssl (cf. ngx_http_ssl_module.c)
// ---------------------------------------------------------------------------

/// TLS module: certificate directives (the `ssl` flag on `listen` is
/// parsed by the core `listen` directive — mirrors how nginx's listen
/// handler cooperates with the ssl module).
pub struct SslModule;

const SSL_COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "ssl_certificate",
        contexts: &[CmdContext::Server],
    },
    CommandDef {
        name: "ssl_certificate_key",
        contexts: &[CmdContext::Server],
    },
];

impl HttpModule for SslModule {
    fn name(&self) -> &'static str {
        "ssl"
    }
    fn commands(&self) -> &'static [CommandDef] {
        SSL_COMMANDS
    }
    fn apply_command(
        &self,
        d: &Directive,
        scope: &mut ScopeMut<'_>,
        _reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        let s = scope.server.as_mut().expect("ssl 指令仅 server 上下文");
        match d.name.as_str() {
            "ssl_certificate" => {
                *s.ssl_certificate = Some(PathBuf::from(config::first_arg(d, "ssl_certificate")?));
            }
            "ssl_certificate_key" => {
                *s.ssl_certificate_key =
                    Some(PathBuf::from(config::first_arg(d, "ssl_certificate_key")?));
            }
            other => {
                return Err(ConfigError::LocationInvalid(format!(
                    "ssl: unhandled directive '{}'",
                    other
                )))
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// access_log (cf. ngx_http_log_module.c)
// ---------------------------------------------------------------------------

/// Access-log module: the `access_log` directive (http level) plus
/// the LOG-phase handler. File open/reopen/buffering belongs to the
/// transport layer (`http_server` manages the log-file lifecycle);
/// the module decides *what* is logged (line content), while
/// `http_server` decides *where* it is written.
pub struct AccessLogModule;

const ACCESS_LOG_COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "access_log",
        contexts: &[CmdContext::Http],
    },
    CommandDef {
        name: "log_format",
        contexts: &[CmdContext::Http],
    },
];

impl HttpModule for AccessLogModule {
    fn name(&self) -> &'static str {
        "access_log"
    }
    fn commands(&self) -> &'static [CommandDef] {
        ACCESS_LOG_COMMANDS
    }
    fn phase_handlers(&self) -> &'static PhaseHandlers {
        static HANDLERS: PhaseHandlers = PhaseHandlers {
            request: &[],
            filter: &[],
            log: &[log_handler],
        };
        &HANDLERS
    }
    fn apply_command(
        &self,
        d: &Directive,
        scope: &mut ScopeMut<'_>,
        _reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        let h = scope
            .http
            .as_mut()
            .expect("access_log/log_format 仅 http 上下文");
        match d.name.as_str() {
            "access_log" => *h.access_log = parse_access_log(d)?,
            // log_format name [escape=...] "fmt"... (cf.
            // the ngx_http_log_module log_format directive)
            "log_format" => {
                let name = config::first_arg(d, "log_format")?.to_string();
                let fmt = crate::access_log::parse_log_format(&d.args[1..])?;
                h.log_formats.push((name, fmt));
            }
            _ => unreachable!(),
        }
        Ok(())
    }
}

/// LOG-phase handler (combined layout cf. ngx_http_log_request;
/// `$request` is reassembled from the parse result; HTTP/0.9 has no
/// version segment).
fn log_handler(ctx: &LogCtx<'_>) -> Option<String> {
    let _cfg = ctx.http.access_log.as_ref()?;
    let uri = String::from_utf8_lossy(&ctx.req.line.uri);
    let request = if ctx.req.line.version.is_09() {
        format!("{} {}", ctx.req.line.method.as_str(), uri)
    } else {
        format!(
            "{} {} HTTP/{}.{}",
            ctx.req.line.method.as_str(),
            uri,
            ctx.req.line.version.major,
            ctx.req.line.version.minor
        )
    };
    let referer = ctx
        .req
        .header("referer")
        .map(|v| String::from_utf8_lossy(v).into_owned());
    let user_agent = ctx
        .req
        .header("user-agent")
        .map(|v| String::from_utf8_lossy(v).into_owned());
    let method = ctx.req.line.method.as_str();
    let fields = crate::access_log::LogFields {
        remote_addr: ctx.remote_addr,
        time_secs: ctx.now_secs,
        request: &request,
        method,
        uri: &uri,
        status: ctx.resp.status,
        // bytes sent (cf. r->sent): streaming hint > streaming file plan
        // length > body length
        body_bytes_sent: ctx.resp.sent_bytes.unwrap_or(match &ctx.resp.file {
            Some(f) => f.len as usize,
            None => ctx.resp.body.len(),
        }),
        referer: referer.as_deref(),
        user_agent: user_agent.as_deref(),
    };
    // format parse (cf. the ngx_http_log_module format-slot lookup — the LOG
    // phase resolves log_formats by name; unknown names fall back to built-in combined)
    let fmt = ctx.http.access_log.as_ref().and_then(|c| {
        ctx.http
            .log_formats
            .iter()
            .find(|(n, _)| *n == c.format)
            .map(|(_, f)| f)
    });
    Some(match fmt {
        Some(f) => crate::access_log::format_custom(f, &fields),
        None => crate::access_log::format_combined(&fields),
    })
}

// ---------------------------------------------------------------------------
// gzip (cf. ngx_http_gzip_module.c)
// ---------------------------------------------------------------------------

/// gzip module: the directive group (three levels) plus the response
/// filter (mirrors the output-filter chain — compresses only 200
/// responses on GET, with a matching type, a valid `gzip` token in
/// `Accept-Encoding`, and above the length threshold; HEAD is not
/// compressed — no body semantics).
pub struct GzipModule;

const GZIP_COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "gzip",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "gzip_types",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "gzip_min_length",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "gzip_comp_level",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "gzip_vary",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
];

impl HttpModule for GzipModule {
    fn name(&self) -> &'static str {
        "gzip"
    }
    fn commands(&self) -> &'static [CommandDef] {
        GZIP_COMMANDS
    }
    fn phase_handlers(&self) -> &'static PhaseHandlers {
        static HANDLERS: PhaseHandlers = PhaseHandlers {
            request: &[],
            filter: &[gzip_filter],
            log: &[],
        };
        &HANDLERS
    }
    fn apply_command(
        &self,
        d: &Directive,
        scope: &mut ScopeMut<'_>,
        _reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        // level partial-override accumulation (http base + server/location overrides, cf.
        // the ngx_conf_merge per-directive merge)
        if let Some(h) = scope.http.as_mut() {
            config::apply_gzip_directive(d, h.gzip_over)?;
        } else if let Some(s) = scope.server.as_mut() {
            config::apply_gzip_directive(d, s.gzip_over)?;
        } else if let Some(l) = scope.location.as_mut() {
            config::apply_gzip_directive(d, l.gzip_over)?;
        }
        Ok(())
    }
}

/// gzip response filter (cf. the handler decision chain of
/// ngx_http_gzip_module).
fn gzip_filter(ctx: &FilterCtx<'_>, resp: &mut HttpResponse) {
    // status set cf. ngx_http_gzip_filter_header_filter (200/403/404;
    // 206 Range not in the set → not compressed); GET only (cf. the r->header_only
    // skip — HEAD sends no compressed body)
    if !matches!(resp.status, 200 | 403 | 404) || ctx.req.line.method != Method::Get {
        return;
    }
    // streaming file response: gzip needs the full body — fallback in the http-layer postprocess
    // (deviation note: streaming and gzip are mutually exclusive; nginx gzip streaming compression deferred)
    if resp.file.is_some() {
        return;
    }
    if resp
        .headers
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case("Content-Encoding"))
    {
        return;
    }
    let gz = ctx.http.effective_gzip(ctx.server, ctx.loc);
    let ct = resp
        .headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("Content-Type"))
        .map(|(_, v)| v.as_str());
    if crate::gzip::should_compress(&gz, ct, resp.body.len(), ctx.req.header("accept-encoding")) {
        match crate::gzip::compress(&resp.body, gz.comp_level) {
            Ok(compressed) => {
                resp.body = compressed;
                resp.headers
                    .push(("Content-Encoding".into(), "gzip".into()));
                // Vary: Accept-Encoding (cf. the ngx_http_header_filter
                // r->gzip_vary + clcf->gzip_vary — appended when the directive is on,
                // cf. the cache-negotiation semantics)
                if gz.vary {
                    resp.headers.push(("Vary".into(), "Accept-Encoding".into()));
                }
                // Content-Length / Transfer-Encoding cleared (cf. the
                // gzip chain replacing content_length): serialize
                // refills Content-Length from the compressed body
                // length; an upstream explicit CL would otherwise
                // survive with a stale value, and a surviving TE would
                // mis-frame the now-complete buffered body
                resp.headers.retain(|(n, _)| {
                    !n.eq_ignore_ascii_case("content-length")
                        && !n.eq_ignore_ascii_case("transfer-encoding")
                });
            }
            Err(e) => ngx_core::ngx_warn!("gzip failed: {}", e),
        }
    }
}

// ---------------------------------------------------------------------------
// sub_filter (cf. ngx_http_sub_filter_module.c)
// ---------------------------------------------------------------------------

/// Sub-filter module: the `sub_filter` / `sub_filter_types` /
/// `sub_filter_once` directive group plus the response filter that
/// rewrites the response body text (mirrors
/// `ngx_http_sub_filter_module`). Registered before gzip so the
/// replacement operates on the uncompressed body.
pub struct SubFilterModule;

const SUB_FILTER_COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "sub_filter",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "sub_filter_types",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "sub_filter_once",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
];

impl HttpModule for SubFilterModule {
    fn name(&self) -> &'static str {
        "sub_filter"
    }
    fn commands(&self) -> &'static [CommandDef] {
        SUB_FILTER_COMMANDS
    }
    fn phase_handlers(&self) -> &'static PhaseHandlers {
        static HANDLERS: PhaseHandlers = PhaseHandlers {
            request: &[],
            filter: &[sub_filter_filter],
            log: &[],
        };
        &HANDLERS
    }
    fn apply_command(
        &self,
        d: &Directive,
        scope: &mut ScopeMut<'_>,
        _reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        if let Some(h) = scope.http.as_mut() {
            config::apply_sub_filter_directive(d, h.sub_filter_over)?;
        } else if let Some(s) = scope.server.as_mut() {
            config::apply_sub_filter_directive(d, s.sub_filter_over)?;
        } else if let Some(l) = scope.location.as_mut() {
            config::apply_sub_filter_directive(d, l.sub_filter_over)?;
        }
        Ok(())
    }
}

/// sub_filter response filter (cf. the ngx_http_sub_filter_module
/// handler: response-body text replacement — types default to
/// text/html, `*` means all types; once replaces only the first
/// occurrence; pairs applied in declaration order. Streamed file
/// responses are materialized in full before replacement — nginx's
/// own sub module filters the output chain statefully (a busy tail
/// carries matches across writes); anginx materializes so the `once`
/// semantics apply to the whole body (deviation: synchronous read).
/// Registered before gzip so the replacement operates on the
/// uncompressed body. When the replacement is active for a response
/// the original framing/validator headers are cleared, mirroring
/// ngx_http_sub_header_filter — the body length can change).
fn sub_filter_filter(ctx: &FilterCtx<'_>, resp: &mut HttpResponse) {
    // HEAD: no replacement (cf. header_only — the body does not pass through the filter, CL keeps the original length)
    if ctx.req.line.method != Method::Get {
        return;
    }
    let sf = ctx.http.effective_sub_filter(ctx.server, ctx.loc);
    if sf.subs.is_empty() {
        return;
    }
    // types matching (cf. sub_filter_types — default text/html; the Content-Type
    // media-type segment participates — the parameter segment (charset etc.) is stripped)
    let ct = resp
        .headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str());
    let ct_main = ct.map(|v| v.split(';').next().unwrap_or("").trim().to_lowercase());
    let matched = match ct_main {
        Some(t) => sf
            .types
            .iter()
            .any(|ty| ty == "*" || ty.eq_ignore_ascii_case(&t)),
        None => false,
    };
    if !matched {
        return;
    }
    // streaming file response: materialize the full body (synchronous
    // read — cf. the doc comment; the framing-header clear below lets
    // serialize re-derive the length from the final body)
    if let Some(f) = resp.file.take() {
        // read through the carried handle when present (open-first
        // carrier — no second path open); None → the path-based read
        let read = match f.fh.as_ref() {
            Some(fh) => crate::static_mod::read_at_all(fh, f.offset, f.len),
            None => crate::static_mod::read_range(&f.path, f.offset, f.len),
        };
        match read {
            Ok(data) => {
                resp.body = data;
            }
            Err(e) => {
                ngx_core::ngx_warn!("sub_filter materialize failed: {}", e);
                resp.file = Some(f);
                return;
            }
        }
    }
    if resp.body.is_empty() {
        return;
    }
    // ngx_http_sub_header_filter parity: with the replacement active the
    // body length can change — the original framing and validator
    // headers no longer describe the output. Clear Content-Length
    // (serialize re-derives it from the final body — the mechanism the
    // file-materialize path already relied on) and Last-Modified / ETag
    // (a stale validator would answer 304 for changed content; the
    // vendor clears both — or weakens the ETag when last_modified is
    // kept — anginx clears).
    resp.headers.retain(|(n, _)| {
        !n.eq_ignore_ascii_case("content-length")
            && !n.eq_ignore_ascii_case("last-modified")
            && !n.eq_ignore_ascii_case("etag")
    });
    // per-pair replacement (declaration order — cf. applying the subs array in order)
    for (from, to) in &sf.subs {
        if from.is_empty() || from.len() > resp.body.len() {
            continue;
        }
        let fb = from.as_bytes();
        if sf.once {
            if let Some(pos) = resp.body.windows(fb.len()).position(|w| w == fb) {
                // Vec::replace_range is a String method — Vec<u8> uses splice
                resp.body
                    .splice(pos..pos + fb.len(), to.as_bytes().iter().copied());
            }
        } else {
            let mut out: Vec<u8> = Vec::with_capacity(resp.body.len());
            let mut rest: &[u8] = &resp.body;
            while let Some(pos) = rest.windows(fb.len()).position(|w| w == fb) {
                out.extend_from_slice(&rest[..pos]);
                out.extend_from_slice(to.as_bytes());
                rest = &rest[pos + fb.len()..];
            }
            out.extend_from_slice(rest);
            resp.body = out;
        }
    }
}

// ---------------------------------------------------------------------------
// try_files (cf. ngx_http_try_files_module.c)
// ---------------------------------------------------------------------------

/// try_files module: a PREACCESS-phase handler (mirrors
/// `ngx_http_try_files_module`, registered in
/// `NGX_HTTP_PREACCESS_PHASE`).
pub struct TryFilesModule;

const TRY_FILES_COMMANDS: &[CommandDef] = &[CommandDef {
    name: "try_files",
    contexts: &[CmdContext::Location],
}];

impl HttpModule for TryFilesModule {
    fn name(&self) -> &'static str {
        "try_files"
    }
    fn commands(&self) -> &'static [CommandDef] {
        TRY_FILES_COMMANDS
    }
    fn phase_handlers(&self) -> &'static PhaseHandlers {
        static HANDLERS: PhaseHandlers = PhaseHandlers {
            request: &[(Phase::PreAccess, try_files_handler)],
            filter: &[],
            log: &[],
        };
        &HANDLERS
    }
    fn apply_command(
        &self,
        d: &Directive,
        scope: &mut ScopeMut<'_>,
        _reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        let l = scope
            .location
            .as_mut()
            .expect("try_files 仅 location 上下文");
        *l.try_files = Some(parse_try_files(d)?);
        Ok(())
    }
}

/// PREACCESS handler (ported from ngx_http_try_files_handler):
/// probes in order (the last item is not probed: `=CODE` → error
/// response; `/uri` → internal-redirect fallback; `@name` is not
/// supported — warn then pass through); a `$uri` hit → Next (the
/// normal flow serves the same file); other hits / `$uri/` → serve
/// that path directly.
fn try_files_handler(ctx: &PhaseCtx<'_>) -> PhaseOutcome {
    let Some(loc) = ctx.loc else {
        return PhaseOutcome::Next;
    };
    let Some(tf) = loc.try_files.as_ref() else {
        return PhaseOutcome::Next;
    };
    let version = ctx.req.line.version;
    let sreq = static_request_of(ctx, version);

    let last_idx = tf.len().saturating_sub(1);
    for (i, item) in tf.iter().enumerate() {
        let last = i == last_idx;

        // last-argument special case (cf. the handler fallback branch: never stat)
        if last {
            if let Some(code) = item.strip_prefix('=') {
                // numeric form validated at config time
                let status: u16 = code.parse().unwrap_or(500);
                return PhaseOutcome::Response(error_page(version, status, ctx.keep_alive));
            }
            if let Some(name) = item.strip_prefix('@') {
                // named-location fallback (cf. ngx_http_named_location:
                // keep the original URI and switch to loc_conf static serving). Deviation: no
                // uri_changes loop protection (single delivery)
                let nloc = ctx
                    .server
                    .locations
                    .iter()
                    .find(|l| matches!(l.kind, LocationKind::Named) && l.prefix == name);
                return match nloc {
                    Some(l) => {
                        let root = ctx.server.effective_root(Some(l));
                        let index = ctx.server.effective_index(Some(l));
                        let mut sreq_n = static_request_of(ctx, version);
                        sreq_n.autoindex = ctx.server.effective_autoindex(Some(l));
                        sreq_n.etag_enabled = ctx.server.effective_etag(Some(l));
                        PhaseOutcome::Response(crate::static_mod::serve_file(
                            root,
                            index,
                            ctx.normalized,
                            &sreq_n,
                        ))
                    }
                    None => {
                        // named location not found → 500 (cf.
                        // ngx_http_named_location "could not find")
                        ngx_core::ngx_warn!("try_files: named location '{}' not found", item);
                        PhaseOutcome::Response(error_page(version, 500, ctx.keep_alive))
                    }
                };
            }
            if item.starts_with('/') {
                return PhaseOutcome::Response(try_files_fallback(
                    item, ctx.root, ctx.index, &sreq,
                ));
            }
            // trailing $uri/$uri/ form: falls through to the stat below (cf. nginx also stats)
        }

        // stat target determination
        let (cand_uri, test_dir) = match item.as_str() {
            "$uri" => (ctx.normalized.to_vec(), false),
            "$uri/" => {
                let mut v = ctx.normalized.to_vec();
                // do not append a duplicate trailing slash (cf. the merge_slashes semantics,
                // avoiding "//" mapping escape)
                if !v.ends_with(b"/") {
                    v.push(b'/');
                }
                (v, true)
            }
            other => {
                // literal relative path (form validated at config time): trailing slash → directory test
                let test_dir = other.ends_with('/');
                let mut v: Vec<u8> = Vec::new();
                if !other.starts_with('/') {
                    v.push(b'/');
                }
                let trimmed = if test_dir {
                    &other[..other.len() - 1]
                } else {
                    other
                };
                v.extend_from_slice(trimmed.as_bytes());
                (v, test_dir)
            }
        };

        let cand = match super::map_uri_path(Some(loc), ctx.root, &cand_uri) {
            Some(p) => p,
            None => continue, // mapping refused (.. defense) → treated as a miss
        };
        let hit = if test_dir {
            cand.is_dir()
        } else {
            cand.is_file()
        };
        if !hit {
            continue;
        }

        // hit: cf. the handler r->uri setting + NGX_DECLINED following phases
        return match item.as_str() {
            "$uri" => PhaseOutcome::Next, // uri unchanged → normal flow serves the same file
            _ => PhaseOutcome::Response(crate::static_mod::serve_path(
                &cand, &cand_uri, ctx.index, &sreq,
            )),
        };
    }
    PhaseOutcome::Next
}

/// try_files last-item `/uri` fallback: internal redirect (cf.
/// ngx_http_internal_redirect; simplification: served directly
/// under the current root, no location re-matching, no try_files
/// recursion).
fn try_files_fallback(
    target: &str,
    root: &std::path::Path,
    index: &[String],
    sreq: &crate::static_mod::StaticRequest<'_>,
) -> HttpResponse {
    // ?args split (cf. split_args; static serving does not consume args)
    let path_part = target.split('?').next().unwrap_or(target);
    let flags = crate::parse::UriFlags {
        complex: path_part.contains('.') || path_part.contains('#'),
        quoted: path_part.contains('%'),
        plus: path_part.contains('+'),
    };
    match crate::uri::normalize(path_part.as_bytes(), flags) {
        Ok(normalized) => crate::static_mod::serve_file(root, index, &normalized, sreq),
        Err(_) => error_page(sreq.version, 404, sreq.keep_alive),
    }
}

// ---------------------------------------------------------------------------
// proxy (cf. ngx_http_proxy_module.c; upstream group parsing merged in — deviation note:
// nginx has a separate ngx_http_upstream_module)
// ---------------------------------------------------------------------------

/// Reverse-proxy module: the `proxy_pass` / `proxy_*_timeout`
/// directives plus the `upstream` block and a CONTENT-phase handler
/// that produces a `ProxyPlan`; the io_uring upstream pipeline itself
/// is executed by `http_server` (mirroring nginx's
/// decision/execution separation).
pub struct ProxyModule;

const PROXY_COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "proxy_pass",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "proxy_connect_timeout",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "proxy_read_timeout",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "proxy_send_timeout",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    // proxy_intercept_errors: upstream-error interception gate (cf.
    // ngx_http_proxy_module — http/server/location contexts; default off)
    CommandDef {
        name: "proxy_intercept_errors",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "upstream",
        contexts: &[CmdContext::Http],
    },
];

impl HttpModule for ProxyModule {
    fn name(&self) -> &'static str {
        "proxy"
    }
    fn commands(&self) -> &'static [CommandDef] {
        PROXY_COMMANDS
    }
    fn phase_handlers(&self) -> &'static PhaseHandlers {
        static HANDLERS: PhaseHandlers = PhaseHandlers {
            request: &[(Phase::Content, proxy_content_handler)],
            filter: &[],
            log: &[],
        };
        &HANDLERS
    }
    fn apply_command(
        &self,
        d: &Directive,
        scope: &mut ScopeMut<'_>,
        _reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        match d.name.as_str() {
            "proxy_pass" => {
                let pp = parse_proxy_pass(d)?;
                // variable validation (cf. the ngx_http_script compile-time unknown
                // variable → EMERG; proxy_pass URI supports variables —
                // sub_filter does not, cf. the vendor
                // ngx_http_sub_filter_module.c having no script compilation)
                if let Some(u) = pp.uri.as_ref() {
                    if let Some(name) = crate::variables::first_unknown_variable(u) {
                        return Err(ConfigError::ProxyPassInvalid(format!(
                            "unknown variable \"${name}\""
                        )));
                    }
                }
                if let Some(s) = scope.server.as_mut() {
                    *s.proxy_pass = Some(pp);
                } else if let Some(l) = scope.location.as_mut() {
                    *l.proxy_pass = Some(pp);
                }
                Ok(())
            }
            "proxy_connect_timeout" | "proxy_read_timeout" | "proxy_send_timeout" => {
                if let Some(s) = scope.server.as_mut() {
                    config::apply_proxy_timeout(d, s.proxy_timeout)?;
                } else if let Some(l) = scope.location.as_mut() {
                    config::apply_proxy_timeout(d, l.proxy_timeout)?;
                }
                Ok(())
            }
            // proxy_intercept_errors: flag three-level accumulation (cf.
            // ngx_http_proxy_module; consumed at the upstream-complete
            // paths — default off)
            "proxy_intercept_errors" => {
                let v = config::parse_bool_flag(d, "proxy_intercept_errors")?;
                if let Some(h) = scope.http.as_mut() {
                    *h.proxy_intercept_errors = Some(v);
                } else if let Some(s) = scope.server.as_mut() {
                    *s.proxy_intercept_errors = Some(v);
                } else if let Some(l) = scope.location.as_mut() {
                    *l.proxy_intercept_errors = Some(v);
                }
                Ok(())
            }
            "upstream" => {
                let name = config::first_arg(d, "upstream")?;
                let block = d.block.as_ref().ok_or(ConfigError::UpstreamNoBlock)?;
                let u = parse_upstream(&name, block)?;
                scope
                    .http
                    .as_mut()
                    .expect("upstream 仅 http 上下文")
                    .upstreams
                    .push(u);
                Ok(())
            }
            other => Err(ConfigError::LocationInvalid(format!(
                "proxy: unhandled directive '{}'",
                other
            ))),
        }
    }

    /// proxy accepts any method (cf. handler dispatch: when
    /// proxy_pass matches, the method is not restricted to GET/HEAD)
    fn accepts_any_method_for(
        &self,
        server: &ServerConfig,
        loc: Option<&crate::config::LocationConfig>,
    ) -> bool {
        server.effective_proxy_pass(loc).is_some()
    }
}

/// CONTENT handler (cf. the dispatch timing of ngx_http_proxy_handler
/// and the plcf->location prefix-replacement semantics — upstream
/// URI construction): no proxy_pass configured → Next (following
/// handlers / static fallback).
fn proxy_content_handler(ctx: &PhaseCtx<'_>) -> PhaseOutcome {
    let Some(pp) = ctx.server.effective_proxy_pass(ctx.loc) else {
        return PhaseOutcome::Next;
    };
    let upstream_uri = match (pp.uri.as_ref(), ctx.loc) {
        (Some(u), l) => {
            // variable expansion (cf. the ngx_http_script proxy_pass compiled-segment
            // evaluation; the context is built only when the template contains $ — common literal paths cost nothing)
            let expanded = if u.contains('$') {
                let hdr = |name: &str| ctx.req.header(name);
                let host_hdr = ctx.req.header("host").map(|v| String::from_utf8_lossy(v));
                let server_name = ctx
                    .server
                    .server_name
                    .iter()
                    .find(|n| !n.starts_with('*') && !n.starts_with('~'))
                    .map(String::as_str);
                let vctx = crate::variables::VarCtx {
                    uri: ctx.normalized,
                    raw_uri: &ctx.req.line.uri,
                    args: ctx.req.line.args.as_deref(),
                    method: ctx.req.line.method.as_str(),
                    host_header: host_hdr.as_deref(),
                    server_name,
                    remote_addr: ctx.remote_addr,
                    scheme: if ctx.server.ssl { "https" } else { "http" },
                    header: &hdr,
                };
                crate::variables::expand(u.as_bytes(), &vctx)
            } else {
                u.as_bytes().to_vec()
            };
            let mut v = expanded;
            // cf. ngx_http_proxy_create_request (vendor ngx_http_proxy_module.c):
            // the variables branch (plcf->proxy_lengths && ctx->vars.uri.len)
            // copies the evaluated URI verbatim — the location tail is NOT
            // appended; only the no-variables branch appends the tail
            // (r->uri[location.len..]) after the static URI
            if !u.contains('$') {
                if let Some(l) = l {
                    v.extend_from_slice(ctx.normalized.get(l.prefix.len()..).unwrap_or(b""));
                }
            }
            v
        }
        (None, _) => ctx.normalized.to_vec(),
    };
    let timeouts = ctx.server.effective_proxy_timeouts(ctx.loc);
    let retry = ctx.http.effective_next_upstream(ctx.server, ctx.loc);
    PhaseOutcome::Proxy(ProxyPlan {
        pass: pp.clone(),
        upstream_uri,
        timeouts,
        retry,
    })
}

// ---------------------------------------------------------------------------
// fastcgi (cf. ngx_http_fastcgi_module.c)
// ---------------------------------------------------------------------------

/// FastCGI module: the `fastcgi_pass` / `fastcgi_param` /
/// `fastcgi_split_path_info` / `fastcgi_index` directives plus a
/// CONTENT-phase handler producing a `FastcgiPlan`; the io_uring
/// responder pipeline is executed by `http_server` (decision/execution
/// separation, cf. the proxy module). The plan is protocol-agnostic
/// (HTTP/1.1 and h2 clients alike — cf. docs/h2-fastcgi.md); targets
/// are IP-literal or unix-socket; the response relays incrementally
/// with the buffered path as the fallback.
pub struct FastcgiModule;

const FASTCGI_COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "fastcgi_pass",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "fastcgi_param",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "fastcgi_split_path_info",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "fastcgi_index",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "fastcgi_connect_timeout",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "fastcgi_read_timeout",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "fastcgi_send_timeout",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
    CommandDef {
        name: "fastcgi_keep_conn",
        contexts: &[CmdContext::Server, CmdContext::Location],
    },
];

impl HttpModule for FastcgiModule {
    fn name(&self) -> &'static str {
        "fastcgi"
    }
    fn commands(&self) -> &'static [CommandDef] {
        FASTCGI_COMMANDS
    }
    fn phase_handlers(&self) -> &'static PhaseHandlers {
        static HANDLERS: PhaseHandlers = PhaseHandlers {
            request: &[(Phase::Content, fastcgi_content_handler)],
            filter: &[],
            log: &[],
        };
        &HANDLERS
    }
    fn apply_command(
        &self,
        d: &Directive,
        scope: &mut ScopeMut<'_>,
        _reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        match d.name.as_str() {
            "fastcgi_pass" => {
                let target = parse_fastcgi_pass(d)?;
                if let Some(s) = scope.server.as_mut() {
                    s.fastcgi.pass = Some(target);
                } else if let Some(l) = scope.location.as_mut() {
                    l.fastcgi.pass = Some(target);
                }
                Ok(())
            }
            "fastcgi_param" => {
                let pv = parse_fastcgi_param(d)?;
                // variable validation (cf. the ngx_http_script compile-time
                // unknown variable → EMERG; fastcgi_param values support
                // variables — the vendor compiles each value through
                // ngx_http_script_compile)
                if let Some(name) = crate::variables::first_unknown_variable(&pv.1) {
                    return Err(ConfigError::LocationInvalid(format!(
                        "fastcgi_param: unknown variable \"${name}\""
                    )));
                }
                if let Some(s) = scope.server.as_mut() {
                    s.fastcgi.params.push(pv);
                } else if let Some(l) = scope.location.as_mut() {
                    l.fastcgi.params.push(pv);
                }
                Ok(())
            }
            "fastcgi_split_path_info" => {
                let rx = parse_fastcgi_split_path_info(d)?;
                if let Some(s) = scope.server.as_mut() {
                    s.fastcgi.split = Some(rx);
                } else if let Some(l) = scope.location.as_mut() {
                    l.fastcgi.split = Some(rx);
                }
                Ok(())
            }
            "fastcgi_index" => {
                let idx = parse_fastcgi_index(d)?;
                if let Some(s) = scope.server.as_mut() {
                    s.fastcgi.index = Some(idx);
                } else if let Some(l) = scope.location.as_mut() {
                    l.fastcgi.index = Some(idx);
                }
                Ok(())
            }
            "fastcgi_connect_timeout" | "fastcgi_read_timeout" | "fastcgi_send_timeout" => {
                if let Some(s) = scope.server.as_mut() {
                    config::apply_fastcgi_timeout(d, &mut s.fastcgi.timeouts)?;
                } else if let Some(l) = scope.location.as_mut() {
                    config::apply_fastcgi_timeout(d, &mut l.fastcgi.timeouts)?;
                }
                Ok(())
            }
            "fastcgi_keep_conn" => {
                let v = parse_bool_flag(d, "fastcgi_keep_conn")?;
                if let Some(s) = scope.server.as_mut() {
                    s.fastcgi.keep_conn = Some(v);
                } else if let Some(l) = scope.location.as_mut() {
                    l.fastcgi.keep_conn = Some(v);
                }
                Ok(())
            }
            other => Err(ConfigError::LocationInvalid(format!(
                "fastcgi: unhandled directive '{}'",
                other
            ))),
        }
    }

    /// fastcgi accepts any method (cf. handler dispatch: when
    /// fastcgi_pass matches, the method is not restricted to GET/HEAD —
    /// PHP scripts handle POST/PUT/etc.)
    fn accepts_any_method_for(
        &self,
        server: &ServerConfig,
        loc: Option<&crate::config::LocationConfig>,
    ) -> bool {
        server.effective_fastcgi_pass(loc).is_some()
    }
}

/// Standard + user parameter list for the request (cf. the vendor's
/// fastcgi_params defaults + the pass_request_headers HTTP_* loop +
/// the user `fastcgi_param` entries). v1: SCRIPT_FILENAME maps through
/// the effective root (the alias mapping is deferred); param values are
/// literal (no variable expansion).
fn fastcgi_params_of(ctx: &PhaseCtx<'_>) -> Vec<(String, String)> {
    let uri = String::from_utf8_lossy(ctx.normalized).into_owned();
    let mut p: Vec<(String, String)> = Vec::with_capacity(24);
    // split_path_info (cf. ngx_http_fastcgi_module's split application:
    // the regex splits the URI into script name + path info; a
    // non-matching URI keeps the whole URI as the script with no path
    // info — the vendor's NGX_REGEX_NO_MATCHED branch)
    let (script, path_info) = match ctx.server.effective_fastcgi_split(ctx.loc) {
        Some(rx) => match rx.captures(&uri) {
            Some(caps) => (
                caps.first()
                    .and_then(|s| s.clone())
                    .unwrap_or_else(|| uri.clone()),
                caps.get(1).and_then(|s| s.clone()).unwrap_or_default(),
            ),
            None => (uri.clone(), String::new()),
        },
        None => (uri.clone(), String::new()),
    };
    // fastcgi_index (cf. the vendor's `$fastcgi_script_name` trailing-'/'
    // append — the standard conf maps SCRIPT_FILENAME/SCRIPT_NAME through
    // that variable; a split script capture ending with '/' takes it too)
    let script = if script.ends_with('/') {
        match ctx.server.effective_fastcgi_index(ctx.loc) {
            Some(idx) if !idx.is_empty() => format!("{script}{idx}"),
            _ => script,
        }
    } else {
        script
    };
    let script_path = ctx.root.join(script.trim_start_matches('/'));
    p.push((
        "SCRIPT_FILENAME".into(),
        script_path.to_string_lossy().into_owned(),
    ));
    p.push(("SCRIPT_NAME".into(), script.clone()));
    // PATH_INFO / PATH_TRANSLATED when the split produced a tail (cf.
    // the standard fastcgi_params pair)
    if !path_info.is_empty() {
        p.push(("PATH_INFO".into(), path_info.clone()));
        p.push((
            "PATH_TRANSLATED".into(),
            ctx.root
                .join(path_info.trim_start_matches('/'))
                .to_string_lossy()
                .into_owned(),
        ));
    }
    p.push(("DOCUMENT_URI".into(), uri.clone()));
    p.push((
        "DOCUMENT_ROOT".into(),
        ctx.root.to_string_lossy().into_owned(),
    ));
    p.push(("REQUEST_METHOD".into(), ctx.req.line.method.as_str().into()));
    // REQUEST_URI: the original raw URI + query (cf. r->unparsed_uri)
    let mut request_uri = String::from_utf8_lossy(&ctx.req.line.uri).into_owned();
    if let Some(args) = ctx.req.line.args.as_deref() {
        request_uri.push('?');
        request_uri.push_str(&String::from_utf8_lossy(args));
    }
    p.push(("REQUEST_URI".into(), request_uri));
    p.push((
        "QUERY_STRING".into(),
        ctx.req
            .line
            .args
            .as_deref()
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .unwrap_or_default(),
    ));
    p.push(("GATEWAY_INTERFACE".into(), "CGI/1.1".into()));
    p.push((
        "SERVER_SOFTWARE".into(),
        concat!("anginx/", env!("CARGO_PKG_VERSION")).into(),
    ));
    p.push((
        "SERVER_PROTOCOL".into(),
        format!(
            "HTTP/{}.{}",
            ctx.req.line.version.major, ctx.req.line.version.minor
        ),
    ));
    p.push(("REMOTE_ADDR".into(), ctx.remote_addr.into()));
    // CONTENT_TYPE / CONTENT_LENGTH when present (cf. the vendor's
    // skip_empty param semantics)
    if let Some(ct) = ctx.req.header("content-type") {
        p.push((
            "CONTENT_TYPE".into(),
            String::from_utf8_lossy(ct).into_owned(),
        ));
    }
    if let Some(cl) = ctx.req.header("content-length") {
        p.push((
            "CONTENT_LENGTH".into(),
            String::from_utf8_lossy(cl).into_owned(),
        ));
    }
    // HTTP_* from the request headers (cf. the vendor's
    // pass_request_headers loop: "HTTP_" prefix, uppercased, '-' → '_';
    // the stored names are lowercased by the parser; content-type /
    // content-length are covered by the CONTENT_* params above)
    for h in &ctx.req.headers {
        let name = String::from_utf8_lossy(&h.name).into_owned();
        if name == "content-type" || name == "content-length" {
            continue;
        }
        let mut key = String::with_capacity(name.len() + 5);
        key.push_str("HTTP_");
        for c in name.chars() {
            if c == '-' {
                key.push('_');
            } else {
                key.extend(c.to_uppercase());
            }
        }
        p.push((key, String::from_utf8_lossy(&h.value).into_owned()));
    }
    // user fastcgi_param entries (appended after the standard set;
    // values support variables — cf. the vendor compiling each value
    // through ngx_http_script_compile; the expansion context mirrors
    // the proxy_pass URI evaluation, and a literal value skips it)
    let user_params = ctx.server.effective_fastcgi_params(ctx.loc);
    if user_params.iter().any(|(_, v)| v.contains('$')) {
        let hdr = |name: &str| ctx.req.header(name);
        let host_hdr = ctx.req.header("host").map(|v| String::from_utf8_lossy(v));
        let server_name = ctx
            .server
            .server_name
            .iter()
            .find(|n| !n.starts_with('*') && !n.starts_with('~'))
            .map(String::as_str);
        let vctx = crate::variables::VarCtx {
            uri: ctx.normalized,
            raw_uri: &ctx.req.line.uri,
            args: ctx.req.line.args.as_deref(),
            method: ctx.req.line.method.as_str(),
            host_header: host_hdr.as_deref(),
            server_name,
            remote_addr: ctx.remote_addr,
            scheme: if ctx.server.ssl { "https" } else { "http" },
            header: &hdr,
        };
        for (name, value) in user_params {
            if value.contains('$') {
                let expanded = crate::variables::expand(value.as_bytes(), &vctx);
                p.push((name, String::from_utf8_lossy(&expanded).into_owned()));
            } else {
                p.push((name, value));
            }
        }
    } else {
        p.extend(user_params);
    }
    p
}

/// CONTENT handler (cf. the dispatch timing of ngx_http_fastcgi_handler):
/// no fastcgi_pass configured → Next (proxy/static fallback order
/// applies).
fn fastcgi_content_handler(ctx: &PhaseCtx<'_>) -> PhaseOutcome {
    let Some(pass) = ctx.server.effective_fastcgi_pass(ctx.loc) else {
        return PhaseOutcome::Next;
    };
    PhaseOutcome::Fastcgi(FastcgiPlan {
        target: pass.to_string(),
        params: fastcgi_params_of(ctx),
        timeouts: ctx.server.effective_fastcgi_timeouts(ctx.loc),
        keep_conn: ctx.server.effective_fastcgi_keep_conn(ctx.loc),
    })
}

// ---------------------------------------------------------------------------
// static (cf. ngx_http_static_module.c)
// ---------------------------------------------------------------------------

/// Static-file module: the CONTENT-phase fallback handler (root/alias
/// dual-path mapping; conditional requests, Range and autoindex are
/// handled inside `static_mod`).
pub struct StaticModule;

impl HttpModule for StaticModule {
    fn name(&self) -> &'static str {
        "static"
    }
    fn phase_handlers(&self) -> &'static PhaseHandlers {
        static HANDLERS: PhaseHandlers = PhaseHandlers {
            request: &[(Phase::Content, static_content_handler)],
            filter: &[],
            log: &[],
        };
        &HANDLERS
    }
    fn apply_command(
        &self,
        _d: &Directive,
        _scope: &mut ScopeMut<'_>,
        _reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        Ok(()) // no directives (root/index/etag/autoindex/alias belong to core)
    }
}

/// CONTENT handler (cf. ngx_http_static_handler).
fn static_content_handler(ctx: &PhaseCtx<'_>) -> PhaseOutcome {
    let sreq = static_request_of(ctx, ctx.req.line.version);
    let resp = match ctx.loc {
        Some(l) if l.alias.is_some() => {
            let alias = l.alias.as_ref().expect("已判 is_some");
            // regex location: $1..$9 capture expansion (cf. ngx_http_sub_
            // variables); prefix location: prefix-strip concatenation
            let fs = if matches!(
                l.kind,
                LocationKind::Regex | LocationKind::RegexCaseInsensitive
            ) {
                crate::static_mod::expand_alias_captures(alias, l.regex.as_ref(), ctx.normalized)
            } else {
                crate::static_mod::map_alias_path(alias, ctx.normalized, l.prefix.len())
            };
            crate::static_mod::serve_path(&fs, ctx.normalized, ctx.index, &sreq)
        }
        _ => crate::static_mod::serve_file(ctx.root, ctx.index, ctx.normalized, &sreq),
    };
    PhaseOutcome::Response(resp)
}

// ---------------------------------------------------------------------------
// concat (cf. ngx_http_concat_module.c)
// ---------------------------------------------------------------------------

/// Concat module: a CONTENT-phase handler (mirrors
/// `ngx_http_concat_module`, registered in `NGX_HTTP_CONTENT_PHASE`).
/// Deviation: nginx merges file outputs via a subrequest chain; this
/// project materializes the merge (synchronous reads concatenated
/// into a single body — streaming chunked output is deferred).
pub struct ConcatModule;

const CONCAT_COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "concat",
        contexts: &[CmdContext::Location],
    },
    CommandDef {
        name: "concat_files",
        contexts: &[CmdContext::Location],
    },
    CommandDef {
        name: "concat_unique",
        contexts: &[CmdContext::Location],
    },
    CommandDef {
        name: "concat_delimiter",
        contexts: &[CmdContext::Location],
    },
];

impl HttpModule for ConcatModule {
    fn name(&self) -> &'static str {
        "concat"
    }
    fn commands(&self) -> &'static [CommandDef] {
        CONCAT_COMMANDS
    }
    fn phase_handlers(&self) -> &'static PhaseHandlers {
        static HANDLERS: PhaseHandlers = PhaseHandlers {
            request: &[(Phase::Content, concat_handler)],
            filter: &[],
            log: &[],
        };
        &HANDLERS
    }
    fn apply_command(
        &self,
        d: &Directive,
        scope: &mut ScopeMut<'_>,
        _reg: &ModuleRegistry,
    ) -> Result<(), ConfigError> {
        let l = scope.location.as_mut().expect("concat 仅 location 上下文");
        config::apply_concat_directive(d, l.concat_over)?;
        Ok(())
    }
}

/// CONTENT handler (ported from ngx_http_concat_handler): reads and
/// concatenates files per the concat_files list (unique dedup — cf.
/// concat_unique default on; separator concat_delimiter — cf.
/// default empty); any missing file → 404 (cf. a failed subrequest
/// failing the whole). Content-Type comes from the first file,
/// Last-Modified from the latest mtime; no ETag is generated
/// (deviation — nginx generates one per subrequest, the merged
/// output has no unified ETag semantics).
fn concat_handler(ctx: &PhaseCtx<'_>) -> PhaseOutcome {
    let Some(loc) = ctx.loc else {
        return PhaseOutcome::Next;
    };
    let ov = loc.concat.effective();
    if !ov.enabled || ov.files.is_empty() {
        return PhaseOutcome::Next;
    }
    let version = ctx.req.line.version;
    let mut body: Vec<u8> = Vec::new();
    let mut first = true;
    let mut ctype: Option<&'static str> = None;
    let mut last_modified: u64 = 0;
    let mut seen: Vec<&str> = Vec::new();
    for f in &ov.files {
        // unique dedup (cf. concat_unique: the same path is merged only once)
        if ov.unique && seen.contains(&f.as_str()) {
            continue;
        }
        seen.push(f);
        // root-relative (cf. the nginx root+file literal concatenation — a leading `/`
        // is a path inside root, not a filesystem-absolute path; Path::join would replace the whole path)
        let path = ctx.root.join(f.trim_start_matches('/'));
        let data = match std::fs::read(&path) {
            Ok(d) => d,
            Err(_) => {
                // cf. subrequest failure → whole-request 404 (error_page postprocessing participates)
                return PhaseOutcome::Response(error_page(version, 404, ctx.keep_alive));
            }
        };
        if ctype.is_none() {
            ctype = Some(crate::static_mod::content_type(&path));
        }
        if let Ok(meta) = std::fs::metadata(&path) {
            if let Ok(t) = meta.modified() {
                let secs = t
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                last_modified = last_modified.max(secs);
            }
        }
        // delimiter (cf. delimiter: inserted between files — not before the first)
        if !first {
            body.extend_from_slice(ov.delimiter.as_bytes());
        }
        first = false;
        body.extend_from_slice(&data);
    }
    let mut resp = HttpResponse::new(version, 200);
    resp.keep_alive = ctx.keep_alive;
    if let Some(ct) = ctype {
        resp.headers.push(("Content-Type".into(), ct.to_string()));
    }
    if last_modified > 0 {
        resp.headers.push((
            "Last-Modified".into(),
            crate::response::format_http_date(last_modified),
        ));
    }
    resp.body = body;
    PhaseOutcome::Response(resp)
}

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
mod tests {
    use super::*;
    use crate::config::{AccessLogConfig, HttpConfig, SubFilterOverride};
    use crate::parse::{HttpVersion, ParsedHeader, ParsedRequest, RequestLine, UriFlags};
    use crate::response::StreamedFile;
    use std::net::SocketAddr;
    use std::path::PathBuf;

    fn req(
        method: Method,
        version: HttpVersion,
        uri: &str,
        headers: &[(&str, &[u8])],
    ) -> ParsedRequest {
        ParsedRequest {
            line: RequestLine {
                method,
                uri: uri.as_bytes().to_vec(),
                args: None,
                version,
                uri_flags: UriFlags::default(),
            },
            headers: headers
                .iter()
                .map(|(n, v)| ParsedHeader {
                    name: n.as_bytes().to_vec(),
                    value: v.to_vec(),
                    invalid: false,
                })
                .collect(),
        }
    }

    fn base_http() -> HttpConfig {
        HttpConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: Default::default(),
            servers: vec![],
            access_log: None,
            log_formats: Vec::new(),
            error_pages: vec![],
            client_max_body_size: crate::config::DEFAULT_CLIENT_MAX_BODY_SIZE,
            gzip: crate::gzip::GzipConfig::default(),
            upstreams: vec![],
            module_kv: Vec::new(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: crate::config::DEFAULT_MAX_RANGES,
            next_upstream: crate::config::DEFAULT_NEXT_UPSTREAM,
            next_upstream_tries: 0,
            next_upstream_timeout: std::time::Duration::ZERO,
        }
    }

    /// Header lookup (HttpResponse has no header() convenience method — local test-side implementation)
    fn hdr<'a>(resp: &'a crate::response::HttpResponse, name: &str) -> Option<&'a str> {
        resp.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn base_server() -> ServerConfig {
        ServerConfig {
            sub_filter: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            if_modified_since: None,
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            fastcgi: Default::default(),
            server_name: vec![],
            default_server: false,
            root: PathBuf::from("html"),
            index: vec!["index.html".into()],
            locations: vec![],
            etag: false,
            autoindex: false,
            error_pages: None,
            client_max_body_size: None,
            gzip: Default::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            ssl: false,
            reuseport: false,
            ssl_certificate: None,
            ssl_certificate_key: None,
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        }
    }

    // ---- gzip_filter (buffered-response direct path — streaming fallback in the http-layer postprocess) ----

    #[test]
    fn gzip_filter_buffered_compress_and_vary() {
        let http = base_http();
        let mut server = base_server();
        server.gzip = crate::config::GzipOverride {
            enabled: Some(true),
            vary: Some(true),
            ..Default::default()
        };
        let r = req(
            Method::Get,
            HttpVersion::HTTP_1_1,
            "/",
            &[("accept-encoding", b"gzip")],
        );
        let ctx = FilterCtx {
            req: &r,
            http: &http,
            server: &server,
            loc: None,
        };

        // compressible text/html (>= min_length 20) → compressed + CE + Vary
        let original: Vec<u8> = std::iter::repeat_n(b'a', 200).collect();
        let mut resp = crate::response::HttpResponse::new(HttpVersion::HTTP_1_1, 200);
        resp.headers
            .push(("Content-Type".into(), "text/html".into()));
        resp.body = original.clone();
        gzip_filter(&ctx, &mut resp);
        assert_eq!(hdr(&resp, "Content-Encoding"), Some("gzip"));
        assert_eq!(hdr(&resp, "Vary"), Some("Accept-Encoding"));
        let mut dec = flate2::read::GzDecoder::new(&resp.body[..]);
        use std::io::Read;
        let mut out = Vec::new();
        dec.read_to_end(&mut out).unwrap();
        assert_eq!(out, original);

        // no AE → not compressed
        let r2 = req(Method::Get, HttpVersion::HTTP_1_1, "/", &[]);
        let ctx2 = FilterCtx {
            req: &r2,
            http: &http,
            server: &server,
            loc: None,
        };
        let mut resp2 = crate::response::HttpResponse::new(HttpVersion::HTTP_1_1, 200);
        resp2
            .headers
            .push(("Content-Type".into(), "text/html".into()));
        resp2.body = original.clone();
        gzip_filter(&ctx2, &mut resp2);
        assert_eq!(resp2.body, original);
        assert_eq!(hdr(&resp2, "Content-Encoding"), None);

        // non-200 / HEAD / existing CE / streaming file → skipped
        for skip in [
            // (closure params for constructing resp): status, method, preset CE, file
            (304, Method::Get, false, false),
            (200, Method::Head, false, false),
            (200, Method::Get, true, false),
            (200, Method::Get, false, true),
        ] {
            let (status, method, has_ce, has_file) = skip;
            let rr = req(
                method,
                HttpVersion::HTTP_1_1,
                "/",
                &[("accept-encoding", b"gzip")],
            );
            let c = FilterCtx {
                req: &rr,
                http: &http,
                server: &server,
                loc: None,
            };
            let mut rp = crate::response::HttpResponse::new(HttpVersion::HTTP_1_1, status);
            rp.headers.push(("Content-Type".into(), "text/html".into()));
            if has_ce {
                rp.headers
                    .push(("Content-Encoding".into(), "identity".into()));
            }
            if has_file {
                rp.file = Some(StreamedFile {
                    path: PathBuf::from("/nonexistent"),
                    offset: 0,
                    len: 200,
                    gzip_level: None,
                    sendfile: false,
                    fh: None,
                });
            }
            rp.body = original.clone();
            let before = rp.body.len();
            gzip_filter(&c, &mut rp);
            assert_eq!(rp.body.len(), before, "skip 场景 ({:?})", skip);
        }
    }

    // ---- sub_filter_filter guard branches ----

    /// ngx_http_sub_header_filter parity: an active replacement clears
    /// the original framing/validator headers (the body length can
    /// change) — Content-Length (serialize re-derives it from the final
    /// body), Last-Modified and ETag — while the replacement itself
    /// still applies.
    #[test]
    fn sub_filter_clears_framing_headers() {
        let http = base_http();
        let server = base_server();
        let r = req(Method::Get, HttpVersion::HTTP_1_1, "/", &[]);
        let sf = SubFilterOverride {
            subs: Some(vec![("foo".to_string(), "foooo".to_string())]),
            once: None,
            types: None,
        };
        let loc = crate::config::LocationConfig {
            concat: Default::default(),
            sub_filter: sf,
            ..loc_base()
        };
        let mut resp = crate::response::HttpResponse::new(HttpVersion::HTTP_1_1, 200);
        resp.headers
            .push(("Content-Type".into(), "text/html".into()));
        resp.headers.push(("Content-Length".into(), "7".into()));
        resp.headers.push((
            "Last-Modified".into(),
            "Tue, 31 Dec 2030 23:59:59 GMT".into(),
        ));
        resp.headers.push(("ETag".into(), "\"abc123\"".into()));
        resp.body = b"foo foo".to_vec();
        sub_filter_filter(
            &FilterCtx {
                req: &r,
                http: &http,
                server: &server,
                loc: Some(&loc),
            },
            &mut resp,
        );
        assert_eq!(resp.body, b"foooo foo", "替换应应用");
        assert!(
            !resp
                .headers
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case("content-length")),
            "Content-Length 应清除（serialize 按最终体长派生）"
        );
        assert!(
            !resp
                .headers
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case("last-modified")),
            "Last-Modified 应清除"
        );
        assert!(
            !resp
                .headers
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case("etag")),
            "ETag 应清除（陈旧验证器会对变更内容回 304）"
        );
    }

    #[test]
    fn sub_filter_guard_branches() {
        let http = base_http();
        let server = base_server();
        let subs = Some(vec![("foo".to_string(), "bar".to_string())]);
        let r = req(Method::Get, HttpVersion::HTTP_1_1, "/", &[]);

        // loc-level override carries subs (server has no override)
        let sf = SubFilterOverride {
            subs,
            once: None,
            types: None,
        };
        let loc = crate::config::LocationConfig {
            concat: Default::default(),
            sub_filter: sf,
            ..loc_base()
        };
        let ctx_loc = FilterCtx {
            req: &r,
            http: &http,
            server: &server,
            loc: Some(&loc),
        };
        let mut resp = crate::response::HttpResponse::new(HttpVersion::HTTP_1_1, 200);
        resp.body = b"foo foo".to_vec();
        sub_filter_filter(&ctx_loc, &mut resp);
        assert_eq!(resp.body, b"foo foo", "无 CT 不替换");

        // types "*" matches all types (application/json)
        let mut loc_all = loc.clone();
        loc_all.sub_filter.types = Some(vec!["*".into()]);
        let mut resp2 = crate::response::HttpResponse::new(HttpVersion::HTTP_1_1, 200);
        resp2
            .headers
            .push(("Content-Type".into(), "application/json".into()));
        resp2.body = b"foo".to_vec();
        sub_filter_filter(
            &FilterCtx {
                req: &r,
                http: &http,
                server: &server,
                loc: Some(&loc_all),
            },
            &mut resp2,
        );
        assert_eq!(resp2.body, b"bar");

        // empty body → early exit
        let mut resp3 = crate::response::HttpResponse::new(HttpVersion::HTTP_1_1, 200);
        resp3
            .headers
            .push(("Content-Type".into(), "text/html".into()));
        sub_filter_filter(
            &FilterCtx {
                req: &r,
                http: &http,
                server: &server,
                loc: Some(&loc),
            },
            &mut resp3,
        );
        assert!(resp3.body.is_empty());

        // from longer than body → skipped (no panic)
        let mut loc_long = loc.clone();
        loc_long.sub_filter.subs = Some(vec![("a-very-long-string".to_string(), "x".to_string())]);
        let mut resp4 = crate::response::HttpResponse::new(HttpVersion::HTTP_1_1, 200);
        resp4
            .headers
            .push(("Content-Type".into(), "text/html".into()));
        resp4.body = b"foo".to_vec();
        sub_filter_filter(
            &FilterCtx {
                req: &r,
                http: &http,
                server: &server,
                loc: Some(&loc_long),
            },
            &mut resp4,
        );
        assert_eq!(resp4.body, b"foo");

        // once miss → unchanged
        let mut resp5 = crate::response::HttpResponse::new(HttpVersion::HTTP_1_1, 200);
        resp5
            .headers
            .push(("Content-Type".into(), "text/html".into()));
        resp5.body = b"baz".to_vec();
        sub_filter_filter(
            &FilterCtx {
                req: &r,
                http: &http,
                server: &server,
                loc: Some(&loc),
            },
            &mut resp5,
        );
        assert_eq!(resp5.body, b"baz");

        // streaming file materialization failure (path missing) → restore file, body untouched
        let mut resp6 = crate::response::HttpResponse::new(HttpVersion::HTTP_1_1, 200);
        resp6
            .headers
            .push(("Content-Type".into(), "text/html".into()));
        resp6.file = Some(StreamedFile {
            path: PathBuf::from("/nonexistent-sub-filter-target"),
            offset: 0,
            len: 10,
            gzip_level: None,
            sendfile: false,
            fh: None,
        });
        sub_filter_filter(
            &FilterCtx {
                req: &r,
                http: &http,
                server: &server,
                loc: Some(&loc),
            },
            &mut resp6,
        );
        assert!(resp6.file.is_some(), "物化失败应恢复流式源");
        assert!(resp6.body.is_empty());
    }

    fn loc_base() -> crate::config::LocationConfig {
        crate::config::LocationConfig {
            kind: crate::config::LocationKind::Prefix,
            fastcgi: Default::default(),
            sendfile: None,
            proxy_intercept_errors: None,
            prefix: "/".into(),
            regex: None,
            if_modified_since: None,
            root: None,
            index: None,
            etag: None,
            autoindex: None,
            error_pages: None,
            client_max_body_size: None,
            alias: None,
            try_files: None,
            gzip: Default::default(),
            sub_filter: Default::default(),
            concat: Default::default(),
            proxy_pass: None,
            proxy_timeout: Default::default(),
            keepalive_timeout: None,
            client_header_timeout: None,
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        }
    }

    // ---- access_log log_handler ----

    #[test]
    fn access_log_handler_formats() {
        let http = base_http();
        let mut resp = crate::response::HttpResponse::new(HttpVersion::HTTP_1_1, 200);
        resp.body = b"hello".to_vec();

        // not configured → None
        let ctx = LogCtx {
            req: &req(Method::Get, HttpVersion::HTTP_1_1, "/", &[]),
            resp: &resp,
            remote_addr: "1.2.3.4",
            now_secs: 1_704_067_200,
            http: &http,
        };
        assert!(log_handler(&ctx).is_none());

        // after configuration: 1.1 full format + 0.9 no-version segment + sent_bytes priority
        let mut http2 = base_http();
        http2.access_log = Some(AccessLogConfig {
            path: PathBuf::from("/dev/null"),
            format: "combined".to_string(),
        });
        let r11 = req(
            Method::Get,
            HttpVersion::HTTP_1_1,
            "/x",
            &[("user-agent", b"ua/1")],
        );
        let ctx2 = LogCtx {
            req: &r11,
            resp: &resp,
            remote_addr: "1.2.3.4",
            now_secs: 1_704_067_200,
            http: &http2,
        };
        let line = log_handler(&ctx2).unwrap();
        assert!(line.contains("\"GET /x HTTP/1.1\""), "{line}");
        assert!(line.contains("ua/1"), "{line}");
        assert!(line.contains(" 200 5 "), "{line}");

        let r09 = req(Method::Get, HttpVersion::HTTP_0_9, "/y", &[]);
        let ctx3 = LogCtx {
            req: &r09,
            resp: &resp,
            remote_addr: "1.2.3.4",
            now_secs: 1_704_067_200,
            http: &http2,
        };
        let line9 = log_handler(&ctx3).unwrap();
        assert!(line9.contains("\"GET /y\""), "{line9}");
        assert!(!line9.contains("HTTP/"), "{line9}");
    }

    /// fastcgi_index (cf. the vendor's `$fastcgi_script_name` trailing-'/'
    /// append — the standard conf maps SCRIPT_FILENAME/SCRIPT_NAME through
    /// that variable; a split script ending with '/' takes the index too).
    #[test]
    fn fastcgi_params_index_appends_on_trailing_slash() {
        let http = base_http();
        let root = PathBuf::from("/srv/www");
        let params_for = |server: &ServerConfig, uri: &str| -> Vec<(String, String)> {
            let r = req(Method::Get, HttpVersion::HTTP_1_1, uri, &[]);
            let normalized: Vec<u8> = uri.as_bytes().to_vec();
            let ctx = PhaseCtx {
                req: &r,
                normalized: &normalized,
                http: &http,
                server,
                loc: None,
                keep_alive: false,
                remote_addr: "127.0.0.1",
                root: &root,
                index: &server.index,
                etag: false,
                autoindex: false,
            };
            fastcgi_params_of(&ctx)
        };
        let get = |params: &[(String, String)], name: &str| -> String {
            params
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };

        // trailing '/' + index configured → appended to both script params
        let mut s = base_server();
        s.fastcgi.index = Some("index.php".into());
        let params = params_for(&s, "/dir/");
        assert_eq!(get(&params, "SCRIPT_FILENAME"), "/srv/www/dir/index.php");
        assert_eq!(get(&params, "SCRIPT_NAME"), "/dir/index.php");

        // no index → the script passes through unchanged
        let s2 = base_server();
        let params2 = params_for(&s2, "/dir/");
        assert_eq!(get(&params2, "SCRIPT_FILENAME"), "/srv/www/dir/");
        assert_eq!(get(&params2, "SCRIPT_NAME"), "/dir/");

        // non-trailing '/' → no append
        let params3 = params_for(&s, "/a.php");
        assert_eq!(get(&params3, "SCRIPT_FILENAME"), "/srv/www/a.php");
        assert_eq!(get(&params3, "SCRIPT_NAME"), "/a.php");

        // split_path_info: a script capture ending with '/' takes the index
        let mut s4 = base_server();
        s4.fastcgi.index = Some("index.php".into());
        s4.fastcgi.split = Some(crate::config::CompiledRegex::new(r"^(.+/)(.*)$", false).unwrap());
        let params4 = params_for(&s4, "/dir/x");
        assert_eq!(get(&params4, "SCRIPT_FILENAME"), "/srv/www/dir/index.php");
        assert_eq!(get(&params4, "SCRIPT_NAME"), "/dir/index.php");
        assert_eq!(get(&params4, "PATH_INFO"), "x");
    }

    /// FastcgiPlan carries the resolved phase timeouts (the
    /// `fastcgi_*_timeout` directives land in the pipeline through the
    /// plan — decision/execution separation).
    #[test]
    fn fastcgi_plan_timeouts_resolution() {
        let http = base_http();
        let root = PathBuf::from("/srv/www");
        let r = req(Method::Get, HttpVersion::HTTP_1_1, "/x.php", &[]);
        let normalized: Vec<u8> = b"/x.php".to_vec();
        let plan_timeouts = |server: &ServerConfig| -> config::ProxyTimeouts {
            let ctx = PhaseCtx {
                req: &r,
                normalized: &normalized,
                http: &http,
                server,
                loc: None,
                keep_alive: false,
                remote_addr: "127.0.0.1",
                root: &root,
                index: &server.index,
                etag: false,
                autoindex: false,
            };
            match fastcgi_content_handler(&ctx) {
                PhaseOutcome::Fastcgi(p) => p.timeouts,
                other => panic!("期望 Fastcgi 计划: {other:?}"),
            }
        };
        let d60 = std::time::Duration::from_secs(60);
        // unset directives → 60s per phase
        let mut s = base_server();
        s.fastcgi.pass = Some("127.0.0.1:9000".into());
        let t = plan_timeouts(&s);
        assert_eq!((t.connect, t.read, t.send), (d60, d60, d60));
        // custom per phase; unset phases keep the default
        let mut s2 = base_server();
        s2.fastcgi.pass = Some("127.0.0.1:9000".into());
        s2.fastcgi.timeouts = config::FastcgiTimeoutOverride {
            connect: Some(std::time::Duration::from_secs(30)),
            read: Some(std::time::Duration::from_secs(90)),
            send: None,
        };
        let t2 = plan_timeouts(&s2);
        assert_eq!(t2.connect, std::time::Duration::from_secs(30));
        assert_eq!(t2.read, std::time::Duration::from_secs(90));
        assert_eq!(t2.send, d60);
    }

    /// fastcgi_param values expand variables at request time (cf. the
    /// vendor compiling each value through ngx_http_script_compile):
    /// `$remote_addr` / `$uri` / `$request_method` / `$scheme` resolve,
    /// a mixed literal+variable template expands, and a literal value
    /// passes through unchanged (the standard set is unaffected).
    #[test]
    fn fastcgi_params_variable_expansion() {
        let http = base_http();
        let root = PathBuf::from("/srv/www");
        let r = req(Method::Get, HttpVersion::HTTP_1_1, "/x.php", &[]);
        let normalized: Vec<u8> = b"/x.php".to_vec();
        let params_for = |server: &ServerConfig, remote: &str| -> Vec<(String, String)> {
            let ctx = PhaseCtx {
                req: &r,
                normalized: &normalized,
                http: &http,
                server,
                loc: None,
                keep_alive: false,
                remote_addr: remote,
                root: &root,
                index: &server.index,
                etag: false,
                autoindex: false,
            };
            fastcgi_params_of(&ctx)
        };
        let get = |params: &[(String, String)], name: &str| -> String {
            params
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        let mut s = base_server();
        s.fastcgi.pass = Some("127.0.0.1:9000".into());
        s.fastcgi.params = vec![
            ("X-Remote".into(), "$remote_addr".into()),
            ("X-Uri".into(), "$uri".into()),
            ("X-Method".into(), "$request_method".into()),
            ("X-Scheme".into(), "$scheme".into()),
            ("X-Mixed".into(), "prefix/$uri/suffix".into()),
            ("X-Literal".into(), "plain-value".into()),
        ];
        let params = params_for(&s, "203.0.113.9");
        assert_eq!(get(&params, "X-Remote"), "203.0.113.9", "$remote_addr");
        assert_eq!(get(&params, "X-Uri"), "/x.php", "$uri");
        assert_eq!(get(&params, "X-Method"), "GET", "$request_method");
        assert_eq!(get(&params, "X-Scheme"), "http", "$scheme（ssl=false）");
        assert_eq!(get(&params, "X-Mixed"), "prefix//x.php/suffix", "混合模板");
        assert_eq!(get(&params, "X-Literal"), "plain-value", "字面量不变");
        // the standard set is unaffected by the expansion path
        assert_eq!(get(&params, "SCRIPT_FILENAME"), "/srv/www/x.php");
    }
}

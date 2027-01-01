//! Core module: structural directives (server/location blocks) plus
//! the general ones (listen, root, index, etag, autoindex,
//! error_page, client_max_body_size, alias, server_name).
//!
//! cf. `ngx_http_core_module.c` (ngx_http_commands[]).

use super::{CmdContext, CommandDef, HttpModule, ModuleRegistry, ScopeMut};
use crate::config::{
    self, parse_bool_flag, parse_error_page, parse_listen, parse_size, ConfigError,
};
use ngx_conf::Directive;
use std::path::PathBuf;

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

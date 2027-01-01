//! Reverse-proxy content-handler module.
//!
//! cf. `ngx_http_proxy_module.c`.

use super::{
    CmdContext, CommandDef, HttpModule, ModuleRegistry, Phase, PhaseCtx, PhaseHandlers,
    PhaseOutcome, ProxyPlan, ScopeMut,
};
use crate::config::{self, parse_proxy_pass, parse_upstream, ConfigError, ServerConfig};
use ngx_conf::Directive;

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

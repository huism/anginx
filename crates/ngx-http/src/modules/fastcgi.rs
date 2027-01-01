//! FastCGI module: params assembly and the content handler.
//!
//! cf. `ngx_http_fastcgi_module.c`.

use super::{
    CmdContext, CommandDef, FastcgiPlan, HttpModule, ModuleRegistry, Phase, PhaseCtx,
    PhaseHandlers, PhaseOutcome, ScopeMut,
};
use crate::config::{
    self, parse_bool_flag, parse_fastcgi_index, parse_fastcgi_param, parse_fastcgi_pass,
    parse_fastcgi_split_path_info, ConfigError, ServerConfig,
};
use ngx_conf::Directive;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::testkit::{base_http, base_server, req};
    use crate::parse::HttpVersion;
    use crate::parse::Method;
    use std::path::PathBuf;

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

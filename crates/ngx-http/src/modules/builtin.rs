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
    static_request_of, CmdContext, CommandDef, FilterCtx, HttpModule, LogCtx, ModuleRegistry,
    Phase, PhaseCtx, PhaseHandlers, PhaseOutcome, ProxyPlan, ScopeMut,
};
use crate::config::{
    self, parse_access_log, parse_bool_flag, parse_error_page, parse_listen, parse_proxy_pass,
    parse_size, parse_try_files, parse_upstream, ConfigError, LocationKind, ServerConfig,
};
use crate::parse::Method;
use crate::response::{error_page, HttpResponse};

// ---------------------------------------------------------------------------
// core（对照 ngx_http_core_module.c）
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
    // keepalive_timeout：注册以消除未知指令误报（§4 示例配置使用）；
    // 值解析校验但不强制执行（空闲 keepalive 超时强制留后续——同
    // worker_connections 先例；对照 ngx_http_core_module 指令归属）
    CommandDef {
        name: "keepalive_timeout",
        contexts: &[CmdContext::Http, CmdContext::Server, CmdContext::Location],
    },
    // sendfile：splice 零拷贝门禁（对照 ngx_http_core_module 的
    // sendfile 指令；缺省 off——nginx 缺省语义）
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
            // 结构块：递归解析（对照 ngx_conf 块分派 + parse_server）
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
                // default_server 标志提取（对照 ngx_http_core_server_name
                // 的 "default_server" token——非名字，置 clcf 标志；
                // 其余 token 为名字列表）
                let flagged = d.args.iter().any(|a| a == "default_server");
                let names: Vec<String> = d
                    .args
                    .iter()
                    .filter(|a| a.as_str() != "default_server")
                    .cloned()
                    .collect();
                // 配置期校验（对照 ngx_http_core_server_name EMERG）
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
                // server 级：空参数报错（对照现状）；location 级：空忽略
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
                // 对照 ngx_conf_set_enum_slot（off/exact/before，
                // ngx_http_core_module.c 132-136）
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
                // 对照 ngx_http_core_resolver：每级至多一条
                // （duplicate → 报错）；参数扫描对照
                // ngx_resolver_create（valid=/ipv4=/ipv6= 前缀，
                // 其余为地址字面量）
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
                // 对照 ngx_conf_set_msec_slot（默认 30000ms——
                // effective_resolver_timeout 缺省）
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
                // 对照 ngx_conf_set_num_slot（缺省 NGX_MAX_INT32_VALUE
                // = DEFAULT_MAX_RANGES；0 = 禁用 Range 处理——
                // ngx_http_range_filter_module 166 行）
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
                // 对照 ngx_http_upstream_module：FT 位累积（重复指令
                // OR 合并；off → 清零—— ngx_http_upstream 的
                // next_upstream |= flags 语义子集）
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
                    // off → 清零替换（对照 ngx_http_upstream 的
                    // off 分支）；否则 OR 累积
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
                // 对照 ngx_conf_set_num_slot（0 = 无限 → peer 预算）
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
                // 对照 ngx_conf_set_msec_slot（0 = 无限）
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
                // 多条累积（对照 error_pages 数组 append）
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
            // keepalive_timeout：时间值解析 + 三级累积（对照
            // ngx_http_core_module 的 merge 语义；空闲强制见
            // effective_keepalive_timeout）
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
            // sendfile：bool 三级累积（对照 ngx_http_core_module；
            // http_server splice 门禁消费）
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
// ssl（对照 ngx_http_ssl_module.c）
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
// access_log（对照 ngx_http_log_module.c）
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
            // log_format name [escape=...] "fmt"...（对照
            // ngx_http_log_module 的 log_format 指令）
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
        // 已发送字节（对照 r->sent）：流式提示 > 流式文件计划
        // 长度 > body 长度
        body_bytes_sent: ctx.resp.sent_bytes.unwrap_or(match &ctx.resp.file {
            Some(f) => f.len as usize,
            None => ctx.resp.body.len(),
        }),
        referer: referer.as_deref(),
        user_agent: user_agent.as_deref(),
    };
    // 格式解析（对照 ngx_http_log_module 的 format 槽查询——LOG
    // 阶段按名解析 log_formats；未知名回退内置 combined）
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
// gzip（对照 ngx_http_gzip_module.c）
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
        // 层级部分覆盖累积（http 基值 + server/location 覆盖，对照
        // ngx_conf_merge 逐指令合并）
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
    // 状态集对照 ngx_http_gzip_filter_header_filter（200/403/404；
    // 206 Range 不在集合 → 不压缩）；GET only（对照 r->header_only
    // 跳过——HEAD 不发压缩体）
    if !matches!(resp.status, 200 | 403 | 404) || ctx.req.line.method != Method::Get {
        return;
    }
    // 流式文件响应：gzip 需全量 body——回退在 http 层 postprocess
    // （偏差记录：流式与 gzip 互斥，nginx gzip 流式压缩留后续）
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
                // Vary: Accept-Encoding（对照 ngx_http_header_filter
                // 的 r->gzip_vary + clcf->gzip_vary——指令开启时附加，
                // 缓存协商语义对照）
                if gz.vary {
                    resp.headers.push(("Vary".into(), "Accept-Encoding".into()));
                }
                // Content-Length 由 serialize 按压缩后 body 长度自动补
                //（对照 gzip 链替换 content_length）
            }
            Err(e) => ngx_core::ngx_warn!("gzip failed: {}", e),
        }
    }
}

// ---------------------------------------------------------------------------
// sub_filter（对照 ngx_http_sub_filter_module.c）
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
/// responses are materialized in full before replacement — cf.
/// nginx sub_filter requiring full buffering (deviation:
/// synchronous read). Registered before gzip so the replacement
/// operates on the uncompressed body).
fn sub_filter_filter(ctx: &FilterCtx<'_>, resp: &mut HttpResponse) {
    // HEAD：不做替换（对照 header_only——body 不参与过滤，CL 保留原长）
    if ctx.req.line.method != Method::Get {
        return;
    }
    let sf = ctx.http.effective_sub_filter(ctx.server, ctx.loc);
    if sf.subs.is_empty() {
        return;
    }
    // types 判定（对照 sub_filter_types——缺省 text/html；Content-Type
    // 的媒体类型段参与匹配——参数段（charset 等）剔除）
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
    // 流式文件响应：物化全量 body（对照 nginx 全缓冲要求——偏差：
    // 同步读；显式 CL 去除后 serialize 按新体长自动补——对照 gzip 链）
    if let Some(f) = resp.file.take() {
        match crate::static_mod::read_range(&f.path, f.offset, f.len) {
            Ok(data) => {
                resp.body = data;
                resp.headers
                    .retain(|(n, _)| !n.eq_ignore_ascii_case("content-length"));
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
    // 逐对替换（声明序——对照 subs 数组顺序应用）
    for (from, to) in &sf.subs {
        if from.is_empty() || from.len() > resp.body.len() {
            continue;
        }
        let fb = from.as_bytes();
        if sf.once {
            if let Some(pos) = resp.body.windows(fb.len()).position(|w| w == fb) {
                // Vec::replace_range 是 String 方法——Vec<u8> 用 splice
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
// try_files（对照 ngx_http_try_files_module.c）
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

        // 末位参数特判（对照 handler 的 fallback 分支：恒不 stat）
        if last {
            if let Some(code) = item.strip_prefix('=') {
                // 配置期已校验数字形式
                let status: u16 = code.parse().unwrap_or(500);
                return PhaseOutcome::Response(error_page(version, status, ctx.keep_alive));
            }
            if let Some(name) = item.strip_prefix('@') {
                // 命名 location fallback（对照 ngx_http_named_location：
                // 保留原 URI 换 loc_conf 静态服务）。偏差：无
                // uri_changes 环保护（单次交付）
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
                            &root,
                            &index,
                            ctx.normalized,
                            &sreq_n,
                        ))
                    }
                    None => {
                        // 找不到命名 location → 500（对照
                        // ngx_http_named_location "could not find"）
                        ngx_core::ngx_warn!("try_files: named location '{}' not found", item);
                        PhaseOutcome::Response(error_page(version, 500, ctx.keep_alive))
                    }
                };
            }
            if item.starts_with('/') {
                return PhaseOutcome::Response(try_files_fallback(
                    item, &ctx.root, &ctx.index, &sreq,
                ));
            }
            // 末位 $uri/$uri/ 形式：落入下方 stat（对照 nginx 亦 stat）
        }

        // stat 目标判定
        let (cand_uri, test_dir) = match item.as_str() {
            "$uri" => (ctx.normalized.to_vec(), false),
            "$uri/" => {
                let mut v = ctx.normalized.to_vec();
                // 尾斜杠已存在则不重复追加（对照 merge_slashes 语义，
                // 避免 "//" 映射逃逸）
                if !v.ends_with(b"/") {
                    v.push(b'/');
                }
                (v, true)
            }
            other => {
                // 字面相对路径（配置期已校验形式）：尾斜杠 → 目录测试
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

        let cand = match super::map_uri_path(Some(loc), &ctx.root, &cand_uri) {
            Some(p) => p,
            None => continue, // 映射拒绝（.. 防御）→ 视为 miss
        };
        let hit = if test_dir {
            cand.is_dir()
        } else {
            cand.is_file()
        };
        if !hit {
            continue;
        }

        // 命中：对照 handler 的 r->uri 设定 + NGX_DECLINED 后续阶段
        return match item.as_str() {
            "$uri" => PhaseOutcome::Next, // uri 不变 → 正常流程服务同一文件
            _ => PhaseOutcome::Response(crate::static_mod::serve_path(
                &cand, &cand_uri, &ctx.index, &sreq,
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
    // ?args 分割（对照 split_args；静态服务不消费 args）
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
// proxy（对照 ngx_http_proxy_module.c；upstream 组解析并入——偏差记录：
// nginx 为独立 ngx_http_upstream_module）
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
                // 变量校验（对照 ngx_http_script 编译期 unknown
                // variable → EMERG；proxy_pass URI 支持变量——
                // sub_filter 不支持，对照 vendor
                // ngx_http_sub_filter_module.c 无 script 编译）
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
            // 变量展开（对照 ngx_http_script 的 proxy_pass 编译段
            // 求值；模板含 $ 时才构建上下文——常见字面路径零开销）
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
            if let Some(l) = l {
                v.extend_from_slice(ctx.normalized.get(l.prefix.len()..).unwrap_or(b""));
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
// static（对照 ngx_http_static_module.c）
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
        Ok(()) // 无指令（root/index/etag/autoindex/alias 属 core）
    }
}

/// CONTENT handler (cf. ngx_http_static_handler).
fn static_content_handler(ctx: &PhaseCtx<'_>) -> PhaseOutcome {
    let sreq = static_request_of(ctx, ctx.req.line.version);
    let resp = match ctx.loc {
        Some(l) if l.alias.is_some() => {
            let alias = l.alias.as_ref().expect("已判 is_some");
            // 正则 location：$1..$9 捕获展开（对照 ngx_http_sub_
            // variables）；前缀 location：前缀剥离拼接
            let fs = if matches!(
                l.kind,
                LocationKind::Regex | LocationKind::RegexCaseInsensitive
            ) {
                crate::static_mod::expand_alias_captures(alias, l.regex.as_ref(), ctx.normalized)
            } else {
                crate::static_mod::map_alias_path(alias, ctx.normalized, l.prefix.len())
            };
            crate::static_mod::serve_path(&fs, ctx.normalized, &ctx.index, &sreq)
        }
        _ => crate::static_mod::serve_file(&ctx.root, &ctx.index, ctx.normalized, &sreq),
    };
    PhaseOutcome::Response(resp)
}

// ---------------------------------------------------------------------------
// concat（对照 ngx_http_concat_module.c）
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
        // unique 去重（对照 concat_unique：同路径仅合并一次）
        if ov.unique && seen.contains(&f.as_str()) {
            continue;
        }
        seen.push(f);
        // root 相对（对照 nginx root+file 字面拼接——前导 `/` 是
        // root 内路径而非文件系统绝对路径；Path::join 会替换整路径）
        let path = ctx.root.join(f.trim_start_matches('/'));
        let data = match std::fs::read(&path) {
            Ok(d) => d,
            Err(_) => {
                // 对照子请求失败 → 整体 404（error_page 后处理参与）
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
        // 间隔符（对照 delimiter：文件间插入——首文件前不插）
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
// 组装（对照 auto/modules 生成 ngx_modules[]）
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
        Arc::new(SubFilterModule), // filter 序先于 gzip（替换作用于未压缩体）
        Arc::new(GzipModule),
        Arc::new(TryFilesModule),
        Arc::new(ProxyModule),  // CONTENT 先于 static（兜底顺序契约）
        Arc::new(ConcatModule), // CONTENT 先于 static（concat 命中即合并交付）
        Arc::new(StaticModule),
    ]
}

/// The default registry instance (the assembly `HttpServer` uses by
/// default; mirrors nginx's global `ngx_modules[]` array).
pub fn default_registry() -> ModuleRegistry {
    ModuleRegistry::new(default_modules())
}

// ---------------------------------------------------------------------------
// 单元测试（过滤器/LOG 处理器的直测——构造 FilterCtx/LogCtx，不经网络）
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
            if_modified_since: None,
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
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
            resolver: None,
            resolver_timeout: None,
            max_ranges: None,
            next_upstream: None,
            next_upstream_tries: None,
            next_upstream_timeout: None,
        }
    }

    // ---- gzip_filter（缓冲响应直路径——流式回退在 http 层 postprocess）----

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

        // 可压缩 text/html（>= min_length 20）→ 压缩 + CE + Vary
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

        // 无 AE → 不压缩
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

        // 非 200 / HEAD / 已有 CE / 流式 file → 跳过
        for skip in [
            // (构造 resp 的闭包参数): status, method, 预置 CE, file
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
                });
            }
            rp.body = original.clone();
            let before = rp.body.len();
            gzip_filter(&c, &mut rp);
            assert_eq!(rp.body.len(), before, "skip 场景 ({:?})", skip);
        }
    }

    // ---- sub_filter_filter 守卫分支 ----

    #[test]
    fn sub_filter_guard_branches() {
        let http = base_http();
        let server = base_server();
        let subs = Some(vec![("foo".to_string(), "bar".to_string())]);
        let r = req(Method::Get, HttpVersion::HTTP_1_1, "/", &[]);

        // loc 级覆盖承载 subs（server 无覆盖）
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

        // types "*" 全类型匹配（application/json）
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

        // 空 body → 早退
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

        // from 长于 body → 跳过（不 panic）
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

        // once 未命中 → 不变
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

        // 流式文件物化失败（路径不存在）→ 恢复 file、body 不动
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
            sendfile: None,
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

        // 未配置 → None
        let ctx = LogCtx {
            req: &req(Method::Get, HttpVersion::HTTP_1_1, "/", &[]),
            resp: &resp,
            remote_addr: "1.2.3.4",
            now_secs: 1_704_067_200,
            http: &http,
        };
        assert!(log_handler(&ctx).is_none());

        // 配置后：1.1 全格式 + 0.9 无版本段 + sent_bytes 优先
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
}

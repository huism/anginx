//! Access-log module: `log_format`/`access_log` directives and the
//! LOG-phase line handler.
//!
//! cf. `ngx_http_log_module.c`.

use super::{CmdContext, CommandDef, HttpModule, LogCtx, ModuleRegistry, PhaseHandlers, ScopeMut};
use crate::config::{self, parse_access_log, ConfigError};
use ngx_conf::Directive;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AccessLogConfig;
    use crate::modules::testkit::{base_http, req};
    use crate::parse::HttpVersion;
    use crate::parse::Method;
    use std::path::PathBuf;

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
}

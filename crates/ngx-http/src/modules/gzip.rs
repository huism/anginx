//! Gzip body-filter module.
//!
//! cf. `ngx_http_gzip_module.c`.

use super::{
    CmdContext, CommandDef, FilterCtx, HttpModule, ModuleRegistry, PhaseHandlers, ScopeMut,
};
use crate::config::{self, ConfigError};
use crate::parse::Method;
use crate::response::HttpResponse;
use ngx_conf::Directive;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::testkit::{base_http, base_server, hdr, req};
    use crate::parse::HttpVersion;
    use crate::response::StreamedFile;
    use std::path::PathBuf;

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
}

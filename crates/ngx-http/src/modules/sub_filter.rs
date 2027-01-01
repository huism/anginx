//! Sub-filter string-replacement module.
//!
//! cf. `ngx_http_sub_filter_module.c`.

use super::{
    CmdContext, CommandDef, FilterCtx, HttpModule, ModuleRegistry, PhaseHandlers, ScopeMut,
};
use crate::config::{self, ConfigError};
use crate::parse::Method;
use crate::response::HttpResponse;
use ngx_conf::Directive;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SubFilterOverride;
    use crate::modules::testkit::{base_http, base_server, loc_base, req};
    use crate::parse::HttpVersion;
    use crate::response::StreamedFile;
    use std::path::PathBuf;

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
}

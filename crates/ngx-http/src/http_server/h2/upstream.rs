//! h2 upstream relays: the proxy/fastcgi read relays over h2
//! streams, their eligibility gates, framing init and completion
//! (cf. the v2 stream upstream paths).
use super::*;
use crate::chunked::ChunkDecoder;
use crate::fastcgi::{assemble_response, HeadOutcome};
use crate::http_server::fastcgi::FASTCGI_POOL_CAP;
use crate::http_server::upstream::ProxyParseOutcome;
use crate::http_server::{HttpServer, Task};
use crate::modules::FilterCtx;
use crate::parse::Method;
use crate::proxy::{self, BodyFraming};
use crate::response::HttpResponse;
use crate::uri::normalize;

impl HttpServer {
    // ---- h2 read-CQE handlers (backend split — the upstream machinery
    // diverges; the h2 wire transitions are shared) ----

    /// Proxy read CQE: incremental parsing (`proxy_parse`) → the
    /// single-read Complete fast path / the intercept gates →
    /// `h2_init_framing` → the streaming relay (`stream_advance` + the
    /// gated DATA emission). Mirrors the HTTP/1 proxy read semantics.
    pub(in crate::http_server) fn on_h2_read_proxy(&mut self, mut t: H2UpstreamStream, res: i32) {
        if res > 0 {
            let n = res as usize;
            // SAFETY: Read completed — the kernel no longer writes read_buf
            let data: &[u8] = unsafe { std::slice::from_raw_parts(t.read_buf.as_ptr(), n) };
            match &mut t.backend {
                H2Up::Proxy(sess) => sess.resp_buf.extend_from_slice(data),
                H2Up::Fastcgi(_) => return, // unreachable — dispatch split by backend
            }
            // incremental parsing (status line + header block — reusing the HTTP/1 path)
            let outcome = match &mut t.backend {
                H2Up::Proxy(sess) => Self::proxy_parse(sess, false),
                H2Up::Fastcgi(_) => unreachable!("dispatch split by backend"),
            };
            // response fully arrived (single-read fast path — small response): HEADERS +
            // DATA(END_STREAM) delivered at once (cf. the proxy_parse Complete
            // semantics: status already taken)
            if let ProxyParseOutcome::Complete(pc) = &outcome {
                if !t.hdr_sent {
                    // proxy_intercept_errors (cf. ngx_http_upstream_intercept_errors):
                    // the response is discarded and the stream takes
                    // the special-response path for the upstream
                    // status; a 401 intercept carries the upstream
                    // WWW-Authenticate values
                    if self.h2_intercept_hit(&t, pc.status) {
                        let wa: Vec<String> = pc
                            .headers
                            .iter()
                            .filter(|(n, _)| n.eq_ignore_ascii_case("www-authenticate"))
                            .map(|(_, v)| v.clone())
                            .collect();
                        self.h2_fail_wa(&mut t, pc.status, &wa);
                        self.h2_begin_client_write(t);
                        return;
                    }
                    use crate::h2::frame::{flags, write_frame, FrameType};
                    t.final_status = pc.status;
                    t.final_headers = pc.headers.clone();
                    let hdrs: Vec<(String, &[u8])> = t
                        .final_headers
                        .iter()
                        .filter(|(n, _)| {
                            !matches!(
                                n.to_lowercase().as_str(),
                                "connection"
                                    | "keep-alive"
                                    | "transfer-encoding"
                                    | "upgrade"
                                    | "proxy-connection"
                            )
                        })
                        .map(|(n, v)| (n.to_lowercase(), v.as_bytes()))
                        .collect();
                    let hdr_refs: Vec<(&[u8], &[u8])> =
                        hdrs.iter().map(|(n, v)| (n.as_bytes(), *v)).collect();
                    let block = crate::h2::hpack::encode(pc.status, &hdr_refs);
                    let end_stream = pc.body.is_empty();
                    write_frame(
                        FrameType::Headers,
                        if end_stream {
                            flags::END_HEADERS | flags::END_STREAM
                        } else {
                            flags::END_HEADERS
                        },
                        t.stream_id,
                        &block,
                        &mut t.out_pending,
                    );
                    t.hdr_sent = true;
                    let mut off = 0;
                    while off < pc.body.len() {
                        let cn = 16384.min(pc.body.len() - off);
                        let last = off + cn >= pc.body.len();
                        write_frame(
                            FrameType::Data,
                            if last { flags::END_STREAM } else { 0 },
                            t.stream_id,
                            &pc.body[off..off + cn],
                            &mut t.out_pending,
                        );
                        off += cn;
                    }
                    t.end_stream_sent = true;
                    self.h2_begin_client_write(t);
                    return;
                }
            }
            if matches!(outcome, ProxyParseOutcome::BadGateway) {
                self.h2_fail(&mut t, 502);
                self.h2_begin_client_write(t);
                return;
            }
            if matches!(&t.backend, H2Up::Proxy(s) if s.hdr_done && s.stream.is_none()) {
                // proxy_intercept_errors before the HEADERS go out
                // (cf. ngx_http_upstream_intercept_errors — the
                // intercept runs before the body is relayed)
                let status = match &t.backend {
                    H2Up::Proxy(s) => s.status.as_ref().map(|st| st.status),
                    H2Up::Fastcgi(_) => None,
                };
                if let Some(status) = status {
                    if self.h2_intercept_hit(&t, status) {
                        let wa: Vec<String> = match &t.backend {
                            H2Up::Proxy(s) => s
                                .headers
                                .iter()
                                .filter(|h| h.name.eq_ignore_ascii_case(b"www-authenticate"))
                                .map(|h| String::from_utf8_lossy(&h.value).into_owned())
                                .collect(),
                            H2Up::Fastcgi(_) => Vec::new(),
                        };
                        self.h2_fail_wa(&mut t, status, &wa);
                        self.h2_begin_client_write(t);
                        return;
                    }
                }
                self.h2_init_framing(&mut t);
                if matches!(&t.backend, H2Up::Proxy(s) if s.stream.is_none()) {
                    // no body: HEADERS(END_STREAM) written → finalize
                    self.h2_begin_client_write(t);
                    return;
                }
                // streaming start (cf. the HTTP/1 path): first
                // transfer batch, then the body region starts at
                // offset 0 — the advance drains the buffer, so a
                // stale `hdr_end` must not leak into later feeds
                let mut out: Vec<u8> = Vec::new();
                let adv = match &mut t.backend {
                    H2Up::Proxy(sess) => Self::stream_advance(sess, &mut out),
                    H2Up::Fastcgi(_) => unreachable!("dispatch split by backend"),
                };
                if adv.is_err() {
                    self.h2_fail(&mut t, 502);
                    self.h2_begin_client_write(t);
                    return;
                }
                match &mut t.backend {
                    H2Up::Proxy(sess) => {
                        sess.resp_buf.clear();
                        sess.hdr_end = 0;
                    }
                    H2Up::Fastcgi(_) => {}
                }
                let parked = self.h2_append_data_frames(&mut t, &out);
                if parked && t.out_pending.is_empty() {
                    // no credit at all: park directly — the wake
                    // resumes the emission
                    self.h2_park_window_wait(t);
                    return;
                }
                self.h2_begin_client_write(t);
                return;
            }
            if matches!(&t.backend, H2Up::Proxy(s) if s.stream.is_some()) {
                let mut out: Vec<u8> = Vec::new();
                let adv = match &mut t.backend {
                    H2Up::Proxy(sess) => Self::stream_advance(sess, &mut out),
                    H2Up::Fastcgi(_) => unreachable!("dispatch split by backend"),
                };
                if adv.is_err() {
                    // malformed upstream chunked: headers already sent → RST
                    self.h2_fail(&mut t, 502);
                    self.h2_begin_client_write(t);
                    return;
                }
                let parked = self.h2_append_data_frames(&mut t, &out);
                if parked && t.out_pending.is_empty() {
                    self.h2_park_window_wait(t);
                    return;
                }
                self.h2_begin_client_write(t);
                return;
            }
            // headers incomplete → keep reading
            let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
            self.register_h2_upstream_read(nc);
        } else if res == 0 {
            // EOF: UntilClose → wrap up (zero-length DATA END_STREAM);
            // otherwise → upstream premature close
            let uc = matches!(&t.backend, H2Up::Proxy(s) if s
                .stream
                .as_ref()
                .map(|st| matches!(st.framing, StreamFraming::UntilClose))
                .unwrap_or(false));
            if uc {
                match &mut t.backend {
                    H2Up::Proxy(s) => {
                        if let Some(st) = s.stream.as_mut() {
                            st.finishing = true;
                        }
                    }
                    H2Up::Fastcgi(_) => {}
                }
                self.h2_append_data_frames(&mut t, b"");
                self.h2_begin_client_write(t);
            } else {
                ngx_core::ngx_warn!("h2 proxy upstream premature close");
                self.h2_fail(&mut t, 502);
                self.h2_begin_client_write(t);
            }
        }
    }

    /// FastCGI read CQE (mirrors the HTTP/1 `on_fastcgi_read`
    /// semantics inside the h2 wire machinery — cf.
    /// docs/h2-fastcgi.md D3): the scanner feeds the relay; the
    /// streaming period advances + emits through the gated funnel, the
    /// buffered period accumulates to the completion (assemble + the
    /// filter chain + the gated emission). The END_REQUEST record is
    /// the terminal signal (the framing-completion safety valve lives
    /// in `fastcgi_stream_advance`).
    pub(in crate::http_server) fn on_h2_read_fastcgi(&mut self, mut t: H2UpstreamStream, res: i32) {
        if res > 0 {
            let n = res as usize;
            // SAFETY: Read completed — the kernel no longer writes read_buf
            let data: &[u8] = unsafe { std::slice::from_raw_parts(t.read_buf.as_ptr(), n) };
            // ---- streaming relay period ----
            if matches!(&t.backend, H2Up::Fastcgi(s) if s.stream.is_some()) {
                let feed_ok = match &mut t.backend {
                    H2Up::Fastcgi(s) => s.scanner.feed(data),
                    H2Up::Proxy(_) => false,
                };
                if !feed_ok {
                    // protocol violation mid-stream (headers already sent
                    // → the status cannot be rewritten → RST; cf. the
                    // HTTP/1 stream interruption's close)
                    ngx_core::ngx_warn!("fastcgi protocol error during stream");
                    self.h2_fail(&mut t, 502);
                    self.h2_begin_client_write(t);
                    return;
                }
                // END_REQUEST → the terminal signal (latched once)
                if matches!(&t.backend, H2Up::Fastcgi(s) if s.scanner.end_request.is_some()) {
                    match &mut t.backend {
                        H2Up::Fastcgi(s) => {
                            if let Some(st) = s.stream.as_mut() {
                                st.end_seen = true;
                            }
                        }
                        H2Up::Proxy(_) => {}
                    }
                }
                let mut out: Vec<u8> = Vec::new();
                let adv = match &mut t.backend {
                    H2Up::Fastcgi(s) => Self::fastcgi_stream_advance(s, &mut out),
                    H2Up::Proxy(_) => unreachable!("dispatch split by backend"),
                };
                match adv {
                    Err(()) => {
                        // malformed upstream chunked (headers already sent → RST)
                        ngx_core::ngx_warn!("fastcgi stream chunked malformed");
                        self.h2_fail(&mut t, 502);
                        self.h2_begin_client_write(t);
                        return;
                    }
                    Ok(terminal) => {
                        match &mut t.backend {
                            H2Up::Fastcgi(s) => {
                                if let Some(st) = s.stream.as_mut() {
                                    st.finishing = terminal;
                                }
                            }
                            H2Up::Proxy(_) => {}
                        }
                        let parked = self.h2_append_data_frames(&mut t, &out);
                        if parked && t.out_pending.is_empty() {
                            // no credit at all: park directly — the wake
                            // resumes the emission
                            self.h2_park_window_wait(t);
                            return;
                        }
                        self.h2_begin_client_write(t);
                        return;
                    }
                }
            }
            // ---- buffered accumulation period ----
            let feed_ok = match &mut t.backend {
                H2Up::Fastcgi(s) => s.scanner.feed(data),
                H2Up::Proxy(_) => false,
            };
            if !feed_ok {
                // protocol violation (cf. the vendor's unexpected-record /
                // invalid-header → NGX_HTTP_UPSTREAM_INVALID_HEADER;
                // nothing sent yet → the error-frame path)
                ngx_core::ngx_warn!("fastcgi protocol error");
                self.h2_fail(&mut t, 502);
                self.h2_begin_client_write(t);
                return;
            }
            if matches!(&t.backend, H2Up::Fastcgi(s) if s.scanner.finished()) {
                // clean completion (END_REQUEST seen): pool the fd first
                // (the clean-END_REQUEST gate — cf. the HTTP/1
                // finish ordering), then assemble + emit
                let (stdout, stderr) = match &mut t.backend {
                    H2Up::Fastcgi(s) => {
                        if let Some(key) = s.pool_key.take() {
                            let clean = s.scanner.end_request.is_some();
                            if clean
                                && s.fd >= 0
                                && self.fastcgi_pool_has_room(FASTCGI_POOL_CAP, &key)
                            {
                                self.fastcgi_pool.entry(key).or_default().push(s.fd);
                                s.fd = -1; // a pooled fd must not be closed by Drop
                            }
                        }
                        (
                            std::mem::take(&mut s.scanner.stdout),
                            std::mem::take(&mut s.scanner.stderr),
                        )
                    }
                    H2Up::Proxy(_) => unreachable!("dispatch split by backend"),
                };
                self.h2_fastcgi_complete(t, stdout, stderr);
                return;
            }
            // incremental head parse (the streaming eligibility gate): a
            // head completing mid-accumulation starts the relay when
            // eligible (the finished() check precedes it — the
            // whole-response-in-one-read buffers, cf. the HTTP/1 order)
            let method = t.req.line.method;
            let outcome = match &mut t.backend {
                H2Up::Fastcgi(s) => s.head.feed(&s.scanner.stdout, method),
                H2Up::Proxy(_) => unreachable!("dispatch split by backend"),
            };
            match outcome {
                HeadOutcome::BadGateway => {
                    // malformed head (cf. the vendor's invalid-header →
                    // NGX_HTTP_UPSTREAM_INVALID_HEADER; nothing sent yet
                    // → the error-frame path)
                    ngx_core::ngx_warn!("fastcgi invalid response head");
                    self.h2_fail(&mut t, 502);
                    self.h2_begin_client_write(t);
                    return;
                }
                HeadOutcome::Ready => {
                    if self.h2_fastcgi_stream_eligible(&t) {
                        self.h2_fastcgi_stream_start(t);
                        return;
                    }
                    // not eligible (gzip / no-body framing / 0.9) → buffered
                    // accumulation (the whole response rides to END_REQUEST)
                }
                HeadOutcome::NeedMore => {}
            }
            // keep reading
            let nc = self.slab.insert(Task::H2Stream(Box::new(t)));
            self.register_h2_upstream_read(nc);
            return;
        }
        if res == 0 {
            // EOF — the streaming period: END_REQUEST seen → drain the
            // remaining body + finalize; otherwise a premature close
            // (headers already sent → RST; cf. "upstream prematurely
            // closed FastCGI stdout")
            if matches!(&t.backend, H2Up::Fastcgi(s) if s.stream.is_some()) {
                let end_seen = matches!(&t.backend, H2Up::Fastcgi(s) if s
                    .stream
                    .as_ref()
                    .map(|st| st.end_seen)
                    .unwrap_or(false));
                if !end_seen {
                    ngx_core::ngx_warn!(
                        "fastcgi upstream closed without END_REQUEST during stream"
                    );
                    self.h2_fail(&mut t, 502);
                    self.h2_begin_client_write(t);
                    return;
                }
                let mut out: Vec<u8> = Vec::new();
                let adv = match &mut t.backend {
                    H2Up::Fastcgi(s) => Self::fastcgi_stream_advance(s, &mut out),
                    H2Up::Proxy(_) => unreachable!("dispatch split by backend"),
                };
                match adv {
                    Err(()) => {
                        ngx_core::ngx_warn!("fastcgi stream chunked malformed");
                        self.h2_fail(&mut t, 502);
                        self.h2_begin_client_write(t);
                        return;
                    }
                    Ok(_) => {
                        // at EOF with END_REQUEST seen the terminal
                        // decision is always true (the framing is
                        // satisfied or the body exhausted)
                        match &mut t.backend {
                            H2Up::Fastcgi(s) => {
                                if let Some(st) = s.stream.as_mut() {
                                    st.finishing = true;
                                }
                            }
                            H2Up::Proxy(_) => {}
                        }
                        let parked = self.h2_append_data_frames(&mut t, &out);
                        if parked && t.out_pending.is_empty() {
                            self.h2_park_window_wait(t);
                            return;
                        }
                        self.h2_begin_client_write(t);
                        return;
                    }
                }
            }
            // buffered period EOF: END_REQUEST seen → assemble whatever
            // the stream carried; otherwise a premature close (502)
            let finished = matches!(&t.backend, H2Up::Fastcgi(s) if s.scanner.finished());
            if finished {
                let (stdout, stderr) = match &mut t.backend {
                    H2Up::Fastcgi(s) => (
                        std::mem::take(&mut s.scanner.stdout),
                        std::mem::take(&mut s.scanner.stderr),
                    ),
                    H2Up::Proxy(_) => unreachable!("dispatch split by backend"),
                };
                self.h2_fastcgi_complete(t, stdout, stderr);
            } else {
                ngx_core::ngx_warn!("fastcgi upstream closed without END_REQUEST");
                self.h2_fail(&mut t, 502);
                self.h2_begin_client_write(t);
            }
        }
    }

    // ---- h2 fastcgi relay (the streaming/buffered transitions —
    // cf. docs/h2-fastcgi.md D3/D4) ----

    /// Streaming eligibility (mirrors [`HttpServer::fastcgi_stream_eligible`]
    /// over the stream-task context): the head parsed, the body framing
    /// carries bytes, and the responder version is not 0.9 (the h2
    /// request is never 0.9); neither gzip nor sub_filter applies (the
    /// relay bypasses the filter chain that compresses / replaces —
    /// cf. [`HttpServer::h2_fastcgi_gzip_applies`] and
    /// [`HttpServer::h2_fastcgi_sub_applies`]).
    pub(in crate::http_server) fn h2_fastcgi_stream_eligible(&self, t: &H2UpstreamStream) -> bool {
        let (framing_ok, not_09) = match &t.backend {
            H2Up::Fastcgi(s) => (
                match s.head.body_expect {
                    Some(BodyFraming::Length(n)) => n > 0,
                    Some(BodyFraming::Chunked) | Some(BodyFraming::UntilClose) => true,
                    _ => false,
                },
                !s.head.version.is_09(),
            ),
            H2Up::Proxy(_) => (false, false),
        };
        framing_ok && not_09 && !self.h2_fastcgi_gzip_applies(t) && !self.h2_fastcgi_sub_applies(t)
    }

    /// gzip applicability gate for the h2 streaming fast path (mirrors
    /// [`HttpServer::fastcgi_gzip_applies`]: the gzip filter
    /// header-filter guards — status set 200/403/404, GET method, no app
    /// Content-Encoding, content-type within gzip_types, client offers
    /// gzip). The method + accept-encoding come from the task's
    /// request; the server/loc resolve through the shared
    /// server_idx/listener_idx + the request's host/uri — the same
    /// resolution as [`HttpServer::h2_intercept_hit`]. Unknown lengths
    /// (chunked / UntilClose) assume eligible; the buffered path
    /// re-checks gzip_min_length against the actual body.
    pub(in crate::http_server) fn h2_fastcgi_gzip_applies(&self, t: &H2UpstreamStream) -> bool {
        let status_ok = match &t.backend {
            H2Up::Fastcgi(s) => s
                .head
                .status
                .map(|st| matches!(st, 200 | 403 | 404))
                .unwrap_or(false),
            H2Up::Proxy(_) => false,
        };
        if !status_ok {
            return false;
        }
        if t.req.line.method != Method::Get {
            return false;
        }
        if matches!(&t.backend, H2Up::Fastcgi(s) if s
            .head
            .headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case(b"content-encoding")))
        {
            return false;
        }
        let host = t
            .req
            .header("host")
            .map(|v| String::from_utf8_lossy(v).into_owned());
        let (server_idx, listener_idx) = {
            let sh = t.shared.lock().unwrap_or_else(|e| e.into_inner());
            (sh.server_idx, sh.listener_idx)
        };
        let server = self.config.find_server_in_group(
            self.listener_group(listener_idx),
            host.as_deref(),
            server_idx,
        );
        let loc = normalize(&t.req.line.uri, t.req.line.uri_flags)
            .ok()
            .map(|n| String::from_utf8_lossy(&n).into_owned())
            .as_deref()
            .and_then(|p| self.config.find_location(server, p));
        let gz = self.config.effective_gzip(server, loc);
        let ct = match &t.backend {
            H2Up::Fastcgi(s) => s
                .head
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case(b"content-type"))
                .and_then(|h| std::str::from_utf8(&h.value).ok()),
            H2Up::Proxy(_) => None,
        };
        let ae = t.req.header("accept-encoding");
        let body_len = match &t.backend {
            H2Up::Fastcgi(s) => match s.head.body_expect {
                Some(BodyFraming::Length(n)) => n,
                _ => usize::MAX,
            },
            H2Up::Proxy(_) => usize::MAX,
        };
        crate::gzip::should_compress(&gz, ct, body_len, ae)
    }

    /// sub_filter applicability gate for the h2 streaming fast path
    /// (mirrors [`HttpServer::h2_fastcgi_gzip_applies`]'s resolution, but
    /// against the replacement module's activation guards: GET method +
    /// content-type within sub_filter_types — default text/html, the
    /// media-type segment participating). The streaming relay bypasses
    /// the response-filter chain that performs the replacement, so an
    /// active sub_filter takes the buffered path instead — there the
    /// replacement applies to the whole body (cf. docs/ISSUES.md).
    pub(in crate::http_server) fn h2_fastcgi_sub_applies(&self, t: &H2UpstreamStream) -> bool {
        if t.req.line.method != Method::Get {
            return false;
        }
        let host = t
            .req
            .header("host")
            .map(|v| String::from_utf8_lossy(v).into_owned());
        let (server_idx, listener_idx) = {
            let sh = t.shared.lock().unwrap_or_else(|e| e.into_inner());
            (sh.server_idx, sh.listener_idx)
        };
        let server = self.config.find_server_in_group(
            self.listener_group(listener_idx),
            host.as_deref(),
            server_idx,
        );
        let loc = normalize(&t.req.line.uri, t.req.line.uri_flags)
            .ok()
            .map(|n| String::from_utf8_lossy(&n).into_owned())
            .as_deref()
            .and_then(|p| self.config.find_location(server, p));
        let sf = self.config.effective_sub_filter(server, loc);
        if sf.subs.is_empty() {
            return false;
        }
        let ct_val = match &t.backend {
            H2Up::Fastcgi(s) => s
                .head
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case(b"content-type"))
                .and_then(|h| std::str::from_utf8(&h.value).ok()),
            H2Up::Proxy(_) => None,
        };
        match ct_val {
            Some(v) => {
                let main = v.split(';').next().unwrap_or("").trim().to_lowercase();
                sf.types
                    .iter()
                    .any(|ty| ty == "*" || ty.eq_ignore_ascii_case(&main))
            }
            None => false,
        }
    }

    /// Streaming relay start (mirrors the HTTP/1 `fastcgi_stream_start`
    /// inside the h2 wire machinery): the first transfer batch is
    /// advanced **before** the HEADERS are queued — a malformed chunked
    /// stream at the first batch fails with nothing sent (the error-frame
    /// path, cf. the HTTP/1 path's 502). The HEADERS carry the h2 wire
    /// rules (docs/h2-fastcgi.md D4): the shared response filter + the
    /// connection-specific five removed, names lowercased; the streaming
    /// state latches the first batch's terminal decision (the
    /// framing-completion safety valve — a lagging END_REQUEST cannot be
    /// waited for without risking a client hang).
    pub(in crate::http_server) fn h2_fastcgi_stream_start(&mut self, mut t: H2UpstreamStream) {
        use crate::h2::frame::{flags, write_frame, FrameType};
        // the head product (status / version / framing / filtered headers)
        let (status, version, framing, headers) = match &t.backend {
            H2Up::Fastcgi(s) => {
                let status = s.head.status.expect("头部解析完成");
                let framing = match s.head.body_expect {
                    Some(BodyFraming::Length(n)) => StreamFraming::Length { total: n },
                    Some(BodyFraming::Chunked) => StreamFraming::Chunked(ChunkDecoder::new()),
                    Some(BodyFraming::UntilClose) => StreamFraming::UntilClose,
                    _ => unreachable!("eligibility 已检"),
                };
                (
                    status,
                    s.head.version,
                    framing,
                    proxy::filter_response_headers(&s.head.headers),
                )
            }
            H2Up::Proxy(_) => unreachable!("dispatch split by backend"),
        };
        t.final_status = status;
        t.final_headers = headers.clone();
        // the streaming state is set FIRST (the advance reads it — the
        // HTTP/1 `fastcgi_stream_start` ordering), then the first
        // transfer batch: the HEADERS are queued after the batch, so a
        // malformed chunked stream at the first batch fails with nothing
        // sent yet (the error-frame path, cf. the HTTP/1 path's 502)
        match &mut t.backend {
            H2Up::Fastcgi(s) => {
                s.stream = Some(FastcgiStreamState {
                    framing,
                    sent: 0,
                    finishing: false,
                    end_seen: false,
                    version,
                    status,
                    headers,
                    keep_alive: false,
                });
            }
            H2Up::Proxy(_) => {}
        }
        let mut out: Vec<u8> = Vec::new();
        let adv = match &mut t.backend {
            H2Up::Fastcgi(s) => Self::fastcgi_stream_advance(s, &mut out),
            H2Up::Proxy(_) => unreachable!("dispatch split by backend"),
        };
        let terminal = match adv {
            Ok(term) => term,
            Err(()) => {
                ngx_core::ngx_warn!("fastcgi stream chunked malformed");
                self.h2_fail(&mut t, 502);
                self.h2_begin_client_write(t);
                return;
            }
        };
        // h2 wire rules (docs/h2-fastcgi.md D4): the connection-specific
        // five removed, names lowercased; the framing header rides as the
        // app/filter left it (TE hidden; CL equal to the Length total by
        // construction)
        let hdrs: Vec<(String, &[u8])> = t
            .final_headers
            .iter()
            .filter(|(n, _)| {
                !matches!(
                    n.to_lowercase().as_str(),
                    "connection"
                        | "keep-alive"
                        | "transfer-encoding"
                        | "upgrade"
                        | "proxy-connection"
                )
            })
            .map(|(n, v)| (n.to_lowercase(), v.as_bytes()))
            .collect();
        let hdr_refs: Vec<(&[u8], &[u8])> = hdrs.iter().map(|(n, v)| (n.as_bytes(), *v)).collect();
        let block = crate::h2::hpack::encode(status, &hdr_refs);
        write_frame(
            FrameType::Headers,
            flags::END_HEADERS,
            t.stream_id,
            &block,
            &mut t.out_pending,
        );
        t.hdr_sent = true;
        // the terminal latch (the framing-completion safety valve — a
        // lagging END_REQUEST cannot be waited for without risking a
        // client hang); the body region starts at offset 0 during
        // streaming (the advance drained the buffer — a stale `hdr_end`
        // must not leak into later feeds)
        match &mut t.backend {
            H2Up::Fastcgi(s) => {
                if let Some(st) = s.stream.as_mut() {
                    st.finishing = terminal;
                }
                s.scanner.stdout.clear();
                s.head.hdr_end = 0;
            }
            H2Up::Proxy(_) => {}
        }
        // gated emission — the HEADERS are already queued, so the write
        // path proceeds; the ClientWrite arm's park check handles the
        // held bytes when the window ran out mid-batch
        self.h2_append_data_frames(&mut t, &out);
        self.h2_begin_client_write(t);
    }

    /// Buffered completion (the ineligible / whole-arrival path — mirrors
    /// the HTTP/1 `finish_fastcgi` inside the h2 wire machinery): assemble
    /// the response from the STDOUT stream, run the response-filter chain
    /// (gzip applies — the filtered set may adjust Content-Encoding /
    /// Content-Length), then emit through the same gated funnel: HEADERS
    /// (+ END_STREAM for an empty body) + the body as window-gated DATA
    /// via a synthetic Length streaming state (END_STREAM rides the last
    /// chunk; the park/resume mechanism carries an over-window body).
    pub(in crate::http_server) fn h2_fastcgi_complete(
        &mut self,
        mut t: H2UpstreamStream,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    ) {
        use crate::h2::frame::{flags, write_frame, FrameType};
        // responder stderr logging (cf. the HTTP/1 finalize's scrub)
        if !stderr.is_empty() {
            let text = String::from_utf8_lossy(&stderr);
            let trimmed = text.trim_end_matches(['\r', '\n', '.', ' ']);
            ngx_core::ngx_warn!("FastCGI sent in stderr: \"{}\"", trimmed);
        }
        let r = match assemble_response(&stdout) {
            Ok(r) => r,
            Err(e) => {
                // cf. the vendor's premature-closure / invalid-header errors
                // (nothing sent yet → the error-frame path)
                ngx_core::ngx_warn!("fastcgi response assembly failed: {:?}", e);
                self.h2_fail(&mut t, 502);
                self.h2_begin_client_write(t);
                return;
            }
        };
        // response filter chain (cf. ngx_http_output_filter — the
        // responder body rides the same chain as internal responses:
        // gzip applies to e.g. text/html PHP output); the server/loc
        // resolve through the shared indices + the request's host/uri
        // (cf. h2_intercept_hit)
        let mut resp = HttpResponse::new(r.version, r.status);
        resp.headers = r.headers;
        resp.body = r.body;
        let version = r.version;
        let host = t
            .req
            .header("host")
            .map(|v| String::from_utf8_lossy(v).into_owned());
        let (server_idx, listener_idx) = {
            let sh = t.shared.lock().unwrap_or_else(|e| e.into_inner());
            (sh.server_idx, sh.listener_idx)
        };
        let server = self.config.find_server_in_group(
            self.listener_group(listener_idx),
            host.as_deref(),
            server_idx,
        );
        let loc = normalize(&t.req.line.uri, t.req.line.uri_flags)
            .ok()
            .map(|n| String::from_utf8_lossy(&n).into_owned())
            .as_deref()
            .and_then(|p| self.config.find_location(server, p));
        let fctx = FilterCtx {
            req: &t.req,
            http: &self.config,
            server,
            loc,
        };
        self.registry.run_filters(&fctx, &mut resp);
        t.final_status = resp.status;
        t.final_headers = resp.headers.clone();
        // h2 wire rules (docs/h2-fastcgi.md D4): the connection-specific
        // five removed, names lowercased (the filter chain may have
        // adjusted the framing headers — gzip clears CL on compression)
        let hdrs: Vec<(String, &[u8])> = resp
            .headers
            .iter()
            .filter(|(n, _)| {
                !matches!(
                    n.to_lowercase().as_str(),
                    "connection"
                        | "keep-alive"
                        | "transfer-encoding"
                        | "upgrade"
                        | "proxy-connection"
                )
            })
            .map(|(n, v)| (n.to_lowercase(), v.as_bytes()))
            .collect();
        let hdr_refs: Vec<(&[u8], &[u8])> = hdrs.iter().map(|(n, v)| (n.as_bytes(), *v)).collect();
        let block = crate::h2::hpack::encode(resp.status, &hdr_refs);
        let body = std::mem::take(&mut resp.body);
        if body.is_empty() {
            // no body: HEADERS(END_STREAM) → finalize after the write
            write_frame(
                FrameType::Headers,
                flags::END_HEADERS | flags::END_STREAM,
                t.stream_id,
                &block,
                &mut t.out_pending,
            );
            t.hdr_sent = true;
            t.end_stream_sent = true;
            self.h2_begin_client_write(t);
            return;
        }
        write_frame(
            FrameType::Headers,
            flags::END_HEADERS,
            t.stream_id,
            &block,
            &mut t.out_pending,
        );
        t.hdr_sent = true;
        // synthetic streaming state: the assembled body is complete —
        // the Length framing over its exact length, `sent` latched,
        // `finishing` set (the gated emission rides END_STREAM on the
        // last chunk; the finalization decision fires after the write).
        // The header list stays empty (the h2 LOG reads `final_headers`;
        // the streaming state's list serves the HTTP/1 log shape only).
        match &mut t.backend {
            H2Up::Fastcgi(s) => {
                s.stream = Some(FastcgiStreamState {
                    framing: StreamFraming::Length { total: body.len() },
                    sent: body.len(),
                    finishing: true,
                    end_seen: true,
                    version,
                    status: resp.status,
                    headers: Vec::new(),
                    keep_alive: false,
                });
            }
            H2Up::Proxy(_) => {}
        }
        self.h2_append_data_frames(&mut t, &body);
        self.h2_begin_client_write(t);
    }
}

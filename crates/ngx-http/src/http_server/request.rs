//! Request validation, the phase/log-phase runners, error pages and
//! the access-log line pipeline (cf. ngx_http_process_request_* in
//! ngx_http_request.c, ngx_http_special_response.c and
//! ngx_http_log_module.c).
use super::util::ci_contains;
use super::*;
use crate::config::{ErrorPageConfig, LocationKind, ServerConfig};
use crate::modules::{LogCtx, Phase, PhaseCtx, PhaseOutcome};
use crate::parse::{
    HeaderError, HttpVersion, Method, ParseError, ParsedRequest, RequestError, UriFlags,
};
use crate::response::{error_page, HttpResponse};
use crate::static_mod;
use crate::uri::normalize;
use std::time::{SystemTime, UNIX_EPOCH};

/// access log buffer threshold (mirrors ngx_http_log_module's default
/// buffer 4k/64k starting at 4k semantics).
pub(super) const LOG_BUFFER_CAP: usize = 4096;

/// Content-Length numeric extraction (called after validate passes:
/// numeric format is guaranteed).
pub(super) fn content_length_of(req: &ParsedRequest) -> Option<u64> {
    req.header("content-length")
        .and_then(|cl| std::str::from_utf8(cl).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// keepalive decision (mirrors nginx: an explicit Connection header
/// value wins; otherwise 1.1 defaults to keep-alive, 1.0/0.9 to
/// close). The token scan is zero-allocation ASCII case-insensitive
/// (equivalent to the lowercase-then-contains check for header tokens).
pub(super) fn decide_keep_alive(req: &ParsedRequest) -> bool {
    let version = req.line.version;
    if version.is_09() {
        return false;
    }
    if let Some(v) = req.header("connection") {
        if ci_contains(v, b"close") {
            return false;
        }
        if ci_contains(v, b"keep-alive") {
            return true;
        }
    }
    version.major == 1 && version.minor >= 1
}

impl HttpServer {
    // ---- access log (cf. the ngx_http_log_module buffered write semantics) ----

    /// Write when the buffer is full (mirrors ngx_http_log_module's
    /// buffer/flush).
    pub(super) fn log_line_to_buf(&mut self, line: &str) {
        if self.log_file.is_none() {
            return;
        }
        self.log_buf.extend_from_slice(line.as_bytes());
        self.log_buf.push(b'\n');
        if self.log_buf.len() >= LOG_BUFFER_CAP {
            self.flush_log();
        }
    }

    pub(super) fn flush_log(&mut self) {
        if self.log_buf.is_empty() {
            return;
        }
        if let Some(f) = &mut self.log_file {
            use std::io::Write;
            if let Err(e) = f.write_all(&self.log_buf).and_then(|_| f.flush()) {
                ngx_core::ngx_warn!("access_log write failed: {}", e);
            }
        }
        self.log_buf.clear();
    }

    /// Reopen logs (USR1; mirrors ngx_reopen_files + the worker's
    /// NGX_REOPEN handling: the access log is close+open by path — in
    /// rotation scenarios the old content stays in the renamed file;
    /// the error log reopens via ngx_core::log::reopen using the path
    /// saved at init).
    pub(super) fn reopen_logs(&mut self) {
        self.flush_log();
        if let Some(cfg) = &self.config.access_log {
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&cfg.path)
            {
                Ok(f) => {
                    self.log_file = Some(f);
                }
                Err(e) => {
                    ngx_core::ngx_warn!("access_log reopen failed: {} (disabled)", e);
                    self.log_file = None;
                }
            }
        }
        if let Err(e) = ngx_core::log::reopen() {
            ngx_core::ngx_warn!("error_log reopen failed: {}", e);
        }
        ngx_core::ngx_notice!("logs reopened");
    }

    /// Phase-engine advance (mirrors ngx_http_core_run_phases):
    /// PreAccess → Access → Content in order; the first non-Next
    /// result terminates (mirrors NGX_DECLINED being the only
    /// continue-to-next-phase signal); all Next → Next (no content
    /// module matched — a consequence of registry add/remove).
    pub(super) fn run_phases(&self, ctx: &PhaseCtx<'_>) -> PhaseOutcome {
        for phase in [Phase::PreAccess, Phase::Access, Phase::Content] {
            let outcome = self.registry.run_phase(phase, ctx);
            if !matches!(outcome, PhaseOutcome::Next) {
                return outcome;
            }
        }
        PhaseOutcome::Next
    }

    /// LOG phase execution (mirrors the NGX_HTTP_LOG_PHASE handler
    /// chain; shared by the finalize/validation-failure/immediate-h2
    /// recording paths).
    pub(super) fn run_log_phase(
        &self,
        conn: &HttpConn,
        req: &ParsedRequest,
        resp: &HttpResponse,
    ) -> Option<String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let lctx = LogCtx {
            req,
            resp,
            // the per-connection formatted address (no per-request copy)
            remote_addr: &conn.peer_str,
            now_secs: now,
            http: &self.config,
        };
        self.registry.run_log(&lctx)
    }

    /// Semantic validation (mirrors the process_request_headers
    /// check chain; called once the location config is ready —
    /// mirroring nginx's timing of matching location as soon as the
    /// request line completes). Failure → Err(error response);
    /// CL>0 valid → Ok (enter the body phase).
    ///
    /// Validation order mirrors nginx: Host/TE/CL are decided during
    /// header processing, method support during handler dispatch
    /// (static NGX_DECLINED → 405) — semantic error codes precede
    /// 405.
    // the Err variant is a large structure (HttpResponse carries streaming-source fields —
    // error responses are small fixed pages; the size threshold does not apply)
    #[allow(clippy::result_large_err)]
    pub(super) fn validate_request(
        &self,
        req: &ParsedRequest,
        server: &ServerConfig,
        loc: Option<&crate::config::LocationConfig>,
    ) -> Result<(), HttpResponse> {
        let version = req.line.version;
        let v11 = version.major == 1 && version.minor >= 1;
        let err = |status| error_page(version, status, false);

        // 1. Host validation (cf. process_request_header: 1.1 missing Host → 400;
        //    duplicate Host → 400)
        if req.has_duplicate("host") {
            return Err(err(400));
        }
        let host = req.header("host");
        if v11 && host.is_none() {
            return Err(err(400));
        }
        let _ = host;

        // 2. Transfer-Encoding (cf. the TE branch)
        if let Some(te) = req.header("transfer-encoding") {
            if !v11 {
                return Err(err(400));
            }
            let te_lower = String::from_utf8_lossy(te).to_lowercase();
            if te_lower.trim() != "chunked" {
                return Err(err(501));
            }
            if req.header("content-length").is_some() {
                // CL+TE coexisting → 400 (cf. the rejection branch for TE+CL together)
                return Err(err(400));
            }
            // TE: chunked → pass (the body phase receives in chunked mode — cf.
            // the ngx_http_read_client_request_body chunked branch)
        }

        // 3. Content-Length (cf. the CL branch + client_max_body_size)
        if let Some(cl) = req.header("content-length") {
            if req.has_duplicate("content-length") {
                return Err(err(400));
            }
            match std::str::from_utf8(cl)
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
            {
                None => return Err(err(400)),
                Some(0) => {}
                Some(n) => {
                    // cf. clcf->client_max_body_size (simplification: server/
                    // location level effective; the location level via the loc parameter)
                    let max = server
                        .effective_client_max_body_size(loc, self.config.client_max_body_size);
                    if n > max {
                        // cf. NGX_HTTP_REQUEST_ENTITY_TOO_LARGE → 413
                        // (force-close set)
                        return Err(err(413));
                    }
                    // n > 0: body phase (handled by the on_read caller)
                }
            }
        }

        // 4. method support (module capability aggregation query — cf. the handler dispatch-phase
        // semantics: the proxy module accepts any method for that location (proxy_pass hit);
        //    otherwise static handles only GET/HEAD, the rest NGX_DECLINED → core
        //    layer 405; decided only after semantic validation)
        if !self.registry.accepts_any_method_for(server, loc)
            && req.line.method != Method::Get
            && req.line.method != Method::Head
        {
            return Err(err(405));
        }

        Ok(())
    }

    /// error_page handling (mirrors ngx_http_send_error_page):
    /// - `/uri` target: internal error page (forced GET semantics,
    ///   location re-matched, status = overwrite or the original
    ///   error code — mirroring err_status always overriding)
    /// - `http(s)://` target: external redirect (a 3xx overwrite is
    ///   used, otherwise 302)
    /// - `@name` (named location): internal redirect (static serving
    ///   per the named location's root/index); falls back to the
    ///   built-in page when the original URI is unknown or the
    ///   named location is missing
    pub(super) fn apply_error_page(
        &self,
        err_pages: &[ErrorPageConfig],
        resp: HttpResponse,
        version: HttpVersion,
        server: &ServerConfig,
        orig_uri: Option<&str>,
    ) -> HttpResponse {
        let ep = match err_pages.iter().find(|e| e.codes.contains(&resp.status)) {
            Some(e) => e,
            None => return resp,
        };
        let final_status = ep.overwrite.unwrap_or(resp.status);

        if let Some(name) = ep.target.strip_prefix('@') {
            // named location (cf. ngx_http_named_location: keep the original
            // URI and switch to loc_conf static serving). Deviation: no uri_changes loop protection
            let nloc = server
                .locations
                .iter()
                .find(|l| matches!(l.kind, LocationKind::Named) && l.prefix == name);
            let (Some(orig), Some(l)) = (orig_uri, nloc) else {
                // original URI unknown (parse-error path) or named location missing →
                // built-in page (cf. "could not find named location" → 500;
                // falling back to the built-in page here — cf. the recursion-protection semantics)
                return error_page(version, final_status, resp.keep_alive);
            };
            let root = server.effective_root(Some(l));
            let index = server.effective_index(Some(l));
            let sreq = static_mod::StaticRequest {
                method: Method::Get,
                version,
                keep_alive: resp.keep_alive,
                etag_enabled: false,
                autoindex: server.effective_autoindex(Some(l)),
                ims_mode: crate::config::ImsMode::Exact,
                max_ranges: crate::config::DEFAULT_MAX_RANGES,
                args: None,
                range: None,
                if_modified_since: None,
                if_none_match: None,
                if_match: None,
                if_unmodified_since: None,
            };
            let served = static_mod::serve_file(root, index, orig.as_bytes(), &sreq);
            if served.status == 200 {
                let mut r = served;
                r.status = final_status;
                r.keep_alive = resp.keep_alive;
                return r;
            }
            // target itself errors → built-in page (recursion protection)
            return error_page(version, final_status, resp.keep_alive);
        }

        if ep.target.starts_with('/') {
            // internal error-page target (may carry ?args — cf. split_args)
            let path_part = ep.target.split('?').next().unwrap_or(&ep.target);
            let flags = UriFlags {
                complex: path_part.contains('.') || path_part.contains('#'),
                quoted: path_part.contains('%'),
                plus: path_part.contains('+'),
            };
            let normalized = match normalize(path_part.as_bytes(), flags) {
                Ok(n) => n,
                Err(_) => return error_page(version, final_status, resp.keep_alive),
            };
            let path_str = String::from_utf8_lossy(&normalized).into_owned();
            // internal redirect re-matches location (cf. ngx_http_internal_redirect)
            let tloc = self.config.find_location(server, &path_str);
            let root = server.effective_root(tloc);
            let index = server.effective_index(tloc);
            let sreq = static_mod::StaticRequest {
                // cf.: error pages force GET (HEAD handled uniformly outside)
                method: Method::Get,
                version,
                keep_alive: resp.keep_alive,
                // simplification: error pages carry no conditional-request/Range semantics
                etag_enabled: false,
                autoindex: server.effective_autoindex(tloc),
                ims_mode: crate::config::ImsMode::Exact,
                max_ranges: crate::config::DEFAULT_MAX_RANGES,
                args: None,
                range: None,
                if_modified_since: None,
                if_none_match: None,
                if_match: None,
                if_unmodified_since: None,
            };
            let served = static_mod::serve(root, index, &normalized, &sreq);
            if served.status == 200 {
                let mut r = served;
                // cf. ngx_http_send_header: err_status always overrides the handler status
                r.status = final_status;
                r.keep_alive = resp.keep_alive;
                return r;
            }
            // target itself errors → built-in page (recursion protection, cf. the error_page=1 flag)
            return error_page(version, final_status, resp.keep_alive);
        }

        if ep.target.starts_with("http://") || ep.target.starts_with("https://") {
            // external redirect (cf. the send_error_page Location branch)
            let redir = match ep.overwrite {
                Some(c) if (300..400).contains(&c) => c,
                _ => 302,
            };
            let mut r = HttpResponse::new(version, redir);
            r.headers.push(("Location".into(), ep.target.clone()));
            r.keep_alive = resp.keep_alive;
            return r;
        }

        // other forms (non-/uri, external redirect, @name): unsupported → built-in page
        ngx_core::ngx_debug!("error_page target '{}' unsupported", ep.target);
        error_page(version, final_status, resp.keep_alive)
    }

    /// Parse error → status code mapping (per the research doc
    /// section 3; on parse failure the request version is unknown →
    /// presented as 1.1).
    pub(super) fn parse_error_response(&self, e: &RequestError) -> HttpResponse {
        let status = match e {
            RequestError::Line(ParseError::InvalidMethod)
            | RequestError::Line(ParseError::InvalidRequest) => 400,
            RequestError::Line(ParseError::InvalidVersion) => 505,
            RequestError::Line(ParseError::TooLongLine) => 414,
            RequestError::Header(HeaderError::InvalidHeader)
            | RequestError::Header(HeaderError::TooLongLine) => 400,
        };
        // force-close status set (cf. research: 400/408/413/414/500/501/505
        // uniformly Connection: close)
        error_page(HttpVersion::HTTP_1_1, status, false)
    }
}

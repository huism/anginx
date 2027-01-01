//! Heartbeat-driven deadline table and timeout handlers (cf. the
//! ngx_add_timer/ngx_del_timer semantics of the keepalive idle timer
//! and the upstream phase timers — the former per-request one-shot
//! Timeout SQEs were replaced by this table, scanned once per
//! heartbeat).
use super::*;
use crate::parse::HttpVersion;
use crate::response::error_page;
use ngx_core::slab::Cookie;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Deadline kind tracked by the heartbeat scan (replaces the former
/// per-request one-shot Timeout SQEs: each arm used to push a kernel
/// timer object that stayed pending until its window elapsed even
/// when the operation completed early — under sustained load the
/// pending count grew with request rate × timeout window. The
/// heartbeat-driven table below keeps at most one entry per live
/// task, purged on task removal — cf. the ngx_add_timer/ngx_del_timer
/// semantics of ngx_http_keepalive's idle timer and the proxy phase
/// timers).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum DeadlineKind {
    /// keepalive idle wait (mirrors ngx_http_keepalive's ngx_add_timer)
    KaIdle,
    /// request-line/header wait (mirrors the client_header_timeout
    /// ngx_add_timer arms: connection setup → first request, the TLS
    /// handshake wait, and the h2 preface/first-HEADERS wait)
    ClientHeader,
    /// upstream connect phase (proxy_connect_timeout)
    ProxyConnect,
    /// upstream request-send phase (proxy_send_timeout)
    ProxySend,
    /// upstream response-read phase (proxy_read_timeout)
    ProxyRead,
    /// fastcgi responder connect phase (fastcgi_connect_timeout)
    FastcgiConnect,
    /// fastcgi responder request-send phase (fastcgi_send_timeout)
    FastcgiSend,
    /// fastcgi responder response-read phase (fastcgi_read_timeout)
    FastcgiRead,
    /// h2 stream upstream connect phase
    H2Connect,
    /// h2 stream upstream send phase
    H2Send,
    /// h2 stream upstream read phase
    H2Read,
}

/// One tracked deadline: expiry instant + the kind validated at fire
/// time against the live task state.
#[derive(Clone, Copy)]
pub(super) struct DeadlineEntry {
    pub(super) deadline: Instant,
    pub(super) kind: DeadlineKind,
}

/// Heartbeat-driven deadline table (see [`DeadlineKind`]). At most one
/// entry per cookie: every arm point re-arms right after a fresh slab
/// insert (the cookie changes on each phase transition), so a re-arm
/// simply replaces the entry. Expiry is scanned once per heartbeat —
/// dispatch latency ≤ the heartbeat period (a documented deviation in
/// the same class as the DNS-polling and stop-signal paths).
#[derive(Default)]
pub(super) struct DeadlineTable {
    pub(super) entries: std::collections::HashMap<Cookie, DeadlineEntry>,
}

impl DeadlineTable {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Arm (or re-arm) the deadline for `cookie` — cf. ngx_add_timer:
    /// called at every operation registration; a previous entry for
    /// the same cookie is replaced.
    pub(super) fn arm(&mut self, cookie: Cookie, d: Duration, kind: DeadlineKind) {
        self.entries.insert(
            cookie,
            DeadlineEntry {
                deadline: Instant::now() + d,
                kind,
            },
        );
    }

    /// Drop the entry of a task leaving the slab — cf. ngx_del_timer
    /// at task teardown (a removed task's deadline can never fire
    /// meaningfully again).
    pub(super) fn purge(&mut self, cookie: Cookie) {
        self.entries.remove(&cookie);
    }

    /// Remove and return all entries expired at `now`.
    pub(super) fn take_expired(&mut self, now: Instant) -> Vec<(Cookie, DeadlineKind)> {
        let expired: Vec<(Cookie, DeadlineKind)> = self
            .entries
            .iter()
            .filter(|(_, e)| e.deadline <= now)
            .map(|(&c, e)| (c, e.kind))
            .collect();
        for &(c, _) in &expired {
            self.entries.remove(&c);
        }
        expired
    }

    /// Drop every entry whose cookie is no longer live (bulk-removal
    /// path — cf. close_idle_connections' remove_if, which does not go
    /// through the per-task purge).
    pub(super) fn sweep_dead(&mut self, live: impl Fn(Cookie) -> bool) {
        self.entries.retain(|&c, _| live(c));
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl HttpServer {
    // ---- heartbeat-driven deadline machinery (replaces the former
    // per-request one-shot Timeout SQEs — cf. the DeadlineKind comment) ----

    /// Arm a deadline for the task at `cookie` (mirrors ngx_add_timer:
    /// re-armed at every operation registration; the previous entry —
    /// if any — is replaced).
    pub(super) fn arm_deadline(&mut self, cookie: Cookie, d: Duration, kind: DeadlineKind) {
        self.deadlines.arm(cookie, d, kind);
    }

    /// Heartbeat deadline scan (mirrors the ngx timer-wheel expiry
    /// pass — heartbeat-driven simplification: dispatch latency ≤ the
    /// heartbeat period, the same deviation class as the DNS-polling
    /// and stop-signal paths). Expired entries are validated against
    /// the live task and dispatched as ETIME into the existing timeout
    /// handlers (the 504/retry branches unchanged).
    pub(super) fn check_timeouts(&mut self) {
        if self.deadlines.is_empty() {
            return;
        }
        let expired = self.deadlines.take_expired(Instant::now());
        for (cookie, kind) in expired {
            self.fire_deadline(cookie, kind);
        }
    }

    /// Dispatch one expired deadline. Validation: the cookie must
    /// still resolve to a task whose state matches the armed kind —
    /// stale entries (task gone / phase moved on) drop silently, the
    /// counterpart of the old scheme's generation invalidation.
    pub(super) fn fire_deadline(&mut self, cookie: Cookie, kind: DeadlineKind) {
        let valid = match self.slab.get(cookie) {
            Some(t) => match kind {
                DeadlineKind::KaIdle => {
                    matches!(&*t, Task::Conn(c) if c.ka_idle)
                }
                DeadlineKind::ClientHeader => {
                    matches!(&*t, Task::Conn(c) if c.ch_deadline.is_some() && !c.ka_idle)
                }
                DeadlineKind::ProxyConnect => {
                    matches!(&*t, Task::Conn(c) if c.state == ConnState::ProxyConnecting)
                }
                DeadlineKind::ProxySend => {
                    matches!(&*t, Task::Conn(c) if c.state == ConnState::ProxySending)
                }
                DeadlineKind::ProxyRead => {
                    matches!(&*t, Task::Conn(c) if c.state == ConnState::ProxyReceiving)
                }
                DeadlineKind::FastcgiConnect => {
                    matches!(&*t, Task::Conn(c) if c.state == ConnState::FastcgiConnecting)
                }
                DeadlineKind::FastcgiSend => {
                    matches!(&*t, Task::Conn(c) if c.state == ConnState::FastcgiSending)
                }
                DeadlineKind::FastcgiRead => {
                    matches!(&*t, Task::Conn(c) if c.state == ConnState::FastcgiReading)
                }
                DeadlineKind::H2Connect => {
                    matches!(&*t, Task::H2Stream(b) if b.op == H2Op::Connect)
                }
                DeadlineKind::H2Send => {
                    matches!(&*t, Task::H2Stream(b) if b.op == H2Op::UpstreamWrite)
                }
                DeadlineKind::H2Read => {
                    matches!(&*t, Task::H2Stream(b) if b.op == H2Op::UpstreamRead)
                }
            },
            None => false,
        };
        if !valid {
            return;
        }
        // drop the slab Arc before the handler re-borrows self mutably
        match kind {
            DeadlineKind::KaIdle => self.on_keepalive_timeout(-libc::ETIME, cookie),
            DeadlineKind::ClientHeader => self.on_client_header_timeout(-libc::ETIME, cookie),
            DeadlineKind::ProxyConnect => self.on_proxy_connect(-libc::ETIME, cookie),
            DeadlineKind::ProxySend => self.on_proxy_write(-libc::ETIME, cookie),
            DeadlineKind::ProxyRead => self.on_proxy_read(-libc::ETIME, cookie),
            DeadlineKind::FastcgiConnect => self.on_fastcgi_connect(-libc::ETIME, cookie),
            DeadlineKind::FastcgiSend => self.on_fastcgi_write(-libc::ETIME, cookie),
            DeadlineKind::FastcgiRead => self.on_fastcgi_read(-libc::ETIME, cookie),
            DeadlineKind::H2Connect | DeadlineKind::H2Send | DeadlineKind::H2Read => {
                self.on_h2_stream(-libc::ETIME, cookie)
            }
        }
    }

    /// keepalive idle-deadline expiry (mirrors ngx_http_keepalive's
    /// idle timer expiry → ngx_close_connection): close only if the
    /// target conn is still in the slab and idle-waiting (ka_idle);
    /// stale deadlines (request already started / connection
    /// generation changed) are dropped by fire_deadline's validation
    /// or re-checked here.
    pub(super) fn on_keepalive_timeout(&mut self, res: i32, conn_cookie: Cookie) {
        if res != -libc::ETIME {
            return; // defensive: cancel/anomaly ignored uniformly
        }
        // an idle conn has an in-flight Read SQE (io_uring holds a file reference) —
        // close alone does not trigger FIN (the file reference is not zero). Shutdown first to send FIN
        // (cf. the equivalent semantics of epoll_del before ngx_close_connection: terminate
        // the connection and wake the armed read), then remove → drop → close.
        let fd = match self.slab.get(conn_cookie) {
            Some(t) => match &*t {
                Task::Conn(c) if c.ka_idle => Some(c.fd),
                _ => None,
            },
            None => None, // generation invalidated (the connection changed generation/closed)
        };
        let Some(fd) = fd else {
            return;
        };
        ngx_core::ngx_debug!("keepalive idle timeout: closing connection");
        unsafe {
            libc::shutdown(fd, libc::SHUT_RDWR);
        }
        self.remove_task(conn_cookie); // drop → close fd (the kernel releases the file when the armed read completes)
    }

    /// Client-header-timeout expiry (mirrors the client_header_timeout
    /// timer: the fixed window armed at connection setup / handshake
    /// completion / a subsequent cycle's first partial read — cf. the
    /// ngx_add_timer arms of ngx_http_init_connection,
    /// ngx_http_wait_request_handler, ngx_http_read_request_header and
    /// ngx_http_v2_init). Close behavior mirrors the vendor's per-phase
    /// timedout paths:
    /// - h2 conn: GOAWAY(PROTOCOL_ERROR) then close (cf.
    ///   ngx_http_v2_read_handler → ngx_http_finalize_connection)
    /// - request bytes already received, request incomplete: a 408
    ///   response then close (cf. ngx_http_process_request_line /
    ///   ngx_http_process_request_header → ngx_http_close_request with
    ///   NGX_HTTP_REQUEST_TIME_OUT)
    /// - no request bytes yet: silent close (cf.
    ///   ngx_http_wait_request_handler → ngx_http_close_connection)
    pub(super) fn on_client_header_timeout(&mut self, res: i32, conn_cookie: Cookie) {
        if res != -libc::ETIME {
            return; // defensive: cancel/anomaly ignored uniformly
        }
        let task = match self.remove_task(conn_cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        // The conn sat in a read wait when the window fired: an armed
        // Read SQE may still be in flight, and io_uring holds a file
        // reference for it — a bare close would not emit FIN (cf.
        // on_keepalive_timeout's shutdown-first discipline). SHUT_RD
        // wakes that read (EOF → the stale CQE is ignored and the
        // retention released) without touching the send side, so the
        // 408 / GOAWAY response still goes out and the close that
        // follows completes the FIN.
        if conn.fd >= 0 {
            unsafe {
                libc::shutdown(conn.fd, libc::SHUT_RD);
            }
        }
        // h2: announce with GOAWAY first, then close (cf. the v2 read
        // handler's timedout path finalizing with
        // NGX_HTTP_V2_PROTOCOL_ERROR)
        let goaway = conn.h2.as_mut().map(|h2| h2.timeout_goaway_frames());
        if let Some(frames) = goaway {
            if frames.is_empty() {
                // already closed → nothing to announce; silent close
                unsafe {
                    libc::shutdown(conn.fd, libc::SHUT_RDWR);
                }
                return; // conn drop → close fd
            }
            ngx_core::ngx_warn!("client header timeout (h2): sending GOAWAY");
            self.write_h2_frames(conn, frames, false);
            return;
        }
        if !conn.parser.is_idle() {
            // request bytes received but the request incomplete → 408
            // (cf. ngx_http_close_request(r, NGX_HTTP_REQUEST_TIME_OUT));
            // deviations: the response version is fixed 1.1 (the partial
            // request line carries no parseable version) and the
            // error_page resolution uses the http level only (location
            // unknown — same simplification as the parse-error path)
            ngx_core::ngx_warn!("client header timeout: sending 408");
            let mut resp = error_page(HttpVersion::HTTP_1_1, 408, false);
            if !self.config.error_pages.is_empty() {
                let server = &self.config.servers[0];
                resp = self.apply_error_page(
                    &self.config.error_pages,
                    resp,
                    HttpVersion::HTTP_1_1,
                    server,
                    None,
                );
            }
            self.apply_response(conn, &resp, false, None);
            return;
        }
        // no request bytes yet → silent close (cf.
        // ngx_http_wait_request_handler's timedout path)
        ngx_core::ngx_warn!("client header timeout: closing connection");
        // shutdown first wakes the armed read and sends FIN (the in-flight
        // io_uring file reference would delay FIN otherwise — cf.
        // on_keepalive_timeout); the armed_reads retention keeps the read
        // buffer alive until the stale CQE lands
        unsafe {
            libc::shutdown(conn.fd, libc::SHUT_RDWR);
        }
        // conn drop → close fd
    }
}

//! FastCGI upstream machinery: session/phases/stream state,
//! responder connection pool, and the fastcgi state machine
//! (cf. ngx_http_fastcgi_module.c).
use super::conn::SYNC_WRITE_MAX;
use super::deadline::DeadlineKind;
use super::request::decide_keep_alive;
use super::upstream::stream_frame_buf;
use super::util::make_upstream_socket;
use super::*;
use crate::chunked::ChunkDecoder;
use crate::config::{FastcgiTarget, ProxyTimeouts};
use crate::fastcgi::{
    assemble_response, build_request, BuildError, HeadOutcome, HeadParser, RecordScanner,
};
use crate::modules::{FastcgiPlan, FilterCtx};
use crate::parse::{HttpVersion, Method};
use crate::proxy::{self, BodyFraming};
use crate::response::{error_page, HttpResponse};
use crate::uri::normalize;
use io_uring::opcode;
use io_uring::types::Fd;
use libc::{sockaddr, sockaddr_storage, socklen_t};
use ngx_core::slab::Cookie;
use ngx_event::listener::{to_sockaddr, to_sockaddr_unix};
use std::mem;
use std::net::SocketAddr;
use std::os::unix::io::RawFd;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// FastCGI connection-pool capacity per target (idle connections kept
/// for reuse under `fastcgi_keep_conn`; a single-target `fastcgi_pass`
/// has no `keepalive` directive to size it, so a fixed modest bound —
/// cf. the upstream keepalive queue's per-group capacity).
pub(super) const FASTCGI_POOL_CAP: usize = 8;

/// Responder session phase (mirrors the connect → send → read
/// lifecycle of the proxy session).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FastcgiPhase {
    Connecting,
    Sending,
    Reading,
}

/// Streaming relay state (mirrors [`ProxyStreamState`]: the response
/// body is delivered to the client in chunks as STDOUT records arrive,
/// not fully buffered). The terminal signal differs from the proxy:
/// the END_REQUEST record delimits the response (an until-close-style
/// body ends at END_REQUEST, not socket EOF) — `end_seen` gates the
/// connection-pooling insert at finalize (only a cleanly completed
/// exchange is cached).
pub(super) struct FastcgiStreamState {
    /// Upstream frame mode
    pub(super) framing: StreamFraming,
    /// Body bytes already forwarded (post-decode semantics — cf. the
    /// body part of r->sent)
    pub(super) sent: usize,
    /// Finishing flag (the terminal decision latched by the last
    /// relay advance; write complete → finalize)
    pub(super) finishing: bool,
    /// END_REQUEST seen (the clean-completion signal)
    pub(super) end_seen: bool,
    pub(super) version: HttpVersion,
    pub(super) status: u16,
    /// Filtered response headers (for the finalized log entry)
    pub(super) headers: Vec<(String, String)>,
    pub(super) keep_alive: bool,
}

/// FastCGI responder session (cf. the ngx_http_fastcgi_module's
/// upstream state — the response relays incrementally (streaming) or
/// buffers to END_REQUEST per the eligibility gate; with
/// `fastcgi_keep_conn` the connection is pooled and reused across
/// requests). The protocol layer lives in `crate::fastcgi`; this
/// struct carries the connection lifecycle, the incremental response
/// scanner, the incremental head parse, and the streaming relay state.
pub(super) struct FastcgiSession {
    /// Address referenced by the Connect SQE (stable address inside
    /// the slab Arc heap object — cf. the ProxySession note).
    pub(super) sockaddr: sockaddr_storage,
    pub(super) sa_len: socklen_t,
    pub(super) fd: RawFd,
    pub(super) phase: FastcgiPhase,
    /// Upstream response read target — session-owned so the armed Read
    /// SQE's buffer outlives any teardown race (cf. the ProxySession
    /// read_buf note).
    pub(super) read_buf: Arc<[u8]>,
    /// Assembled request opening (BEGIN_REQUEST + PARAMS + STDIN —
    /// cf. `crate::fastcgi::build_request`).
    pub(super) req_buf: Vec<u8>,
    pub(super) req_off: usize,
    /// Incremental record scanner over the response stream (STDOUT
    /// accumulation + END_REQUEST detection).
    pub(super) scanner: RecordScanner,
    pub(super) timeouts: ProxyTimeouts,
    /// Connection-pool key (Some = `fastcgi_keep_conn` enabled: the
    /// target identifier the fd is returned to on a clean END_REQUEST
    /// — cf. the proxy's pool_key membership). A pooled connection is
    /// probed alive before reuse (a stale one the responder closed is
    /// dropped in favour of a fresh socket), so no stale-reconnect
    /// state is carried here.
    pub(super) pool_key: Option<String>,
    /// Incremental head parse of the STDOUT stream (the streaming
    /// relay parses the head during reads so it can start forwarding
    /// before END_REQUEST arrives; the buffered path re-parses the
    /// whole stream with `assemble_response` at completion)
    pub(super) head: HeadParser,
    /// Streaming relay state (Some = relaying the response to the
    /// client in chunks — mirrors the proxy's `stream` field)
    pub(super) stream: Option<FastcgiStreamState>,
}

impl FastcgiSession {
    /// shutdown-first close (cf. ProxySession::close_fd — the armed
    /// read may still complete late into the session-owned buffer;
    /// the shutdown wakes it immediately)
    pub(super) fn close_fd(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::shutdown(self.fd, libc::SHUT_RDWR);
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }

    /// A failed-task placeholder (cf. ProxySession::dummy — fd = -1 →
    /// Drop does not close it; the preset error-frame task never reads
    /// or writes the session, so the read buffer stays empty).
    pub(super) fn dummy() -> Box<FastcgiSession> {
        Box::new(FastcgiSession {
            sockaddr: unsafe { mem::zeroed() },
            sa_len: 0,
            fd: -1,
            phase: FastcgiPhase::Sending,
            read_buf: Arc::from(&[][..]),
            req_buf: Vec::new(),
            req_off: 0,
            scanner: RecordScanner::new(),
            timeouts: ProxyTimeouts::default(),
            pool_key: None,
            head: HeadParser::new(),
            stream: None,
        })
    }
}

impl Drop for FastcgiSession {
    fn drop(&mut self) {
        self.close_fd();
    }
}

impl HttpServer {
    /// Pop an idle FastCGI responder connection from the pool (mirrors
    /// the keepalive module's pool fetch — keyed by target identifier).
    pub(super) fn pop_fastcgi_conn(&mut self, key: &str) -> Option<RawFd> {
        self.fastcgi_pool.get_mut(key).and_then(|v| v.pop())
    }

    /// Pop a live idle FastCGI responder connection: pooled connections
    /// are probed before reuse, so a stale one the responder closed
    /// while idle is dropped in favour of the next pooled connection
    /// (or `None` → the caller opens a fresh socket). This keeps a
    /// reused connection from being dead on arrival — cf. the keepalive
    /// module's cached-peer fetch (nginx retries a stale cached peer on
    /// failure instead; probing up front avoids reusing a dead socket
    /// at all, which also sidesteps any request-resend ambiguity).
    pub(super) fn pop_live_fastcgi_conn(&mut self, key: &str) -> Option<RawFd> {
        loop {
            let fd = self.pop_fastcgi_conn(key)?;
            if Self::fastcgi_conn_alive(fd) {
                return Some(fd);
            }
            unsafe {
                libc::close(fd);
            }
        }
    }

    /// Liveness probe for a pooled connection (a `MSG_PEEK`
    /// non-blocking read): an idle pooled connection carries no pending
    /// data, so EAGAIN/EWOULDBLOCK/EINTR mean alive; EOF (0) or a hard
    /// error (ECONNRESET etc.) mean the responder closed it.
    pub(super) fn fastcgi_conn_alive(fd: RawFd) -> bool {
        let mut buf = [0u8; 1];
        let n = unsafe {
            libc::recv(
                fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n > 0 {
            // unexpected pending data, but the connection works
            return true;
        }
        if n == 0 {
            // EOF — the responder closed the connection
            return false;
        }
        matches!(
            std::io::Error::last_os_error().raw_os_error(),
            // EWOULDBLOCK == EAGAIN on Linux, so EAGAIN covers both
            Some(libc::EAGAIN) | Some(libc::EINTR)
        )
    }

    /// FastCGI pool capacity check (mirrors the keepalive queue limit).
    pub(super) fn fastcgi_pool_has_room(&self, cap: usize, key: &str) -> bool {
        self.fastcgi_pool
            .get(key)
            .map(|v| v.len() < cap)
            .unwrap_or(true)
    }

    // ---- FastCGI responder pipeline (cf. ngx_http_fastcgi_module's
    // upstream execution — decision/execution separation: the module
    // produces the FastcgiPlan, this pipeline drives it; scope:
    // HTTP/1.1 + h2 clients (the h2 stream task carries the same
    // relay — cf. docs/h2-fastcgi.md), IP-literal or unix-socket
    // targets, the response relays incrementally (streaming, mirroring
    // the proxy relay) with the buffered path as the fallback
    // (gzip-eligible / no-body / 0.9 / whole-response-in-one-read),
    // connection pooling under `fastcgi_keep_conn`, no retry) ----

    /// FastCGI request start (cf. ngx_http_fastcgi_handler → the
    /// upstream init: socket → connect → send the request opening).
    /// The plan carries the config-validated target + the assembled
    /// parameter list; the stored request body feeds the STDIN stream.
    pub(super) fn start_fastcgi(&mut self, mut conn: HttpConn, plan: FastcgiPlan) {
        // phase timeouts ride in the plan (the fastcgi_*_timeout
        // directives — unset phases keep the 60s default)
        let timeouts = plan.timeouts;
        // the responder target: an IP-literal TCP endpoint or a
        // unix-socket path (cf. the vendor's ngx_sockaddr_t family) —
        // config-time validation should have caught a bad spec, the 502
        // fallback is defensive
        let target = match FastcgiTarget::parse(&plan.target) {
            Some(t) => t,
            None => {
                ngx_core::ngx_warn!("fastcgi target parse failed: {}", plan.target);
                self.fastcgi_failed(conn, 502);
                return;
            }
        };
        // keep_conn (fastcgi_keep_conn) — sets the FCGI_KEEP_CONN flag
        // and enables pooling/reuse of the responder connection
        let keep_conn = plan.keep_conn;
        // connection-pool key (Some only with keep_conn): the target
        // identifier the fd is returned to on a clean END_REQUEST
        let pool_key = if keep_conn {
            Some(match &target {
                FastcgiTarget::Tcp(addr) => format!("tcp:{addr}"),
                FastcgiTarget::Unix(path) => format!("unix:{}", path.display()),
            })
        } else {
            None
        };
        let body = std::mem::take(&mut conn.body_buf);
        let req_buf = match build_request(&plan.params, &body, keep_conn) {
            Ok(b) => b,
            Err(BuildError::ParamsTooLarge) => {
                // cf. the vendor's "fastcgi request record is too big" ALERT
                ngx_core::ngx_warn!("fastcgi request record too big");
                self.fastcgi_failed(conn, 500);
                return;
            }
        };
        // socket family + address from the target (unix → AF_UNIX)
        let (domain, sa_res) = match &target {
            FastcgiTarget::Tcp(addr) => {
                let domain = match addr {
                    SocketAddr::V4(_) => libc::AF_INET,
                    SocketAddr::V6(_) => libc::AF_INET6,
                };
                (domain, to_sockaddr(*addr))
            }
            FastcgiTarget::Unix(path) => (libc::AF_UNIX, to_sockaddr_unix(path)),
        };
        let (sa_domain, sa, sa_len) = match sa_res {
            Ok(v) => v,
            Err(e) => {
                ngx_core::ngx_warn!("fastcgi sockaddr failed: {}", e);
                self.fastcgi_failed(conn, 502);
                return;
            }
        };
        debug_assert_eq!(sa_domain, domain);
        // reuse: with keep_conn, pop an idle pooled connection (already
        // connected) and send the request opening directly — skipping
        // the connect phase (cf. the keepalive module's cached-peer
        // fetch). Pooled connections are probed alive before reuse; a
        // stale one the responder closed while idle is dropped in
        // favour of the next pooled connection or a fresh socket.
        let reuse_fd = pool_key
            .as_deref()
            .and_then(|k| self.pop_live_fastcgi_conn(k));
        if let Some(fd) = reuse_fd {
            conn.fastcgi = Some(Box::new(FastcgiSession {
                sockaddr: sa,
                sa_len,
                fd,
                phase: FastcgiPhase::Sending,
                read_buf: Arc::from(vec![0u8; READ_BUF_CAP].into_boxed_slice()),
                req_buf,
                req_off: 0,
                scanner: RecordScanner::new(),
                timeouts,
                pool_key,
                head: HeadParser::new(),
                stream: None,
            }));
            self.fastcgi_send_request(conn);
            return;
        }
        // make_upstream_socket: socket/fcntl failure unified as -1 (fd
        // already closed internally) — blocking fds never enter the
        // io_uring path (cf. proxy_connect)
        let fd = make_upstream_socket(domain);
        if fd < 0 {
            ngx_core::ngx_warn!("fastcgi socket failed");
            self.fastcgi_failed(conn, 502);
            return;
        }
        conn.fastcgi = Some(Box::new(FastcgiSession {
            sockaddr: sa,
            sa_len,
            fd,
            phase: FastcgiPhase::Connecting,
            read_buf: Arc::from(vec![0u8; READ_BUF_CAP].into_boxed_slice()),
            req_buf,
            req_off: 0,
            scanner: RecordScanner::new(),
            timeouts,
            pool_key,
            head: HeadParser::new(),
            stream: None,
        }));
        conn.state = ConnState::FastcgiConnecting;
        let nc = self.slab.insert(Task::Conn(conn));
        self.register_fastcgi_connect(nc);
    }

    /// Responder connect SQE (mirrors register_proxy_connect — the
    /// sockaddr lives inside the slab Arc heap object).
    pub(super) fn register_fastcgi_connect(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, ptr, len) = match &*task {
            Task::Conn(c) => match c.fastcgi.as_ref() {
                Some(s) if s.fd >= 0 => (
                    s.fd,
                    &s.sockaddr as *const sockaddr_storage as *const sockaddr,
                    s.sa_len,
                ),
                _ => return,
            },
            _ => return,
        };
        let timeout = match &*task {
            Task::Conn(c) => c.fastcgi.as_ref().map(|s| s.timeouts.connect),
            _ => None,
        };
        drop(task);
        let sqe = opcode::Connect::new(Fd(fd), ptr, len)
            .build()
            .user_data(cookie);
        // SAFETY: the sockaddr lives inside the slab Arc heap object
        // (stable address); while FastcgiConnecting is in flight no code
        // moves the object — the Connect CQE is the only exit.
        unsafe {
            self.ring.push(sqe);
        };
        if let Some(d) = timeout {
            self.arm_deadline(cookie, d, DeadlineKind::FastcgiConnect);
        }
    }

    /// Connect CQE (cf. ngx_http_upstream's connect completion — v1: no
    /// retry/health marking; timeout → 504, failure → 502).
    pub(super) fn on_fastcgi_connect(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let mut sess = conn.fastcgi.take().expect("fastcgi 会话");
        if res == 0 {
            // connection established → send the request opening (cf.
            // ngx_http_upstream_send_request)
            sess.phase = FastcgiPhase::Sending;
            sess.req_off = 0;
            conn.fastcgi = Some(sess);
            self.fastcgi_send_request(conn);
        } else {
            let st = if res == -libc::ETIME { 504 } else { 502 };
            ngx_core::ngx_warn!("fastcgi connect failed: {}", res);
            drop(sess); // close the responder fd
            self.fastcgi_failed(conn, st);
        }
    }

    /// Request-opening send with a synchronous fast path (cf. the proxy
    /// send-request's inline write): small openings go straight to the
    /// connected responder; partial acceptance (EAGAIN) or oversized
    /// buffers fall back to the async Write SQE.
    pub(super) fn fastcgi_send_request(&mut self, mut conn: HttpConn) {
        let sync = match &conn.fastcgi {
            Some(s) if s.req_off == 0 && s.req_buf.len() <= SYNC_WRITE_MAX => {
                let (off, done) = Self::try_write_sync(s.fd, &s.req_buf);
                Some((off, done))
            }
            _ => None,
        };
        if let Some((off, done)) = sync {
            if let Some(s) = conn.fastcgi.as_mut() {
                s.req_off = off;
                if done {
                    s.phase = FastcgiPhase::Reading;
                }
            }
            conn.state = if done {
                ConnState::FastcgiReading
            } else {
                ConnState::FastcgiSending
            };
            let nc = self.slab.insert(Task::Conn(conn));
            if done {
                self.register_fastcgi_read(nc);
            } else {
                self.register_fastcgi_write(nc);
            }
            return;
        }
        conn.state = ConnState::FastcgiSending;
        let nc = self.slab.insert(Task::Conn(conn));
        self.register_fastcgi_write(nc);
    }

    /// Request-opening write SQE (re-submits the partial-write
    /// remainder — cf. register_proxy_write).
    pub(super) fn register_fastcgi_write(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, ptr, len) = match &*task {
            Task::Conn(c) => match c.fastcgi.as_ref() {
                Some(s) => {
                    let buf = &s.req_buf[s.req_off..];
                    (s.fd, buf.as_ptr(), buf.len())
                }
                None => return,
            },
            _ => return,
        };
        let timeout = match &*task {
            Task::Conn(c) => c.fastcgi.as_ref().map(|s| s.timeouts.send),
            _ => None,
        };
        drop(task);
        let sqe = opcode::Write::new(Fd(fd), ptr, len as u32)
            .build()
            .user_data(cookie);
        // SAFETY: the req_buf heap address is stable; no modification
        // while FastcgiSending is in flight (the state-machine guarantee:
        // req_off advances only after the CQE).
        unsafe {
            self.ring.push(sqe);
        };
        if let Some(d) = timeout {
            self.arm_deadline(cookie, d, DeadlineKind::FastcgiSend);
        }
    }

    /// Upstream-write CQE (partial-write remainder resubmission +
    /// EAGAIN → POLLOUT wait — cf. the proxy write handler's parity).
    pub(super) fn on_fastcgi_write(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let mut sess = conn.fastcgi.take().expect("fastcgi 会话");
        if res >= 0 {
            sess.req_off += res as usize;
            let done = sess.req_off >= sess.req_buf.len();
            if done {
                sess.phase = FastcgiPhase::Reading;
            }
            conn.fastcgi = Some(sess);
            conn.state = if done {
                ConnState::FastcgiReading
            } else {
                ConnState::FastcgiSending
            };
            let nc = self.slab.insert(Task::Conn(conn));
            if done {
                self.register_fastcgi_read(nc);
            } else {
                self.register_fastcgi_write(nc);
            }
        } else if res == -libc::EAGAIN {
            // write backpressure → POLLOUT wait (cf. the proxy write
            // path's EAGAIN→WriteWait parity — ngx_retry_write
            // semantics: the operation is never dropped)
            let fd = sess.fd;
            conn.fastcgi = Some(sess);
            conn.write_wait_from = Some(ConnState::FastcgiSending);
            conn.state = ConnState::WriteWait;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_pollout(nc, fd);
        } else if res == -libc::ETIME {
            // send timeout (v1: no retry — 504)
            ngx_core::ngx_warn!("fastcgi send timeout");
            drop(sess);
            self.fastcgi_failed(conn, 504);
        } else {
            ngx_core::ngx_warn!("fastcgi write error: {}", res);
            drop(sess);
            self.fastcgi_failed(conn, 502);
        }
    }

    /// Responder response read SQE (mirrors register_proxy_read — the
    /// session-owned buffer retained via armed_reads until the CQE is
    /// observed).
    pub(super) fn register_fastcgi_read(&mut self, cookie: Cookie) {
        let task = match self.slab.get(cookie) {
            Some(t) => t,
            None => return,
        };
        let (fd, buf, keep) = match &*task {
            Task::Conn(c) => match c.fastcgi.as_ref() {
                Some(s) => (s.fd, s.read_buf.as_ptr() as *mut u8, s.read_buf.clone()),
                None => return,
            },
            _ => return,
        };
        let timeout = match &*task {
            Task::Conn(c) => c.fastcgi.as_ref().map(|s| s.timeouts.read),
            _ => None,
        };
        drop(task);
        let sqe = opcode::Read::new(Fd(fd), buf, READ_BUF_CAP as u32)
            .build()
            .user_data(cookie);
        // SAFETY: the target buffer is Arc-owned by the session and kept
        // alive by the armed_reads entry until the read's CQE is
        // observed — a late completion writes into still-live memory.
        self.armed_reads.insert(cookie, keep);
        unsafe {
            self.ring.push(sqe);
        };
        if let Some(d) = timeout {
            self.arm_deadline(cookie, d, DeadlineKind::FastcgiRead);
        }
    }

    /// Responder-read CQE (cf. the vendor's record processing): feed the
    /// incremental scanner. Buffered accumulation: on completion
    /// (END_REQUEST seen) assemble the response and finalize; during
    /// accumulation the head parse drives the streaming-relay start.
    /// Streaming period: the scanner feeds the relay (advance → client
    /// write → re-arm read), the END_REQUEST record terminating.
    pub(super) fn on_fastcgi_read(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        let mut sess = conn.fastcgi.take().expect("fastcgi 会话");
        // a real CQE means the kernel finished writing the armed read
        // buffer — release the retention entry; the synthetic ETIME
        // keeps it (cf. on_proxy_read)
        if res != -libc::ETIME {
            self.armed_reads.remove(&cookie);
        }
        // ---- streaming relay period (cf. the proxy's stream branch):
        // the scanner feeds the relay; no buffered assembly ----
        if sess.stream.is_some() {
            if res > 0 {
                let n = res as usize;
                // SAFETY: Read completed — the kernel no longer writes read_buf
                let data: &[u8] = unsafe { std::slice::from_raw_parts(sess.read_buf.as_ptr(), n) };
                if !sess.scanner.feed(data) {
                    // protocol violation mid-stream (headers already sent →
                    // cannot rewrite the status code → close the connection;
                    // cf. the proxy's stream interruption)
                    ngx_core::ngx_warn!("fastcgi protocol error during stream");
                    drop(sess);
                    return; // conn drop: close client/upstream fds
                }
                // END_REQUEST → the terminal signal (latched once)
                if sess.scanner.end_request.is_some() {
                    if let Some(st) = sess.stream.as_mut() {
                        st.end_seen = true;
                    }
                }
                let mut out: Vec<u8> = Vec::new();
                match Self::fastcgi_stream_advance(&mut sess, &mut out) {
                    Err(()) => {
                        // malformed upstream chunked (headers sent → close)
                        ngx_core::ngx_warn!("fastcgi stream chunked malformed");
                        drop(sess);
                        return;
                    }
                    Ok(terminal) => {
                        if let Some(st) = sess.stream.as_mut() {
                            st.finishing = terminal;
                        }
                        let client_chunked = sess
                            .stream
                            .as_ref()
                            .map(|s| s.framing.client_chunked())
                            .unwrap_or(false);
                        let buf = stream_frame_buf(&out, client_chunked, terminal);
                        if !buf.is_empty() {
                            conn.write_buf = buf;
                            conn.write_off = 0;
                            conn.fastcgi = Some(sess);
                            self.encrypt_write_buf(&mut conn);
                            conn.state = ConnState::FastcgiStreaming;
                            let nc = self.slab.insert(Task::Conn(conn));
                            self.register_write(nc);
                            return;
                        }
                        if terminal {
                            self.fastcgi_stream_finalize(conn, sess);
                            return;
                        }
                        // no transferable bytes and not terminal → keep reading
                        conn.fastcgi = Some(sess);
                        let nc = self.slab.insert(Task::Conn(conn));
                        self.register_fastcgi_read(nc);
                        return;
                    }
                }
            }
            if res == 0 {
                // EOF: END_REQUEST seen → clean termination (drain the
                // remaining body + finalize); otherwise a premature close
                // (headers already sent → close; cf. "upstream prematurely
                // closed FastCGI stdout")
                let end_seen = sess.stream.as_ref().map(|s| s.end_seen).unwrap_or(false);
                if !end_seen {
                    ngx_core::ngx_warn!(
                        "fastcgi upstream closed without END_REQUEST during stream"
                    );
                    drop(sess);
                    return;
                }
                let mut out: Vec<u8> = Vec::new();
                match Self::fastcgi_stream_advance(&mut sess, &mut out) {
                    Err(()) => {
                        ngx_core::ngx_warn!("fastcgi stream chunked malformed");
                        drop(sess);
                        return;
                    }
                    Ok(_) => {
                        // at EOF with END_REQUEST seen the terminal decision
                        // is always true (the framing is satisfied or the
                        // body exhausted)
                        if let Some(st) = sess.stream.as_mut() {
                            st.finishing = true;
                        }
                        let client_chunked = sess
                            .stream
                            .as_ref()
                            .map(|s| s.framing.client_chunked())
                            .unwrap_or(false);
                        let buf = stream_frame_buf(&out, client_chunked, true);
                        if !buf.is_empty() {
                            conn.write_buf = buf;
                            conn.write_off = 0;
                            conn.fastcgi = Some(sess);
                            self.encrypt_write_buf(&mut conn);
                            conn.state = ConnState::FastcgiStreaming;
                            let nc = self.slab.insert(Task::Conn(conn));
                            self.register_write(nc);
                            return;
                        }
                        self.fastcgi_stream_finalize(conn, sess);
                        return;
                    }
                }
            }
            // res < 0: timeout / IO error mid-stream (headers already sent →
            // close; cf. the proxy's stream interruption)
            ngx_core::ngx_warn!("fastcgi stream interrupted (res={})", res);
            drop(sess);
            return; // conn drop: close client/upstream fds
        }
        // ---- buffered accumulation period ----
        if res > 0 {
            let n = res as usize;
            // SAFETY: Read completed — the kernel no longer writes read_buf
            let data: &[u8] = unsafe { std::slice::from_raw_parts(sess.read_buf.as_ptr(), n) };
            if !sess.scanner.feed(data) {
                // protocol violation (cf. the vendor's unexpected-record
                // / invalid-header → NGX_HTTP_UPSTREAM_INVALID_HEADER)
                ngx_core::ngx_warn!("fastcgi protocol error");
                drop(sess);
                self.fastcgi_failed(conn, 502);
                return;
            }
            if sess.scanner.finished() {
                let stdout = std::mem::take(&mut sess.scanner.stdout);
                let stderr = std::mem::take(&mut sess.scanner.stderr);
                // clean completion (END_REQUEST seen, the connection is
                // still open) → return the fd to the pool for reuse
                // (cf. the keepalive module: only a cleanly completed
                // exchange is cached). Without keep_conn the session's
                // pool_key is None and Drop closes the fd as before.
                if let Some(key) = sess.pool_key.take() {
                    if sess.fd >= 0 && self.fastcgi_pool_has_room(FASTCGI_POOL_CAP, &key) {
                        self.fastcgi_pool.entry(key).or_default().push(sess.fd);
                        sess.fd = -1; // a pooled fd must not be closed by Drop
                    }
                }
                drop(sess);
                self.finish_fastcgi(conn, stdout, stderr);
                return;
            }
            // incremental head parse (the streaming eligibility gate): a
            // head completing mid-accumulation starts the relay when
            // eligible (mirrors the proxy's streaming fast path)
            let method = conn
                .pending_request
                .as_ref()
                .map(|r| r.line.method)
                .unwrap_or(Method::Get);
            match sess.head.feed(&sess.scanner.stdout, method) {
                HeadOutcome::BadGateway => {
                    // malformed head (cf. the vendor's invalid-header →
                    // NGX_HTTP_UPSTREAM_INVALID_HEADER; the buffered path
                    // fails the same stream at assemble time)
                    ngx_core::ngx_warn!("fastcgi invalid response head");
                    drop(sess);
                    self.fastcgi_failed(conn, 502);
                    return;
                }
                HeadOutcome::Ready => {
                    if self.fastcgi_stream_eligible(&conn, &sess) {
                        self.fastcgi_stream_start(conn, sess);
                        return;
                    }
                    // not eligible (gzip / no-body framing / 0.9) → buffered
                    // accumulation (the whole response rides to END_REQUEST)
                }
                HeadOutcome::NeedMore => {}
            }
            conn.fastcgi = Some(sess);
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_fastcgi_read(nc);
            return;
        }
        if res == 0 {
            // upstream closed: END_REQUEST seen → assemble whatever the
            // stream carried; otherwise a premature close (cf. "upstream
            // prematurely closed FastCGI stdout" → 502)
            let finished = sess.scanner.finished();
            let stdout = std::mem::take(&mut sess.scanner.stdout);
            let stderr = std::mem::take(&mut sess.scanner.stderr);
            drop(sess);
            if finished {
                self.finish_fastcgi(conn, stdout, stderr);
            } else {
                self.fastcgi_failed(conn, 502);
            }
            return;
        }
        // res < 0: timeout → 504, error → 502 (v1: no retry)
        let timeout = res == -libc::ETIME;
        if timeout {
            ngx_core::ngx_warn!("fastcgi read timeout");
        } else {
            ngx_core::ngx_warn!("fastcgi read error: {}", res);
        }
        let st = if timeout { 504 } else { 502 };
        drop(sess);
        self.fastcgi_failed(conn, st);
    }

    /// Streaming eligibility (mirrors the proxy's streaming fast-path
    /// gate): the head parsed, the body framing carries bytes (a
    /// non-None framing with a non-zero Content-Length), the response
    /// and request versions are not 0.9 (a 0.9 client receives the
    /// body only — the buffered path handles it), and neither gzip nor
    /// sub_filter applies (the relay bypasses the filter chain that
    /// compresses / replaces — cf. [`HttpServer::fastcgi_gzip_applies`]
    /// and [`HttpServer::fastcgi_sub_applies`]).
    pub(super) fn fastcgi_stream_eligible(&self, conn: &HttpConn, sess: &FastcgiSession) -> bool {
        let framing_ok = match sess.head.body_expect {
            Some(BodyFraming::Length(n)) => n > 0,
            Some(BodyFraming::Chunked) | Some(BodyFraming::UntilClose) => true,
            _ => false,
        };
        framing_ok
            && !sess.head.version.is_09()
            && conn
                .pending_request
                .as_ref()
                .map(|r| !r.line.version.is_09())
                .unwrap_or(true)
            && !self.fastcgi_gzip_applies(conn, sess)
            && !self.fastcgi_sub_applies(conn, sess)
    }

    /// gzip applicability gate for the streaming fast path (mirrors
    /// [`HttpServer::proxy_gzip_applies`]: the gzip filter header-filter
    /// guards — status set 200/403/404, GET method, no app
    /// Content-Encoding, content-type within gzip_types, client offers
    /// gzip). The streaming relay bypasses the response-filter chain
    /// that performs the compression, so an eligible response takes the
    /// buffered path instead — there the gzip filter compresses the
    /// whole body. Unknown lengths (chunked / UntilClose) assume
    /// eligible; the buffered path re-checks gzip_min_length against
    /// the actual body.
    pub(super) fn fastcgi_gzip_applies(&self, conn: &HttpConn, sess: &FastcgiSession) -> bool {
        let status_ok = sess
            .head
            .status
            .map(|s| matches!(s, 200 | 403 | 404))
            .unwrap_or(false);
        if !status_ok {
            return false;
        }
        let method = conn
            .pending_request
            .as_ref()
            .map(|r| r.line.method)
            .unwrap_or(Method::Get);
        if method != Method::Get {
            return false;
        }
        if sess
            .head
            .headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case(b"content-encoding"))
        {
            return false;
        }
        let (server, loc) = self.request_ctx(conn);
        let gz = self.config.effective_gzip(server, loc);
        let ct = sess
            .head
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(b"content-type"))
            .and_then(|h| std::str::from_utf8(&h.value).ok());
        let ae = conn
            .pending_request
            .as_ref()
            .and_then(|r| r.header("accept-encoding"));
        let body_len = match sess.head.body_expect {
            Some(BodyFraming::Length(n)) => n,
            _ => usize::MAX,
        };
        crate::gzip::should_compress(&gz, ct, body_len, ae)
    }

    /// sub_filter applicability gate for the streaming fast path
    /// (mirrors [`HttpServer::fastcgi_gzip_applies`]' resolution, but
    /// against the replacement module's activation guards: GET method +
    /// content-type within sub_filter_types — default text/html, the
    /// media-type segment participating; no status/encoding guards —
    /// the module runs on every matched GET body). The streaming relay
    /// bypasses the response-filter chain that performs the replacement,
    /// so an active sub_filter takes the buffered path instead — there
    /// the replacement applies to the whole body (cf. docs/ISSUES.md).
    pub(super) fn fastcgi_sub_applies(&self, conn: &HttpConn, sess: &FastcgiSession) -> bool {
        let method = conn
            .pending_request
            .as_ref()
            .map(|r| r.line.method)
            .unwrap_or(Method::Get);
        if method != Method::Get {
            return false;
        }
        let (server, loc) = self.request_ctx(conn);
        let sf = self.config.effective_sub_filter(server, loc);
        if sf.subs.is_empty() {
            return false;
        }
        let ct = sess
            .head
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(b"content-type"))
            .and_then(|h| std::str::from_utf8(&h.value).ok());
        match ct {
            Some(v) => {
                let main = v.split(';').next().unwrap_or("").trim().to_lowercase();
                sf.types
                    .iter()
                    .any(|ty| ty == "*" || ty.eq_ignore_ascii_case(&main))
            }
            None => false,
        }
    }

    /// Streaming relay advance (mirrors [`HttpServer::stream_advance`]
    /// over the scanner's STDOUT accumulation): extract relayable bytes
    /// per the framing mode → `out` (client framing not included). The
    /// terminal decision: the END_REQUEST signal delimits the response
    /// (an until-close-style body ends at END_REQUEST, not socket EOF;
    /// a truncated Content-Length body ends at END_REQUEST too —
    /// mirroring the buffered path's short body); a framing-satisfied
    /// body (Content-Length complete / the chunked terminating chunk)
    /// finalizes without waiting for a lagging END_REQUEST (cf. the
    /// nginx copy loop's length-complete finalize). Ok(terminal) /
    /// Err(malformed upstream chunked).
    pub(super) fn fastcgi_stream_advance(
        sess: &mut FastcgiSession,
        out: &mut Vec<u8>,
    ) -> Result<bool, ()> {
        let body_start = sess.head.hdr_end;
        let avail = sess.scanner.stdout.len().saturating_sub(body_start);
        let st = sess.stream.as_mut().expect("流态");
        let end_seen = st.end_seen;
        match &mut st.framing {
            StreamFraming::Length { total } => {
                let take = avail.min(total.saturating_sub(st.sent));
                if take > 0 {
                    out.extend_from_slice(&sess.scanner.stdout[body_start..body_start + take]);
                    sess.scanner.stdout.drain(..body_start + take);
                    st.sent += take;
                }
                // the body region exhausted (everything received relayed)
                let remaining = sess.scanner.stdout.len();
                Ok(st.sent >= *total || (end_seen && remaining == 0))
            }
            StreamFraming::Chunked(dec) => {
                // decoder internal cache incomplete chunk — consume the usable region whole
                let r = dec.feed(&sess.scanner.stdout[body_start..], out);
                sess.scanner.stdout.drain(..body_start + avail);
                match r {
                    Ok(d) => {
                        st.sent += out.len();
                        if d {
                            // the terminating chunk completes the client
                            // framing — finalize without waiting for a
                            // lagging END_REQUEST
                            Ok(true)
                        } else if end_seen {
                            // the stream ended without the terminating
                            // chunk → malformed (headers already sent →
                            // the caller closes)
                            Err(())
                        } else {
                            Ok(false)
                        }
                    }
                    Err(_) => Err(()),
                }
            }
            StreamFraming::UntilClose => {
                out.extend_from_slice(&sess.scanner.stdout[body_start..]);
                sess.scanner.stdout.drain(..);
                st.sent += out.len();
                Ok(end_seen)
            }
        }
    }

    /// Streaming relay start (mirrors the proxy's streaming transition):
    /// the head parsed and eligible → build the client response head
    /// (filtered headers + the framing re-frame), send it with the
    /// first body batch, and move the connection to the streaming
    /// state. The retry / intercept / health machinery of the proxy
    /// transition is absent — FastCGI v1 has no retry (errors →
    /// `fastcgi_failed` 502/504).
    pub(super) fn fastcgi_stream_start(
        &mut self,
        mut conn: HttpConn,
        mut sess: Box<FastcgiSession>,
    ) {
        let status = sess.head.status.expect("头部解析完成");
        let version = sess.head.version;
        let framing = match sess.head.body_expect {
            Some(BodyFraming::Length(n)) => StreamFraming::Length { total: n },
            Some(BodyFraming::Chunked) => StreamFraming::Chunked(ChunkDecoder::new()),
            Some(BodyFraming::UntilClose) => StreamFraming::UntilClose,
            _ => unreachable!("eligibility 已检"),
        };
        let client_chunked = framing.client_chunked();
        let keep_alive = conn
            .pending_request
            .as_ref()
            .map(decide_keep_alive)
            .unwrap_or(false);
        let headers = proxy::filter_response_headers(&sess.head.headers);
        let mut resp = HttpResponse::new(version, status);
        resp.headers = headers.clone();
        resp.keep_alive = keep_alive;
        if client_chunked {
            // client chunked (cf. ngx_http_chunked_filter; the app's
            // TE header does not survive the filter — the push is the
            // single framing header)
            if !resp
                .headers
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case("transfer-encoding"))
            {
                resp.headers
                    .push(("Transfer-Encoding".into(), "chunked".into()));
            }
        } else if !resp
            .headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        {
            if let Some(total) = framing.length() {
                resp.headers
                    .push(("Content-Length".into(), total.to_string()));
            }
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let hdr_bytes = resp.serialize(now);
        sess.stream = Some(FastcgiStreamState {
            framing,
            sent: 0,
            finishing: false,
            end_seen: false,
            version,
            status,
            headers,
            keep_alive,
        });
        // first transfer batch (the body region among received bytes)
        let mut out: Vec<u8> = Vec::new();
        let terminal = match Self::fastcgi_stream_advance(&mut sess, &mut out) {
            Ok(t) => t,
            Err(()) => {
                // malformed chunked at the first batch — nothing sent yet → 502
                ngx_core::ngx_warn!("fastcgi stream chunked malformed");
                drop(sess);
                self.fastcgi_failed(conn, 502);
                return;
            }
        };
        if terminal {
            // the framing completed within the first batch (a lagging
            // END_REQUEST cannot be waited for without risking a client
            // hang) — latch the terminal decision for the write path
            if let Some(st) = sess.stream.as_mut() {
                st.finishing = true;
            }
        }
        sess.scanner.stdout.clear();
        sess.head.hdr_end = 0; // during streaming the body region starts at offset 0
        let client_chunked = sess
            .stream
            .as_ref()
            .map(|s| s.framing.client_chunked())
            .unwrap_or(false);
        let mut buf = hdr_bytes;
        buf.extend_from_slice(&stream_frame_buf(&out, client_chunked, terminal));
        conn.fastcgi = Some(sess);
        conn.write_buf = buf;
        conn.write_off = 0;
        self.encrypt_write_buf(&mut conn);
        conn.state = ConnState::FastcgiStreaming;
        let nc = self.slab.insert(Task::Conn(conn));
        self.register_write(nc);
    }

    /// Streaming-relay client-write CQE (mirrors
    /// [`HttpServer::on_proxy_stream_write`]): partial writes
    /// resubmit; a chunk fully sent → continue reading the responder
    /// (ping-pong); terminal → finalize (pool the fd on a clean
    /// END_REQUEST + LOG + keepalive/close).
    pub(super) fn on_fastcgi_stream_write(&mut self, res: i32, cookie: Cookie) {
        let task = match self.remove_task(cookie) {
            Some(t) => t,
            None => return,
        };
        let mut conn = match Arc::try_unwrap(task) {
            Ok(Task::Conn(c)) => c,
            Ok(_) | Err(_) => return,
        };
        if res == -libc::EAGAIN {
            // client socket buffer full → POLLOUT wait, then retry the
            // relay write (cf. ngx_retry_write / EPOLLOUT — the write_buf
            // and write_off survive in the conn; the operation is never
            // dropped on a transient EAGAIN)
            let fd = conn.fd;
            conn.write_wait_from = Some(ConnState::FastcgiStreaming);
            conn.state = ConnState::WriteWait;
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_pollout(nc, fd);
            return;
        }
        if res < 0 {
            ngx_core::ngx_warn!("fastcgi stream client write error: {}", res);
            return; // conn/sess drop: close fds
        }
        let sess = conn.fastcgi.take().expect("fastcgi 会话");
        conn.write_off += res as usize;
        if conn.write_off < conn.write_buf.len() {
            // partial write: resubmit the remainder (cf. the
            // ngx_writev_chain loop — the session survives across short
            // writes; dropping it would close the responder fd mid-stream)
            conn.fastcgi = Some(sess);
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_write(nc);
            return;
        }
        conn.write_buf.clear();
        conn.write_off = 0;
        // write complete: the terminal decision latched by the last
        // relay advance → finalize; otherwise ping-pong back to the
        // responder read
        let terminal = sess.stream.as_ref().map(|s| s.finishing).unwrap_or(false);
        if !terminal {
            conn.state = ConnState::FastcgiReading;
            conn.fastcgi = Some(sess);
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_fastcgi_read(nc);
            return;
        }
        self.fastcgi_stream_finalize(conn, sess);
    }

    /// Streaming finalize (mirrors the proxy stream-write completion
    /// tail): pool the responder fd on a clean END_REQUEST, log the
    /// responder stderr, synthesize the LOG-phase entry, and finalize
    /// the client connection (keepalive or close).
    pub(super) fn fastcgi_stream_finalize(
        &mut self,
        mut conn: HttpConn,
        mut sess: Box<FastcgiSession>,
    ) {
        // responder stderr logging (cf. the buffered path's "FastCGI
        // sent in stderr" — the trailing CR/LF/./space scrub mirrors
        // the vendor's message trimming)
        if !sess.scanner.stderr.is_empty() {
            let text = String::from_utf8_lossy(&sess.scanner.stderr);
            let trimmed = text.trim_end_matches(['\r', '\n', '.', ' ']);
            ngx_core::ngx_warn!("FastCGI sent in stderr: \"{}\"", trimmed);
        }
        // pool the responder fd on a clean END_REQUEST (mirrors the
        // buffered path's clean-END_REQUEST pooling — a framing-complete
        // finalize without END_REQUEST closes the fd instead: only a
        // cleanly completed exchange is cached)
        if let Some(key) = sess.pool_key.take() {
            let clean = sess.stream.as_ref().map(|s| s.end_seen).unwrap_or(false);
            if clean && sess.fd >= 0 && self.fastcgi_pool_has_room(FASTCGI_POOL_CAP, &key) {
                self.fastcgi_pool.entry(key).or_default().push(sess.fd);
                sess.fd = -1; // a pooled fd must not be closed by Drop
            }
        }
        let st = sess.stream.take().expect("流态");
        drop(sess); // close the fd (no-op when pooled)
                    // client finalization: LOG phase (cf. the finalize logging;
                    // r->sent semantics via the sent_bytes hint) + keepalive/close
        let keep_alive = st.keep_alive;
        let log_line = match conn.pending_request.as_ref() {
            Some(r) => {
                let mut lr = HttpResponse::new(st.version, st.status);
                // the header list moves into the synthesized log response
                // (keep_alive pre-copied; `st` is not read afterwards)
                lr.headers = st.headers;
                lr.keep_alive = keep_alive;
                lr.sent_bytes = Some(st.sent);
                self.run_log_phase(&conn, r, &lr)
            }
            None => None,
        };
        conn.keep_alive = keep_alive;
        conn.log_line = log_line;
        self.finish_response(conn);
    }

    /// Response completion (cf. the vendor's header-done → body →
    /// finalize): log the responder stderr, assemble the HTTP response
    /// from the STDOUT stream, run the response-filter chain (gzip
    /// etc. — cf. finish_proxy), and finalize (LOG phase + write-out).
    pub(super) fn finish_fastcgi(&mut self, conn: HttpConn, stdout: Vec<u8>, stderr: Vec<u8>) {
        if !stderr.is_empty() {
            // cf. the vendor's "FastCGI sent in stderr" error log (the
            // trailing CR/LF/./space scrub mirrors the vendor's message
            // trimming)
            let text = String::from_utf8_lossy(&stderr);
            let trimmed = text.trim_end_matches(['\r', '\n', '.', ' ']);
            ngx_core::ngx_warn!("FastCGI sent in stderr: \"{}\"", trimmed);
        }
        match assemble_response(&stdout) {
            Ok(r) => {
                let req = conn.pending_request.as_ref();
                let body_only = req.map(|r| r.line.version.is_09()).unwrap_or(false);
                let mut resp = HttpResponse::new(r.version, r.status);
                resp.headers = r.headers;
                resp.body = r.body;
                resp.keep_alive = req.map(decide_keep_alive).unwrap_or(false);
                // response filter chain (cf. ngx_http_output_filter —
                // the responder body rides the same chain as internal
                // responses: gzip applies to e.g. text/html PHP output)
                if let Some(rr) = req {
                    let (server, loc) = self.request_ctx(&conn);
                    let fctx = FilterCtx {
                        req: rr,
                        http: &self.config,
                        server,
                        loc,
                    };
                    self.registry.run_filters(&fctx, &mut resp);
                }
                // no error_page postprocessing (cf. finish_proxy: a real
                // responder response passes through as-is for any status)
                let log_line = match req {
                    Some(r) => self.run_log_phase(&conn, r, &resp),
                    None => None,
                };
                self.apply_response(conn, &resp, body_only, log_line);
            }
            Err(e) => {
                // cf. the vendor's premature-closure / invalid-header errors
                ngx_core::ngx_warn!("fastcgi response assembly failed: {:?}", e);
                self.fastcgi_failed(conn, 502);
            }
        }
    }

    /// Responder failure response (mirrors the proxy failure synthesis:
    /// connection/protocol errors → 502; phase timeouts → 504 — the
    /// special-response path with the error_page inheritance chain,
    /// cf. proxy_upstream_failed_with).
    pub(super) fn fastcgi_failed(&mut self, conn: HttpConn, status: u16) {
        let req = conn.pending_request.as_ref();
        let version = req.map(|r| r.line.version).unwrap_or(HttpVersion::HTTP_1_1);
        let ka = req.map(decide_keep_alive).unwrap_or(false);
        let mut resp = error_page(version, status, ka);
        let host = req
            .and_then(|r| r.header("host"))
            .map(|v| String::from_utf8_lossy(v).into_owned());
        let default_idx = self.default_idx_for(&conn);
        let server = self.config.find_server_in_group(
            self.listener_group(conn.listener_idx),
            host.as_deref(),
            default_idx,
        );
        let orig = req.map(|r| String::from_utf8_lossy(&r.line.uri).into_owned());
        let path = req
            .and_then(|r| normalize(&r.line.uri, r.line.uri_flags).ok())
            .map(|n| String::from_utf8_lossy(&n).into_owned());
        let loc = path
            .as_deref()
            .and_then(|p| self.config.find_location(server, p));
        let err_pages = self.config.effective_error_pages(server, loc);
        resp = self.apply_error_page(err_pages, resp, version, server, orig.as_deref());
        let log_line = match req {
            Some(r) => self.run_log_phase(&conn, r, &resp),
            None => None,
        };
        self.apply_response(conn, &resp, false, log_line);
    }
}

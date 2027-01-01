//! HTTP/2 server machinery: stream task types, the shared
//! connection state, stream spawn/complete/park/window
//! lifecycle, and the h2 read relays for the proxy/fastcgi
//! backends (cf. src/http/v2/ngx_http_v2_stream.c + the v2
//! request handlers; the wire protocol layer lives in
//! [`crate::h2`]).
use super::request::decide_keep_alive;
use super::upstream::ProxyPhase;
use super::*;
use crate::config;
use crate::config::{HttpConfig, LocationConfig, ProxyPassConfig, ProxyTimeouts};
use crate::h2::{H2Event, StreamPriority};
use crate::modules::{FastcgiPlan, ModuleRegistry, PhaseCtx, PhaseOutcome};
use crate::parse::{HttpVersion, Method, ParsedHeader, ParsedRequest, RequestLine, UriFlags};
use crate::response::{error_page, HttpResponse};
use crate::static_mod;
use crate::uri::normalize;
use io_uring::opcode;
use libc::{sockaddr, sockaddr_storage, socklen_t};
use ngx_core::slab::Cookie;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

mod stream;
mod upstream;

/// h2 connection-level upstream shared state (coordination between the
/// conn task and stream tasks: single active stream + queue + deferred
/// frame buffer under the single-writer discipline — the proxy and
/// fastcgi backends share it).
pub(super) struct H2Shared {
    /// Active-stream occupancy (true = the stream task holds the
    /// client fd write right)
    pub(super) busy: bool,
    /// Active stream id (criterion for RST_STREAM aborts)
    pub(super) active: u32,
    /// client fd (reused by stream tasks queued later; valid while the
    /// conn is alive)
    pub(super) client_fd: RawFd,
    /// Client address (remote_addr for the LOG phase — stream tasks
    /// have no access to the conn)
    pub(super) remote_addr: String,
    /// Default-server fallback index for the synthesized-error
    /// error_page lookup (the stream tasks resolve the virtual server
    /// from the request's :authority; carried here the same way as
    /// remote_addr — the listener/SNI preference lives on the conn)
    pub(super) server_idx: usize,
    /// Accepting listener index (the stream tasks scope the :authority
    /// matching to this listener's server group — cf. the nginx
    /// per-addr_conf virtual_names trees; set alongside server_idx at
    /// dispatch)
    pub(super) listener_idx: usize,
    /// Idle stamp of the connection (cf. the ngx_http_v2_handle_connection
    /// keepalive arm): set when the last stream completes with an empty
    /// queue, cleared on every stream spawn. The heartbeat sweep reaps the
    /// conn after `keepalive_timeout` of idleness — or immediately while
    /// draining (cf. ngx_exiting finalizing).
    pub(super) idle_since: Option<Instant>,
    /// Abort signal (RST_STREAM / connection close — checked at every
    /// operation entry point of stream tasks)
    pub(super) abort: Arc<AtomicBool>,
    /// Queued upstream requests (fully resolved elements — proxy or
    /// fastcgi backend; the next stream task continues directly from
    /// them)
    pub(super) queue: VecDeque<H2Queued>,
    /// Output frames deferred by the conn task during the busy period
    /// (stream tasks flush them on its behalf — single writer)
    pub(super) pending_frames: Vec<u8>,
    /// Lead frame (SETTINGS — RFC 7540 §6.5 requires it on the wire
    /// before stream frames; flushed on the stream task's behalf
    /// before its first write — mirrors ngx_http_v2's init order)
    pub(super) lead_frames: Vec<u8>,
    /// Shared rustls connection for TLS (TLS-h2 proxy: stream tasks
    /// encrypt while writing response frames on its behalf — cf.
    /// ngx_ssl_write; the conn read path accesses the same
    /// ServerConnection concurrently, mutex contention is minimal
    /// under the busy single-writer discipline)
    pub(super) tls: Option<Arc<Mutex<rustls::ServerConnection>>>,
    /// Send-window mirror for the relay gating (bytes of credit —
    /// cf. the ngx_http_v2_filter_module limit =
    /// min(h2c->send_window, stream->send_window)): the conn task
    /// overwrites both from the H2Conn truth at every feed (after
    /// absorbing the relay's consumption); the stream task decrements
    /// them as it emits DATA. 0 credit → the stream task parks
    /// (win_blocked) and the conn task wakes it on the next
    /// increase (a NOP SQE on wake_cookie)
    pub(super) win_conn: i32,
    pub(super) win_stream: i32,
    /// Relay consumption since the last conn-task absorption (the
    /// truth accounting — the H2Conn lives in the conn task): the
    /// spent connection-window bytes, the spent stream-window bytes
    /// and the stream they belong to
    pub(super) relay_spent_conn: i32,
    pub(super) relay_spent_stream: i32,
    pub(super) relay_spent_sid: u32,
    /// The stream task is parked on an exhausted window
    pub(super) win_blocked: bool,
    pub(super) wake_cookie: Option<Cookie>,
}

impl H2Shared {
    pub(super) fn new() -> Self {
        H2Shared {
            busy: false,
            active: 0,
            client_fd: -1,
            remote_addr: String::new(),
            server_idx: 0,
            listener_idx: 0,
            idle_since: None,
            abort: Arc::new(AtomicBool::new(false)),
            queue: VecDeque::new(),
            pending_frames: Vec::new(),
            lead_frames: Vec::new(),
            tls: None,
            win_conn: 0,
            win_stream: 0,
            relay_spent_conn: 0,
            relay_spent_stream: 0,
            relay_spent_sid: 0,
            win_blocked: false,
            wake_cookie: None,
        }
    }

    /// Selection of the next active stream (priority-tree scheduling —
    /// a scoped implementation of ngx_http_v2's rank/rel_weight order
    /// (the ngx_http_v2_waiting_queue comparison key); serial-queue
    /// context):
    /// → dependency unsatisfied (dependency still in the queue — cf. a
    ///   child stream is not scheduled before its parent finishes) →
    ///   skip
    /// → among runnable streams the shallower rank wins (rank ascending);
    ///   same rank → larger rel_weight wins (rel_weight descending);
    ///   all equal → arrival order (VecDeque is stable)
    /// → all blocked (circular dependency) → FIFO head (deadlock
    ///   prevention — simplification of nginx's priority-tree cycle
    ///   detection)
    /// Deviation: exclusive has no separate effect (the dependency
    /// check already covers serial semantics); no concurrent bandwidth
    /// allocation (serial queue = strict preference — nginx's
    /// rel_weight fractional-bandwidth model does not apply to the
    /// single-active-stream context)
    pub(super) fn take_next_queued(&mut self) -> Option<H2Queued> {
        if self.queue.is_empty() {
            return None;
        }
        let queued_ids: Vec<u32> = self.queue.iter().map(|q| q.stream_id).collect();
        // runnable check: dependency == 0 or not in the queue
        let mut best: Option<usize> = None;
        for (i, q) in self.queue.iter().enumerate() {
            let dep_ok = q.priority.dependency == 0 || !queued_ids.contains(&q.priority.dependency);
            if !dep_ok {
                continue;
            }
            let better = match best {
                None => true,
                Some(b) => {
                    let cur = &q.priority;
                    let bestp = &self.queue[b].priority;
                    cur.rank < bestp.rank
                        || (cur.rank == bestp.rank && cur.rel_weight > bestp.rel_weight)
                }
            };
            if better {
                best = Some(i);
            }
        }
        let idx = best.unwrap_or(0);
        // the selected item moves forward and is taken (the rest keep arrival order — same weight, earlier arrival has a smaller index)
        let mut v: Vec<H2Queued> = self.queue.drain(..).collect();
        let picked = v.remove(idx);
        self.queue = v.into_iter().collect();
        Some(picked)
    }
}

/// Product of serving an h2 request.
pub(super) enum H2ReqOutcome {
    /// Complete response (the conn task writes the frames)
    Response(HttpResponse, ParsedRequest),
    /// Proxy plan (a stream task takes over; body is the h2-buffered
    /// request body)
    Proxy {
        pass: ProxyPassConfig,
        upstream_uri: Vec<u8>,
        timeouts: ProxyTimeouts,
        /// Retry policy (cf. ngx_http_upstream_next classes — gates
        /// connect-level address failover on the DNS path)
        retry: config::NextUpstreamPolicy,
        req: ParsedRequest,
        body: Vec<u8>,
    },
    /// FastCGI plan (a stream task takes over; body is the h2-buffered
    /// request body feeding the STDIN stream)
    Fastcgi {
        plan: FastcgiPlan,
        req: ParsedRequest,
        body: Vec<u8>,
    },
}

/// Upstream backend of a queued h2 request (the plan-side
/// discriminator — the priority queue schedules proxy and fastcgi
/// streams through the one tree, cf. ngx_http_v2's single stream
/// queue).
pub(super) enum H2Backend {
    /// proxy_pass upstream
    Proxy {
        pass: ProxyPassConfig,
        upstream_uri: Vec<u8>,
        timeouts: ProxyTimeouts,
        /// Retry policy (cf. ngx_http_upstream_next classes — gates
        /// connect-level address failover on the DNS path)
        retry: config::NextUpstreamPolicy,
    },
    /// fastcgi_pass responder (target: config-validated IP literal or
    /// unix socket — no DNS, no retry; cf. the fastcgi module's plan)
    Fastcgi(FastcgiPlan),
}

/// Elements of a queued h2 upstream request.
pub(super) struct H2Queued {
    pub(super) stream_id: u32,
    pub(super) req: ParsedRequest,
    pub(super) body: Vec<u8>,
    pub(super) backend: H2Backend,
    /// Stream priority (mirrors ngx_http_v2_node_t weight/dependency —
    /// queue scheduling input; default = root / weight 1)
    pub(super) priority: StreamPriority,
}

/// Upstream operation phase of an h2 stream task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum H2Op {
    Connect,
    UpstreamWrite,
    UpstreamRead,
    ClientWrite,
    /// Parked on an exhausted send window (the wake NOP SQE resumes
    /// the relay — cf. h2_park_window_wait)
    WindowWait,
    /// Client socket buffer full (write EAGAIN): a POLLOUT wait
    /// resumes the interrupted client write (cf. ngx_retry_write —
    /// the relay write is never dropped on a transient EAGAIN)
    WriteWait,
    /// Upstream socket buffer full (request-opening write EAGAIN): a
    /// POLLOUT wait resumes the interrupted write (the same
    /// ngx_retry_write discipline over the upstream fd — the HTTP/1
    /// write paths' parity)
    UpstreamWriteWait,
}

/// Upstream backend of an h2 stream task. The h2 wire plumbing
/// (window gating, lead/pending frame digestion, the single-writer
/// client write, park/wake, the failure path, the queue continuation)
/// is backend-agnostic; the upstream state machines diverge (the
/// design record: docs/h2-fastcgi.md D1).
pub(super) enum H2Up {
    /// proxy_pass upstream session
    Proxy(Box<ProxySession>),
    /// fastcgi_pass responder session
    Fastcgi(Box<FastcgiSession>),
}

impl H2Up {
    /// The responder fd (both sessions carry it; -1 = closed/pooled).
    pub(super) fn fd(&self) -> RawFd {
        match self {
            H2Up::Proxy(s) => s.fd,
            H2Up::Fastcgi(s) => s.fd,
        }
    }

    /// Shutdown-first close (the armed read may still complete late
    /// into the session-owned buffer — cf. both sessions' `close_fd`).
    pub(super) fn close_fd(&mut self) {
        match self {
            H2Up::Proxy(s) => s.close_fd(),
            H2Up::Fastcgi(s) => s.close_fd(),
        }
    }

    /// Phase timeouts (the merged `*_timeout` triple).
    pub(super) fn timeouts(&self) -> &ProxyTimeouts {
        match self {
            H2Up::Proxy(s) => &s.timeouts,
            H2Up::Fastcgi(s) => &s.timeouts,
        }
    }

    /// Connect-SQE parts: the fd + the stable sockaddr address/length
    /// (the sockaddr lives inside the task Box heap — stable until the
    /// task teardown; cf. the register-site SAFETY notes).
    pub(super) fn connect_parts(&self) -> (RawFd, *const sockaddr, socklen_t) {
        match self {
            H2Up::Proxy(s) => (
                s.fd,
                &s.sockaddr as *const sockaddr_storage as *const sockaddr,
                s.sa_len,
            ),
            H2Up::Fastcgi(s) => (
                s.fd,
                &s.sockaddr as *const sockaddr_storage as *const sockaddr,
                s.sa_len,
            ),
        }
    }

    /// Request-opening write parts: the fd + the unwritten `req_buf`
    /// slice (the heap address is stable — cf. the register-site
    /// SAFETY notes).
    pub(super) fn write_parts(&self) -> (RawFd, *const u8, usize) {
        match self {
            H2Up::Proxy(s) => {
                let buf = &s.req_buf[s.req_off..];
                (s.fd, buf.as_ptr(), buf.len())
            }
            H2Up::Fastcgi(s) => {
                let buf = &s.req_buf[s.req_off..];
                (s.fd, buf.as_ptr(), buf.len())
            }
        }
    }

    /// Advance the request-opening write offset; true when the opening
    /// is fully written.
    pub(super) fn bump_req(&mut self, n: usize) -> bool {
        match self {
            H2Up::Proxy(s) => {
                s.req_off += n;
                s.req_off >= s.req_buf.len()
            }
            H2Up::Fastcgi(s) => {
                s.req_off += n;
                s.req_off >= s.req_buf.len()
            }
        }
    }

    /// Connect completion → the request-opening send phase.
    pub(super) fn set_sending(&mut self) {
        match self {
            H2Up::Proxy(s) => s.phase = ProxyPhase::Sending,
            H2Up::Fastcgi(s) => s.phase = FastcgiPhase::Sending,
        }
    }

    /// Re-target the socket after a connect failure (the failover
    /// path — proxy only in practice: the fastcgi targets are
    /// config-validated literals/unix sockets without a candidate
    /// list).
    pub(super) fn set_connecting(&mut self, sa: sockaddr_storage, sa_len: socklen_t, fd: RawFd) {
        match self {
            H2Up::Proxy(s) => {
                s.sockaddr = sa;
                s.sa_len = sa_len;
                s.fd = fd;
                s.phase = ProxyPhase::Connecting;
            }
            H2Up::Fastcgi(s) => {
                s.sockaddr = sa;
                s.sa_len = sa_len;
                s.fd = fd;
                s.phase = FastcgiPhase::Connecting;
            }
        }
    }
}

/// h2 upstream stream task (mirrors ngx_http_v2's stream →
/// ngx_http_upstream binding; a scoped implementation of the deviation
/// fix). Carries either backend (proxy / fastcgi — docs/h2-fastcgi.md
/// D1); the h2 wire plumbing is backend-agnostic.
///
/// Deviation notes (docs/user-guide.md §8):
/// - Single active stream + queue (nginx runs concurrent upstreams
///   across streams)
pub(super) struct H2UpstreamStream {
    pub(super) shared: Arc<Mutex<H2Shared>>,
    pub(super) stream_id: u32,
    pub(super) req: ParsedRequest,
    /// Upstream state machine (**Box**: heap-stable addresses for the
    /// in-flight SQE references — sockaddr / req_buf / read_buf)
    pub(super) backend: H2Up,
    /// Remaining resolved addresses for connect-level failover (cf.
    /// round_robin's naddrs peer budget — multi-address = multi-peer;
    /// a connect failure retries the next address before 502; empty
    /// for the fastcgi backend — no DNS path)
    pub(super) dns_candidates: Vec<SocketAddr>,
    /// Retry policy (cf. ngx_http_upstream_next — the `error` class
    /// gate for connect-level address failover; `off` disables it;
    /// unused for the fastcgi backend — v1 has no retry)
    pub(super) retry: config::NextUpstreamPolicy,
    pub(super) op: H2Op,
    /// HEADERS frame already sent (error-path criterion: not sent →
    /// 502 frame; sent → RST)
    pub(super) hdr_sent: bool,
    /// Pre-failure (resolve/socket failure → write the error frame
    /// directly, then finalize)
    pub(super) dead: bool,
    /// Finalized state (set on the error path)
    pub(super) dead_status: u16,
    /// Finalized response elements (used in the LOG phase)
    pub(super) final_status: u16,
    pub(super) final_headers: Vec<(String, String)>,
    /// END_STREAM already sent along with DATA (trailing-chunk
    /// criterion)
    pub(super) end_stream_sent: bool,
    /// Frame bytes pending write to the client fd (HEADERS/DATA/RST)
    pub(super) out_pending: Vec<u8>,
    pub(super) write_off: usize,
    /// Decoded body bytes held over from a window-exhausted park
    /// (re-emitted on the wake — cf. h2_append_data_frames)
    pub(super) relay_hold: Vec<u8>,
    /// Upstream read buffer — task-owned Arc: the armed_reads registry
    /// holds it while the Read SQE is in flight, so a late completion
    /// after task teardown never writes into freed memory (cf.
    /// ProxySession::read_buf)
    pub(super) read_buf: Arc<[u8]>,
    /// LOG phase dependencies (registry clone + config)
    pub(super) registry: ModuleRegistry,
    pub(super) config: Arc<HttpConfig>,
}

impl H2UpstreamStream {
    /// Relay progress (backend-agnostic view of the streaming state):
    /// `(finishing, framing total, sent)` — `None` when no streaming
    /// state exists (the no-body / not-yet-started responses).
    pub(super) fn relay_view(&self) -> Option<(bool, Option<usize>, usize)> {
        match &self.backend {
            H2Up::Proxy(s) => s
                .stream
                .as_ref()
                .map(|st| (st.finishing, st.framing.length(), st.sent)),
            H2Up::Fastcgi(s) => s
                .stream
                .as_ref()
                .map(|st| (st.finishing, st.framing.length(), st.sent)),
        }
    }
}

impl HttpServer {
    /// h2 request-serving outcome: a full response (the conn task
    /// writes frames) or a proxy plan (a stream task takes over — a
    /// dedicated slab stream task carries the upstream state
    /// machine). Semantics: multiple streams on one connection are
    /// processed serially (completed in order within a feed batch);
    /// GOAWAY/protocol error → frames flushed, then the connection
    /// closes.
    pub(super) fn feed_h2(&mut self, mut conn: HttpConn, data: &[u8]) {
        // Absorb the relay's window consumption into the truth before
        // frame processing (the stream task decrements the shared
        // mirror only — the H2Conn lives in the conn task; cf. the
        // single-source window accounting of ngx_http_v2)
        if let Some(sh) = conn.h2_shared.as_ref() {
            let spent = {
                let sh = sh.lock().unwrap_or_else(|e| e.into_inner());
                (
                    sh.relay_spent_sid,
                    sh.relay_spent_conn,
                    sh.relay_spent_stream,
                )
            };
            if spent.1 != 0 || spent.2 != 0 {
                if let Some(h2) = conn.h2.as_mut() {
                    h2.absorb_relay_spent(spent.0, spent.1, spent.2);
                }
                let mut sh = sh.lock().unwrap_or_else(|e| e.into_inner());
                sh.relay_spent_conn = 0;
                sh.relay_spent_stream = 0;
            }
        }
        // first feed (SETTINGS production round): when the stream task takes over, SETTINGS must
        // go on the wire before stream frames (RFC 7540 §6.5) → the lead_frames channel
        let first_feed = {
            let h2 = conn.h2.as_ref().expect("h2 状态机");
            !h2.settings_sent()
        };
        let (events, mut frames) = {
            let h2 = conn.h2.as_mut().expect("h2 状态机");
            let mut out = Vec::new();
            let evs = h2.feed(data, &mut out);
            (evs, out)
        };
        // deferred spawn (SETTINGS first — build the stream task after lead_frames is filled)
        let mut deferred: Vec<(Arc<Mutex<H2Shared>>, H2Queued)> = Vec::new();
        for ev in events {
            match ev {
                H2Event::RequestComplete {
                    stream_id,
                    method,
                    path,
                    authority,
                    headers,
                    body,
                } => {
                    // the first stream ends the conn-level request wait
                    // window (cf. ngx_http_v2_create_stream deleting the
                    // conn read timer)
                    conn.ch_deadline = None;
                    match self.serve_h2_request(
                        &conn,
                        method,
                        &path,
                        authority.as_deref(),
                        headers,
                        &body,
                    ) {
                        H2ReqOutcome::Response(resp, req) => {
                            // LOG phase (cf. NGX_HTTP_LOG_PHASE; deviation:
                            // logged at response-construction time — cf. the HTTP/1 path logging after the write completes)
                            let log_line = self.run_log_phase(&conn, &req, &resp);
                            if let Some(line) = log_line {
                                self.log_line_to_buf(&line);
                            }
                            let f = {
                                let h2 = conn.h2.as_mut().expect("h2 状态机");
                                h2.response_frames(
                                    stream_id,
                                    resp.status,
                                    &resp.headers,
                                    &resp.body,
                                )
                            };
                            frames.extend_from_slice(&f);
                        }
                        H2ReqOutcome::Proxy {
                            pass,
                            upstream_uri,
                            timeouts,
                            retry,
                            req,
                            body,
                        } => {
                            // stream task takes over (independent slab stream task; TLS-h2 shares
                            // rustls via H2Shared.tls — encrypted when the stream task writes on
                            // behalf) — spawn deferred until after frame handling; priority snapshot
                            // (cf. the ngx_http_v2_node_t scheduling inputs)
                            let priority = conn
                                .h2
                                .as_ref()
                                .and_then(|h| h.stream_priority(stream_id))
                                .unwrap_or_default();
                            if let Some(d) = self.dispatch_h2(
                                &mut conn,
                                H2Queued {
                                    stream_id,
                                    req,
                                    body,
                                    backend: H2Backend::Proxy {
                                        pass,
                                        upstream_uri,
                                        timeouts,
                                        retry,
                                    },
                                    priority,
                                },
                            ) {
                                deferred.push(d);
                            }
                        }
                        H2ReqOutcome::Fastcgi { plan, req, body } => {
                            // the fastcgi stream task takes over (the h2
                            // wire plumbing is backend-agnostic — cf.
                            // docs/h2-fastcgi.md D1); the same deferred
                            // spawn + priority snapshot
                            let priority = conn
                                .h2
                                .as_ref()
                                .and_then(|h| h.stream_priority(stream_id))
                                .unwrap_or_default();
                            if let Some(d) = self.dispatch_h2(
                                &mut conn,
                                H2Queued {
                                    stream_id,
                                    req,
                                    body,
                                    backend: H2Backend::Fastcgi(plan),
                                    priority,
                                },
                            ) {
                                deferred.push(d);
                            }
                        }
                    }
                }
                H2Event::StreamReset(id) => {
                    // abort the corresponding stream (active → abort signal; queued → remove)
                    if let Some(sh) = &conn.h2_shared {
                        let mut sh = sh.lock().unwrap_or_else(|e| e.into_inner());
                        sh.queue.retain(|q| q.stream_id != id);
                        if sh.busy && sh.active == id {
                            sh.abort.store(true, Ordering::Relaxed);
                        }
                    }
                }
                H2Event::ProtocolError(e) => {
                    ngx_core::ngx_warn!("h2 protocol error: {}", e);
                    // GOAWAY already in frames (produced inside feed)
                }
            }
        }
        // Mirror overwrite + wake (cf. the WINDOW_UPDATE waiting-stream
        // walk of ngx_http_v2): while a stream task is active (or
        // parked), the mirror reflects the absorbed + updated truth; a
        // parked stream whose window reopened is woken with a NOP SQE
        // (the wake lands as a synthetic CQE — the WindowWait arm of
        // on_h2_stream resumes the relay)
        if let Some(sh_ref) = conn.h2_shared.as_ref() {
            let wake = {
                let mut sh = sh_ref.lock().unwrap_or_else(|e| e.into_inner());
                if !sh.busy && !sh.win_blocked {
                    None
                } else {
                    let sid = sh.active;
                    let (wc, ws) = match conn.h2.as_ref() {
                        Some(h2) => (
                            h2.send_window_value(),
                            h2.stream_window_value(sid)
                                .unwrap_or_else(|| h2.initial_window_value()),
                        ),
                        None => (sh.win_conn, sh.win_stream),
                    };
                    sh.win_conn = wc;
                    sh.win_stream = ws;
                    if sh.win_blocked && wc.min(ws) > 0 {
                        sh.win_blocked = false;
                        sh.wake_cookie.take()
                    } else {
                        None
                    }
                }
            };
            if let Some(cookie) = wake {
                let sqe = opcode::Nop::new().build().user_data(cookie);
                unsafe {
                    self.ring.push(sqe);
                };
            }
        }
        let closed = conn.h2.as_ref().map(|h| h.is_closed()).unwrap_or(false);
        if frames.is_empty() {
            if closed {
                return; // close the connection (drop)
            }
            for (shared, q) in deferred {
                self.spawn_h2_stream(shared, q);
            }
            let nc = self.slab.insert(Task::Conn(conn));
            self.register_read(nc);
            return;
        }
        // single-writer discipline: frames deferred while the proxy stream task is active (the stream task
        // flushes on its behalf — h2 frames may interleave; byte-level single-writer guarantees frame integrity)
        if let Some(sh) = &conn.h2_shared {
            let busy = sh.lock().unwrap_or_else(|e| e.into_inner()).busy;
            if busy {
                let mut sh = sh.lock().unwrap_or_else(|e| e.into_inner());
                if first_feed {
                    // SETTINGS lead channel (flushed before the stream task's first write)
                    sh.lead_frames.extend_from_slice(&frames);
                } else {
                    sh.pending_frames.extend_from_slice(&frames);
                }
                drop(sh);
                for (shared, q) in deferred {
                    self.spawn_h2_stream(shared, q);
                }
                let nc = self.slab.insert(Task::Conn(conn));
                self.register_read(nc);
                return;
            }
        }
        for (shared, q) in deferred {
            self.spawn_h2_stream(shared, q);
        }
        self.write_h2_frames(conn, frames, !closed);
    }

    /// h2 request serving (mirrors ngx_http_v2's stream → request
    /// handling: pseudo-headers already decomposed into request
    /// elements). Reuses the HTTP/1 validation/static pipeline.
    ///
    /// Deviation: proxy_pass over TLS-h2 → 501 is no longer
    /// returned (stream tasks encrypt via the shared rustls
    /// session); access logs are recorded immediately.
    pub(super) fn serve_h2_request(
        &self,
        conn: &HttpConn,
        method: Method,
        path: &[u8],
        authority: Option<&[u8]>,
        headers: Vec<ParsedHeader>,
        body: &[u8],
    ) -> H2ReqOutcome {
        let version = HttpVersion { major: 2, minor: 0 };
        // ?args split (cf. the request-line args semantics)
        let (uri_part, args) = match path.iter().position(|&b| b == b'?') {
            Some(p) => (&path[..p], Some(path[p + 1..].to_vec())),
            None => (path, None),
        };
        let flags = UriFlags {
            complex: uri_part.contains(&b'.') || uri_part.contains(&b'#'),
            quoted: uri_part.contains(&b'%'),
            plus: uri_part.contains(&b'+'),
        };
        // :authority → Host header (cf. the ngx_http_v2 authority handling)
        let mut hdrs = headers;
        if let Some(auth) = authority {
            hdrs.push(ParsedHeader {
                name: b"host".to_vec(),
                value: auth.to_vec(),
                invalid: false,
            });
        }
        let req = ParsedRequest {
            line: RequestLine {
                method,
                uri: path.to_vec(),
                args,
                version,
                uri_flags: flags,
            },
            headers: hdrs,
        };
        // server selection first (cf. ngx_http_v2: headers complete → virtual server selection
        // → request handling; error pages use the selected server's error_page inheritance)
        let host = req
            .header("host")
            .map(|v| String::from_utf8_lossy(v).into_owned());
        let server = self.config.find_server_in_group(
            self.listener_group(conn.listener_idx),
            host.as_deref(),
            self.default_idx_for(conn),
        );
        let orig_uri = String::from_utf8_lossy(&req.line.uri).into_owned();
        // error_page through the location inheritance chain (cf. the
        // comment above: the selected server's error_page applies); the
        // matched location is passed per call site — None while the URI
        // is not yet normalized (the server level still applies)
        let err_resp = |status: u16, loc: Option<&LocationConfig>| -> HttpResponse {
            let resp = error_page(version, status, false);
            let err_pages = self.config.effective_error_pages(server, loc);
            self.apply_error_page(err_pages, resp, version, server, Some(&orig_uri))
        };

        // URI normalization (cf. process_request_uri)
        let normalized = match normalize(uri_part, flags) {
            Ok(n) => n,
            Err(_) => return H2ReqOutcome::Response(err_resp(400, None), req),
        };
        let path_str = String::from_utf8_lossy(&normalized).into_owned();
        let loc = self.config.find_location(server, &path_str);

        // semantic validation (cf. the HTTP/1 path timing)
        if let Err(resp) = self.validate_request(&req, server, loc) {
            return H2ReqOutcome::Response(err_resp(resp.status, loc), req);
        }
        // phase engine (cf. the HTTP/1 timing; proxy plan → stream task takes over
        // — carried by an independent slab stream task)
        let keep_alive = decide_keep_alive(&req);
        let phase_ctx = PhaseCtx {
            req: &req,
            normalized: &normalized,
            http: &self.config,
            server,
            loc,
            keep_alive,
            remote_addr: &conn.peer_str,
            root: server.effective_root(loc),
            index: server.effective_index(loc),
            etag: server.effective_etag(loc),
            autoindex: server.effective_autoindex(loc),
        };
        let outcome = self.run_phases(&phase_ctx);
        let plan = match outcome {
            PhaseOutcome::Proxy(plan) => {
                // body already fully delivered in the event (h2 request-body buffering semantics) —
                // the stream task forwarding source
                return H2ReqOutcome::Proxy {
                    pass: plan.pass,
                    upstream_uri: plan.upstream_uri,
                    timeouts: plan.timeouts,
                    retry: plan.retry,
                    req,
                    body: body.to_vec(),
                };
            }
            PhaseOutcome::Fastcgi(plan) => {
                // the fastcgi stream task takes over (the plan is
                // protocol-agnostic — built from the phase context over
                // the synthesized h2 request; the buffered h2 request
                // body feeds the STDIN stream)
                return H2ReqOutcome::Fastcgi {
                    plan,
                    req,
                    body: body.to_vec(),
                };
            }
            PhaseOutcome::Response(r) => r,
            // no content module hit (registry add/remove consequence) → 404
            PhaseOutcome::Next => error_page(version, 404, keep_alive),
        };
        // postprocessing chain (error_page → filters → HEAD; the LOG phase runs in the caller
        // — h2 logs at response-construction time, deviation)
        let resp =
            self.postprocess_response(&req, plan, self.default_idx_for(conn), conn.listener_idx);
        // streaming file → materialize as full body (deviation note: h2 streaming send deferred;
        // frame construction needs the full body)
        let resp = static_mod::materialize(resp);
        H2ReqOutcome::Response(resp, req)
    }

    /// h2 frame write-out (TLS connections go through the
    /// encryption layer; mirrors ngx_http_v2's send path).
    /// `keep`: the h2 connection persists (read resumes after the
    /// write completes — mirrors the multiplexed long connection).
    pub(super) fn write_h2_frames(&mut self, mut conn: HttpConn, frames: Vec<u8>, keep: bool) {
        conn.write_buf = frames;
        conn.write_off = 0;
        // TLS: frame plaintext into the rustls send queue → write_tls encrypts (cf.
        // the TLS branch of apply_response — same-shape logic reused; the
        // limit-aware feed loop keeps whole frame batches on the wire)
        if let Some(tls) = conn.tls.as_mut() {
            tls.out_buf.clear();
            tls.write_off = 0;
            {
                let mut rs = tls.inner.lock().unwrap_or_else(|e| e.into_inner());
                if !Self::tls_feed_and_drain(&mut rs, &conn.write_buf, &mut tls.out_buf) {
                    ngx_core::ngx_warn!("tls write error");
                    conn.write_buf.clear();
                } else {
                    conn.write_buf = std::mem::take(&mut tls.out_buf);
                }
            }
        }
        conn.keep_alive = keep;
        conn.state = ConnState::Writing;
        let nc = self.slab.insert(Task::Conn(conn));
        self.register_write(nc);
    }
}
